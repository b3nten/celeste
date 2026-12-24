use super::{Page, http_error, read_body, safety};
use celeste_core::ToolError;
use reqwest::{
    Client,
    header::{CONTENT_TYPE, LOCATION},
};
use url::Url;

pub(super) async fn fetch(client: &Client, mut url: Url) -> Result<(Url, Page), ToolError> {
    for _ in 0..=5 {
        let response = client.get(url.clone()).send().await.map_err(http_error)?;
        if matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            let next = response
                .headers()
                .get(LOCATION)
                .and_then(|h| h.to_str().ok())
                .and_then(|s| url.join(s).ok())
                .ok_or_else(|| ToolError::failed("invalid redirect"))?;
            url = safety::url(next.as_str())?;
            continue;
        }
        if !response.status().is_success() {
            return Err(ToolError::failed(format!("HTTP {}", response.status())));
        }
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        let kind = content_type
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let html = matches!(kind.as_str(), "text/html" | "application/xhtml+xml");
        if !html
            && !kind.starts_with("text/")
            && !matches!(
                kind.as_str(),
                "application/json" | "application/xml" | "application/javascript"
            )
            && !kind.ends_with("+json")
            && !kind.ends_with("+xml")
        {
            return Err(ToolError::failed("expected HTML or textual content"));
        }
        let encoding = content_type
            .split(';')
            .skip(1)
            .filter_map(|s| s.trim().split_once('='))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("charset"))
            .and_then(|(_, v)| {
                encoding_rs::Encoding::for_label(v.trim().trim_matches('"').as_bytes())
            })
            .unwrap_or(encoding_rs::UTF_8);
        let bytes = read_body(response).await?;
        let text = encoding.decode(&bytes).0.into_owned();
        let page = if html {
            tokio::task::spawn_blocking(move || convert(&text))
                .await
                .ok()
                .and_then(Result::ok)
                .ok_or_else(|| ToolError::failed("HTML conversion failed"))?
        } else {
            Page {
                title: String::new(),
                content: text,
            }
        };
        return Ok((url, page));
    }
    Err(ToolError::failed("too many redirects"))
}

fn convert(text: &str) -> std::io::Result<Page> {
    use htmd::options::{NestingDepthLimit, Options};
    let converter = htmd::HtmlToMarkdown::builder()
        .options(Options {
            nesting_depth_limit: NestingDepthLimit::Omit(96),
            ..Default::default()
        })
        .skip_tags(vec![
            "head", "script", "style", "noscript", "svg", "template",
        ])
        .build();
    let tree = converter.html_to_tree(text)?;
    let title = tree
        .root()
        .find(|node| node.tag_name() == Some("title"))
        .and_then(|n| n.first_child())
        .and_then(|n| n.text().map(|s| s.to_string()))
        .unwrap_or_default();
    Ok(Page {
        title,
        content: converter.convert(&tree)?,
    })
}

#[test]
fn converts_html() {
    let page = convert(
        "<title>Docs &amp; more</title><style>hidden</style><h1>Help</h1><script>hidden</script>",
    )
    .unwrap();
    assert_eq!(page.title, "Docs & more");
    assert!(page.content.contains("Help"));
    assert!(!page.content.contains("hidden"));
}
