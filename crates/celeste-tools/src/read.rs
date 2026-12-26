mod pdf;
mod picture;

use crate::args::lenient_opt_i64;
use crate::{Workspace, args::decode, schema, text::plural};
use async_trait::async_trait;
use celeste_core::{Tool, ToolContext, ToolError, ToolOutput, ToolSpec, Truncation};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Clone, Debug)]
pub struct Read {
    workspace: Workspace,
}

impl Read {
    pub fn new(workspace: Workspace) -> Self {
        Self { workspace }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    #[serde(alias = "file_path")]
    path: String,
    #[serde(default, deserialize_with = "lenient_opt_i64")]
    offset: Option<i64>,
    #[serde(default, deserialize_with = "lenient_opt_i64")]
    limit: Option<i64>,
}

impl Args {
    fn parse(raw: &Value) -> Result<Self, ToolError> {
        let args: Self = decode(raw)?;
        if args.offset == Some(0) {
            return Err(ToolError::invalid(
                "\"offset\" is 1-based: pass 1 for the start of the file, or a negative number \
                 to count back from its end",
            ));
        }
        if args.limit.is_some_and(|limit| limit < 0) {
            return Err(ToolError::invalid("\"limit\" must not be negative"));
        }
        Ok(args)
    }
}

#[async_trait]
impl Tool for Read {
    fn spec(&self) -> ToolSpec {
        let description = "Read a file. PNG, JPEG, GIF and WebP images are sent as vision input. \
            PDFs (up to 3 MiB and 32 pages) are sent as documents when supported, otherwise as extracted text. \
            For PDF text only, pass offset=1. Offset and limit apply to text, not images. Text is line-numbered and ends with a [lines a-b of n] footer that \
            tells you how to continue: pass offset (1-based line) and limit (line count) to page \
            through a large file. A line longer than 500 bytes is cut with …; read that line alone \
            (limit=1) for up to 8192 bytes of it. Use this rather than cat, sed -n, head or tail. \
            For a directory, or for finding files by name or content, use bash (ls, find, grep/rg).";
        ToolSpec {
            name: "read".into(),
            description: description.into(),
            schema: schema(
                json!({
                    "path": {
                        "type": "string",
                        "description": self.workspace.path_description(),
                    },
                    "offset": {
                        "type": "integer",
                        "description": "1-based line to start at (default 1); negative counts back from the end, so -20 starts at the 20th line from the end",
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum number of lines to return (default 2000)",
                        "minimum": 0,
                        "default": 2000,
                    },
                }),
                &["path"],
            ),
        }
    }

    async fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args = Args::parse(args)?;
        let workspace = self.workspace.clone();
        let cancel = ctx.cancel.clone();
        let input = ctx.input.unwrap_or(celeste_core::InputCapabilities::ALL);
        tokio::task::spawn_blocking(move || {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let bytes = workspace.read_bytes(&args.path)?;
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            if bytes.starts_with(b"%PDF-") {
                return pdf::load(bytes, &args, input.pdf, &cancel);
            }
            // Some unsupported formats have short ASCII signatures (e.g. P1).
            // Never misclassify ordinary source files on those prefixes.
            if celeste_media::image::is_image(&bytes) {
                if !input.image {
                    return Err(ToolError::failed("this model does not accept image input"));
                }
                if args.offset.is_some() || args.limit.is_some() {
                    return Err(ToolError::invalid(
                        "omit offset and limit when reading an image",
                    ));
                }
                return picture::load(&args.path, bytes, &cancel);
            }
            let file = String::from_utf8(bytes)
                .map_err(|_| ToolError::failed(format!("{}: not valid UTF-8", args.path)))?;
            if file.contains('\0') {
                return Err(ToolError::failed(format!("{} is a binary file", args.path)));
            }
            render(&file, &args, &cancel)
        })
        .await
        .map_err(|err| ToolError::failed(err.to_string()))?
    }
}

const READ_BYTES: usize = 40_000;
const SINGLE_LINE_BYTES: usize = 8192;

