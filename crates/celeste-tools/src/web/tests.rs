use super::*;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

struct TestKey;
#[async_trait]
impl DeepSeekKey for TestKey {
    async fn key(&self) -> Result<String, ToolError> {
        Ok("fixture-key".into())
    }
}

// A single HTTP exchange. No public DNS, network services or credentials.
async fn mock(
    status: &str,
    headers: &str,
    body: &str,
) -> (Web, String, tokio::task::JoinHandle<(String, String)>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .resolve("mock.example", addr)
        .build()
        .unwrap();
    let response = format!(
        "HTTP/1.1 {status}\r\n{headers}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let task = tokio::spawn(async move {
        let mut socket = BufReader::new(listener.accept().await.unwrap().0);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert!(socket.read_line(&mut headers).await.unwrap() > 0);
        }
        let headers = headers.to_ascii_lowercase();
        let length = headers
            .lines()
            .find_map(|s| s.strip_prefix("content-length: "))
            .unwrap_or("0")
            .parse()
            .unwrap();
        let mut bytes = vec![0; length];
        socket.read_exact(&mut bytes).await.unwrap();
        socket
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .unwrap();
        (headers, String::from_utf8(bytes).unwrap())
    });
    (
        Web {
            client,
            key: Some(Arc::new(TestKey)),
        },
        format!("http://mock.example:{}/v1/tools", addr.port()),
        task,
    )
}

#[tokio::test]
async fn deepseek_fetch_and_search() {
    let (web, api, task) = mock(
        "200 OK",
        "Content-Type: application/json",
        r##"{"title":"Docs","content":"# 🐱 and more"}"##,
    )
    .await;
    let args = json!({"url":"https://docs.rs/","max_chars":3});
    let output = web
        .request(parse("web_fetch", &args).unwrap(), &api)
        .await
        .unwrap();
    assert_eq!(
        output,
        "Title: Docs\nURL: https://docs.rs/\n\n# 🐱\n[Content truncated]"
    );
    let (headers, body) = task.await.unwrap();
    assert!(headers.starts_with("post /v1/tools/fetch "));
    assert!(headers.contains("authorization: bearer fixture-key\r\n"));
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({"url":"https://docs.rs/"})
    );

    let (web,api,task) = mock("200 OK", "Content-Type: application/json", r#"{"results":[{"title":"Docs","url":"https://docs.rs/","summary":"","snippet":"Getting started","date":null}]}"#).await;
    let output = web
        .request(parse("web_search", &json!({"query":"Rust"})).unwrap(), &api)
        .await
        .unwrap();
    assert_eq!(output, "1. Docs\nhttps://docs.rs/\nGetting started");
    let (headers, body) = task.await.unwrap();
    assert!(headers.starts_with("post /v1/tools/search "));
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({"query":"Rust","count":5,"need_content":false})
    );
}

#[tokio::test]
async fn remote_errors_do_not_echo_response_or_fall_back() {
    let (web, api, task) = mock(
        "429 Too Many Requests",
        "Content-Type: text/plain",
        "secret error body",
    )
    .await;
    let err = web
        .request(
            Request::Fetch(safety::url("https://docs.rs/").unwrap(), 10),
            &api,
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("429") && !err.contains("secret"));
    task.await.unwrap();
}

#[tokio::test]
async fn direct_fetch_decodes_text_and_validates_redirects() {
    let (mut web, url, task) = mock(
        "200 OK",
        "Content-Type: text/plain; charset=utf-8",
        "hello\x1b",
    )
    .await;
    web.key = None;
    let text = web
        .request(Request::Fetch(safety::url(&url).unwrap(), 20), API)
        .await
        .unwrap();
    assert!(text.ends_with("hello"));
    let (headers, _) = task.await.unwrap();
    assert!(!headers.contains("authorization:"));
    let (web, url, task) = mock("302 Found", "Location: http://127.0.0.1/", "").await;
    let result = generic::fetch(&web.client, safety::url(&url).unwrap()).await;
    assert!(result.err().unwrap().to_string().contains("public HTTP"));
    task.await.unwrap();
}

#[tokio::test]
async fn cancelled_web_requests_stop_before_key_access() {
    use celeste_core::{ToolCall, ToolExecutor};
    let tools = tools(Some(Arc::new(TestKey))).unwrap();
    let ctx = ToolContext::default();
    ctx.cancel.cancel();
    let call = ToolCall::new("s", "web_search", json!({"query":"docs"}));
    assert!(tools.execute(&call, &ctx).await.is_cancelled());
}

#[tokio::test]
#[ignore = "requires DEEPSEEK_API_KEY and makes billable API requests"]
async fn live_deepseek_web() {
    use celeste_core::{ToolCall, ToolExecutor};
    struct LiveKey;
    #[async_trait]
    impl DeepSeekKey for LiveKey {
        async fn key(&self) -> Result<String, ToolError> {
            std::env::var("DEEPSEEK_API_KEY")
                .map_err(|_| ToolError::failed("missing DEEPSEEK_API_KEY"))
        }
    }
    let tools = tools(Some(Arc::new(LiveKey))).unwrap();
    for call in [
        ToolCall::new(
            "s",
            "web_search",
            json!({"query":"site:docs.rs tokio", "count":1}),
        ),
        ToolCall::new(
            "f",
            "web_fetch",
            json!({"url":"https://docs.rs/tokio/latest/tokio/"}),
        ),
    ] {
        let response = tools.execute(&call, &ToolContext::default()).await;
        assert!(!response.is_error(), "{}", response.text());
        assert!(response.text().contains("https://"));
    }
}

#[test]
fn validation_and_capabilities() {
    assert!(validate("web_search", &json!({"query":" "})).is_err());
    assert!(validate("web_search", &json!({"query":"x","count":11})).is_err());
    assert!(validate("web_fetch", &json!({"url":"https://docs.rs","max_chars":0})).is_err());
    assert!(validate("web_fetch", &json!({"url":"https://docs.rs","headers":{}})).is_err());
    assert_eq!(tools(None).unwrap().specs().len(), 1);
    assert_eq!(tools(Some(Arc::new(TestKey))).unwrap().specs().len(), 2);
}
