//! Pooled connections, request-scoped credentials. Never replay a partially delivered completion.
use crate::{ProviderConfig, ProviderRequest, StreamDecoder, provider::Key, stream};
use celeste_core::{CompletionStream, ModelError, Result, model::ProviderErrorKind as Kind};
use serde_json::Value;
use std::{sync::OnceLock, time::Duration};

fn client(id: &str) -> Result<&'static reqwest::Client> {
    static CLIENT: OnceLock<std::result::Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(15))
                .read_timeout(Duration::from_secs(180))
                .build()
                .map_err(|e| e.without_url().to_string())
        })
        .as_ref()
        .map_err(|e| ModelError::provider(id, e))
}

fn credential(config: &ProviderConfig) -> Result<String> {
    let id = config.kind.id();
    let vars = match &config.key {
        Key::Literal(key) => return Ok(key.clone()),
        Key::Env(name) => return env_key(&[name], id),
        Key::Default(vars) => *vars,
    };
    if vars.is_empty() {
        return Err(ModelError::provider(id, "requires sign-in"));
    }
    env_key(vars, id)
}

fn env_key(vars: &[&str], id: &str) -> Result<String> {
    vars.iter()
        .find_map(|v| std::env::var(v).ok().filter(|s| !s.trim().is_empty()))
        .ok_or_else(|| ModelError::MissingKey {
            provider: id.into(),
            variable: vars.join(" or "),
        })
}

pub(super) fn network_error(id: &str, e: reqwest::Error) -> ModelError {
    let kind = if e.is_timeout() {
        Kind::Timeout
    } else {
        Kind::Disconnected
    };
    ModelError::Provider {
        provider: id.into(),
        kind,
        message: e.without_url().to_string(),
        status: None,
        retry_after: None,
        request_id: None,
    }
}

fn classify(status: u16, code: &str) -> Kind {
    match (status, code) {
        (_, "context_length_exceeded" | "context_window_exceeded") => Kind::ContextExceeded,
        (402, _) | (_, "insufficient_quota" | "insufficient_credits") => Kind::InsufficientCredits,
        (401, _) => Kind::Authentication,
        (403, _) => Kind::PermissionDenied,
        (404, _) => Kind::ModelUnavailable,
        (429, _) => Kind::RateLimited,
        (408 | 504, _) => Kind::Timeout,
        (500.., _) => Kind::ServerError,
        _ => Kind::InvalidRequest,
    }
}

async fn rejected(id: &str, mut res: reqwest::Response) -> ModelError {
    let status = res.status();
    let header = |name: &str| res.headers().get(name).and_then(|s| s.to_str().ok());
    let retry_after = header("retry-after")
        .and_then(|s| s.parse().ok())
        .map(Duration::from_secs);
    let request_id = header("x-request-id")
        .or_else(|| header("request-id"))
        .map(str::to_owned);
    let mut bytes = Vec::new();
    while let Ok(Some(chunk)) = res.chunk().await {
        if bytes.len() + chunk.len() > 65536 {
            break;
        }
        bytes.extend_from_slice(&chunk);
    }
    let data: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    let error = data.get("error").unwrap_or(&data);
    let code = error["code"]
        .as_str()
        .or(error["type"].as_str())
        .unwrap_or_default();
    let detail = error["message"]
        .as_str()
        .or(error.as_str())
        .unwrap_or("request rejected");
    ModelError::Provider {
        provider: id.into(),
        message: format!("HTTP {status}: {detail}"),
        status: Some(status.as_u16()),
        kind: classify(status.as_u16(), code),
        request_id,
        retry_after,
    }
}

pub(super) async fn send(
    config: &ProviderConfig,
    wire: ProviderRequest,
    decoder: Box<dyn StreamDecoder>,
) -> Result<CompletionStream> {
    let id = config.kind.id();
    let url = format!("{}/{}", config.endpoint.trim_end_matches('/'), wire.path);
    let mut post = client(id)?
        .post(url)
        .bearer_auth(credential(config)?)
        .header("accept", "text/event-stream")
        .json(&wire.body);
    for &(name, value) in wire.headers {
        post = post.header(name, value);
    }
    for (name, value) in &config.headers {
        post = post.header(name, value);
    }
    let post = post.build().map_err(|e| network_error(id, e))?;
    // Retry only explicit rejections, not ambiguous network failures or started streams.
    for attempt in 0..=2 {
        let request = post
            .try_clone()
            .ok_or_else(|| ModelError::provider(id, "request is not buffered"))?;
        let res = client(id)?
            .execute(request)
            .await
            .map_err(|e| network_error(id, e))?;
        if res.status().is_success() {
            return Ok(stream::decode(id, decoder, res));
        }
        let error = rejected(id, res).await;
        if attempt < 2
            && let ModelError::Provider {
                kind: Kind::RateLimited | Kind::ServerError,
                status: Some(429 | 503),
                retry_after: Some(delay),
                ..
            } = &error
            && *delay <= Duration::from_secs(10)
        {
            tokio::time::sleep((*delay).max(Duration::from_millis(250 << attempt))).await;
            continue;
        }
        return Err(error);
    }
    unreachable!()
}