fn render(
    file: &str,
    args: &Args,
    cancel: &celeste_core::CancelToken,
) -> Result<ToolOutput, ToolError> {
    let total = file.lines().count();
    if total == 0 {
        return Ok(ToolOutput::text(format!("{} is empty", args.path)));
    }
    let start = match args.offset.unwrap_or(1) {
        n if n < 0 => (total as i64 + n + 1).max(1) as usize,
        n => n as usize,
    };
    if start > total {
        return Err(ToolError::failed(format!(
            "{} has {total} lines; line {start} is past the end",
            args.path
        )));
    }
    let limit = match args.limit {
        Some(0) | None => 2000,
        Some(n) => n as usize,
    };
    let cap = if limit == 1 { SINGLE_LINE_BYTES } else { 500 };
    let width = total.to_string().len();
    let mut text = String::new();
    let mut last = start - 1;
    let mut cut = 0;
    let mut full_bytes = 0;
    let mut count = 0;
    for line in file.lines().skip(start - 1).take(limit) {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let line = line.strip_suffix('\r').unwrap_or(line);
        let end = line.floor_char_boundary(cap.min(line.len()));
        let suffix = if end < line.len() { "…" } else { "" };
        full_bytes += width + "→\n".len() + end + suffix.len();
        count += 1;
        if full_bytes > READ_BYTES {
            continue;
        }
        last += 1;
        cut += usize::from(!suffix.is_empty());
        text.push_str(&format!("{last:>width$}→{}{suffix}\n", &line[..end]));
    }
    let mut notes = Vec::new();
    if last < total {
        notes.push(format!(
            "lines {}-{last} of {} · next: offset={}",
            start,
            total,
            last + 1
        ));
    } else if start > 1 {
        notes.push(format!("lines {}-{last} of {} · end of file", start, total));
    }
    if cut > 0 {
        if limit == 1 {
            notes.push(format!("{} cut at {} bytes", plural(cut, "line"), cap));
        } else {
            notes.push(format!(
                "{} cut at {} bytes; read one alone (limit=1) for up to {}",
                plural(cut, "line"),
                cap,
                SINGLE_LINE_BYTES
            ));
        }
    }
    if !notes.is_empty() {
        text.push_str(&format!("[{}]", notes.join(" · ")));
    }
    let shown = last + 1 - start;
    let mut output = ToolOutput::text(text);
    output.annotation = Some(if shown < total {
        format!("{shown} of {total} lines")
    } else {
        plural(shown, "line")
    });
    if shown < count || cut > 0 {
        output.truncated = Some(Truncation {
            original_bytes: Some(full_bytes),
            original_lines: Some(count),
        });
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::args::testing::Fixture;

    const TEN: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\n";

    #[tokio::test]
    async fn lines_are_numbered_and_the_footer_says_how_to_continue() {
        let fx = Fixture::new(Read::new);
        fx.write("a.txt", TEN);
        assert_eq!(
            fx.run(json!({"path": "a.txt"})).await.unwrap(),
            " 1→one\n 2→two\n 3→three\n 4→four\n 5→five\n 6→six\n 7→seven\n 8→eight\n 9→nine\n10→ten\n"
        );
        assert_eq!(
            fx.run(json!({"path": "a.txt", "offset": 4, "limit": 3}))
                .await
                .unwrap(),
            " 4→four\n 5→five\n 6→six\n[lines 4-6 of 10 · next: offset=7]"
        );
        assert_eq!(
            fx.run(json!({"path": "a.txt", "offset": 9})).await.unwrap(),
            " 9→nine\n10→ten\n[lines 9-10 of 10 · end of file]"
        );
    }

    #[tokio::test]
    async fn a_negative_offset_counts_back_from_the_end() {
        let fx = Fixture::new(Read::new);
        fx.write("a.txt", TEN);
        assert_eq!(
            fx.run(json!({"path": "a.txt", "offset": -3}))
                .await
                .unwrap(),
            " 8→eight\n 9→nine\n10→ten\n[lines 8-10 of 10 · end of file]"
        );
        assert_eq!(
            fx.run(json!({"path": "a.txt", "offset": -50, "limit": 2}))
                .await
                .unwrap(),
            " 1→one\n 2→two\n[lines 1-2 of 10 · next: offset=3]"
        );
    }

    #[tokio::test]
    async fn what_cannot_be_read_is_explained() {
        let fx = Fixture::new(Read::new);
        fx.write("a.txt", TEN);
        fx.write("empty.txt", "");
        fx.write("dir/file", "");
        assert_eq!(
            fx.run(json!({"path": "empty.txt"})).await.unwrap(),
            "empty.txt is empty"
        );
        assert_eq!(
            fx.run(json!({"path": "a.txt", "offset": 11}))
                .await
                .unwrap_err()
                .to_string(),
            "a.txt has 10 lines; line 11 is past the end"
        );
        assert!(Args::parse(&json!({"path": "a.txt", "offest": 2})).is_err());
        assert!(Args::parse(&json!({"path": "a.txt", "offset": 0})).is_err());
        assert!(Args::parse(&json!({"path": "a.txt", "limit": -1})).is_err());
        assert!(Args::parse(&json!({"path": "a.txt", "offset": "4", "limit": "2"})).is_ok());
        assert!(
            fx.run(json!({"path": "missing.txt"}))
                .await
                .unwrap_err()
                .kind()
                == Some(celeste_core::FailureKind::NotFound)
        );
        assert!(
            fx.run(json!({"path": "dir"}))
                .await
                .unwrap_err()
                .to_string()
                .contains("directory")
        );
    }

    #[tokio::test]
    async fn a_page_that_would_flood_the_context_is_shortened() {
        let fx = Fixture::new(Read::new);
        fx.write("big.txt", &vec!["x".repeat(100); 400].join("\n"));

        let out = fx.run(json!({"path": "big.txt"})).await.unwrap();
        assert!(out.len() <= READ_BYTES + 100, "{}", out.len());

        let shown = out.lines().count() - 1;
        assert!(shown < 400, "{shown}");
        assert!(
            out.ends_with(&format!("of 400 · next: offset={}]", shown + 1)),
            "{out}"
        );
    }

    #[tokio::test]
    async fn a_long_line_is_cut_and_says_how_to_get_the_rest() {
        let fx = Fixture::new(Read::new);
        let long = "x".repeat(1_000);
        fx.write("long.txt", &format!("short\n{long}\n"));
        let out = fx.run(json!({"path": "long.txt"})).await.unwrap();
        assert_eq!(
            out,
            format!(
                "1→short\n2→{}…\n[1 line cut at 500 bytes; read one alone (limit=1) for up to 8192]",
                "x".repeat(500)
            )
        );

        assert_eq!(
            fx.run(json!({"path": "long.txt", "offset": 2, "limit": 1}))
                .await
                .unwrap(),
            format!("2→{long}\n[lines 2-2 of 2 · end of file]")
        );

        let huge = "y".repeat(SINGLE_LINE_BYTES + 100);
        fx.write("huge.txt", &format!("{huge}\n"));
        let single = fx
            .run(json!({"path": "huge.txt", "offset": 1, "limit": 1}))
            .await
            .unwrap();
        assert_eq!(
            single,
            format!(
                "1→{}…\n[1 line cut at {SINGLE_LINE_BYTES} bytes]",
                "y".repeat(SINGLE_LINE_BYTES)
            )
        );
    }

    #[tokio::test]
    async fn what_is_not_text_is_named() {
        let fx = Fixture::new(Read::new);
        fx.write("bin", "text\0then binary");
        assert!(fx.run(json!({"path": "bin"})).await.is_err());
    }

    #[tokio::test]
    async fn a_read_that_is_cancelled_stops() {
        let fx = Fixture::new(Read::new);
        fx.write("many.txt", &vec!["line"; 5_000].join("\n"));
        fx.ctx.cancel.cancel();
        assert_eq!(
            fx.run(json!({"path": "many.txt"})).await.unwrap_err(),
            ToolError::Cancelled
        );
    }

    #[tokio::test]
    async fn the_output_says_how_much_of_the_file_it_holds() {
        let fx = Fixture::new(Read::new);
        fx.write("a.txt", TEN);
        let whole = fx.output(json!({"path": "a.txt"})).await.unwrap();
        assert_eq!(whole.annotation.as_deref(), Some("10 lines"));
        assert_eq!(whole.truncated, None);

        let page = fx
            .output(json!({"path": "a.txt", "offset": 4, "limit": 3}))
            .await
            .unwrap();
        assert_eq!(page.annotation.as_deref(), Some("3 of 10 lines"));
        assert_eq!(page.truncated, None);

        fx.write("a.txt", &"x".repeat(600));
        let cut = fx.output(json!({"path": "a.txt"})).await.unwrap();
        assert_eq!(
            cut.truncated,
            Some(Truncation {
                original_bytes: Some(508),
                original_lines: Some(1)
            })
        );
    }

    #[tokio::test]
    async fn carriage_returns_stay_out_of_the_output() {
        let fx = Fixture::new(Read::new);
        fx.write("crlf.txt", "one\r\ntwo\r\n");
        assert_eq!(
            fx.run(json!({"path": "crlf.txt"})).await.unwrap(),
            "1→one\n2→two\n"
        );
    }
}
