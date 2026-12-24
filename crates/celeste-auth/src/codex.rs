use axum::{Router, extract::Query, http::StatusCode, routing::get};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, redirect::Policy};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io,
    net::Ipv4Addr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const SCOPE: &str = "openid profile email offline_access";
const CALLBACK_PORTS: [u16; 2] = [1455, 1457];
const CALLBACK_PATH: &str = "/auth/callback";
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const TOKEN_TIMEOUT: Duration = Duration::from_secs(30);

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn now() -> io::Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs())
}

fn random_string() -> io::Result<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes)
        .map_err(|_| io::Error::other("could not generate Codex login randomness"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn authorization_url(redirect: &str, challenge: &str, state: &str) -> String {
    let mut url = reqwest::Url::parse(AUTHORIZE_URL).expect("valid Codex authorization URL");
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("redirect_uri", redirect)
        .append_pair("scope", SCOPE)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state)
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair("originator", "celeste");
    url.to_string()
}

#[derive(Deserialize)]
struct Callback {
    state: String,
    code: Option<String>,
    error: Option<String>,
}

async fn receive(listener: tokio::net::TcpListener, state: String) -> io::Result<String> {
    let (send, mut recv) = tokio::sync::mpsc::channel(1);
    let app = Router::new().route(
        CALLBACK_PATH,
        get(move |Query(query): Query<Callback>| async move {
            if state != query.state {
                return (StatusCode::BAD_REQUEST, "Invalid authorization state.");
            }
            let result = match (query.code, query.error) {
                (Some(code), None) if !code.is_empty() => Ok(code),
                _ => Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Codex authorization denied",
                )),
            };
            let message = if result.is_ok() {
                "Authorization received. You may return to Celeste."
            } else {
                "Authorization denied. You may close this window."
            };
            let _ = send.try_send(result);
            (StatusCode::OK, message)
        }),
    );
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = axum::serve(listener, app).with_graceful_shutdown(async {
        let _ = stopped.await;
    });
    let server = std::future::IntoFuture::into_future(server);
    tokio::pin!(server);
    tokio::select! {
        result = &mut server => {
            result?;
            Err(io::Error::other("Codex authorization listener closed"))
        }
        value = recv.recv() => {
            let _ = stop.send(());
            let _ = tokio::time::timeout(Duration::from_secs(1), server).await;
            value.ok_or_else(|| io::Error::other("Codex authorization callback missing"))?
        }
    }
}

async fn bind_callback(ports: &[u16]) -> io::Result<tokio::net::TcpListener> {
    let mut last = None;
    for &port in ports {
        match tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
            Ok(listener) => return Ok(listener),
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("no Codex callback port configured")))
}

pub async fn authorize() -> io::Result<String> {
    login(true).await
}

/// Browser-only sign-in for full-screen clients. Never print to their terminal.
pub async fn authorize_in_chat() -> io::Result<String> {
    login(false).await
}

async fn login(show_url: bool) -> io::Result<String> {
    let listener = bind_callback(&CALLBACK_PORTS).await?;
    let port = listener.local_addr()?.port();
    let redirect = format!("http://localhost:{port}{CALLBACK_PATH}");
    let state = random_string()?;
    let verifier = random_string()?;
    let url = authorization_url(&redirect, &challenge(&verifier), &state);
    if show_url {
        println!("Open this URL in your browser:\n\n  {url}\n");
    }
    if let Err(error) = tokio::task::spawn_blocking(move || webbrowser::open(&url))
        .await
        .map_err(io::Error::other)?
    {
        if !show_url {
            return Err(io::Error::other(
                "Could not open browser; try celeste provider add codex",
            ));
        }
        eprintln!("Could not open browser: {error}");
    }
    let code = tokio::time::timeout(CALLBACK_TIMEOUT, receive(listener, state))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Codex login timed out"))??;
    let tokens = request_tokens(
        TOKEN_URL,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", &redirect),
            ("client_id", CLIENT_ID),
            ("code_verifier", &verifier),
        ],
        None,
    )
    .await?;
    Ok(serde_json::to_string(&tokens)?)
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    token_type: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Tokens {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_at: Option<u64>,
    #[serde(default)]
    account_id: Option<String>,
}

impl std::fmt::Debug for Tokens {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CodexTokens")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

impl Tokens {
    pub fn parse(serialized: &str) -> io::Result<Self> {
        let tokens: Self =
            serde_json::from_str(serialized).map_err(|_| invalid("invalid Codex credential"))?;
        tokens.validate()?;
        Ok(tokens)
    }

    fn validate(&self) -> io::Result<()> {
        if self.access_token.trim().is_empty()
            || self.access_token.chars().any(char::is_control)
            || self
                .refresh_token
                .as_ref()
                .is_some_and(|token| token.trim().is_empty() || token.chars().any(char::is_control))
            || self
                .account_id
                .as_deref()
                .is_none_or(|id| id.trim().is_empty() || id.chars().any(char::is_control))
        {
            return Err(invalid("invalid Codex credential"));
        }
        Ok(())
    }

    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    pub fn account_id(&self) -> &str {
        self.account_id.as_deref().unwrap_or_default()
    }

    pub async fn refresh_if_needed(&mut self) -> io::Result<bool> {
        self.refresh_if_needed_at(TOKEN_URL).await
    }

    async fn refresh_if_needed_at(&mut self, endpoint: &str) -> io::Result<bool> {
        let Some(expires) = self.expires_at else {
            return Ok(false);
        };
        if expires > now()? + 60 {
            return Ok(false);
        }
        let refresh = self.refresh_token.clone().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Codex session expired; run `celeste provider add codex`",
            )
        })?;
        let updated = request_tokens(
            endpoint,
            &[
                ("grant_type", "refresh_token"),
                ("client_id", CLIENT_ID),
                ("refresh_token", &refresh),
            ],
            Some(self),
        )
        .await?;
        *self = updated;
        Ok(true)
    }
}

async fn request_tokens(
    url: &str,
    form: &[(&str, &str)],
    previous: Option<&Tokens>,
) -> io::Result<Tokens> {
    let client = Client::builder()
        .redirect(Policy::none())
        .timeout(TOKEN_TIMEOUT)
        .build()
        .map_err(|_| io::Error::other("could not initialize Codex token client"))?;
    let mut response = client
        .post(url)
        .form(form)
        .send()
        .await
        .map_err(|_| io::Error::other("could not reach Codex token endpoint"))?;
    if !response.status().is_success() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "Codex token request failed ({})",
                response.status().as_u16()
            ),
        ));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| invalid("invalid Codex token response"))?
    {
        if bytes.len() + chunk.len() > 1024 * 1024 {
            return Err(invalid("oversized Codex token response"));
        }
        bytes.extend_from_slice(&chunk);
    }
    let body: TokenResponse =
        serde_json::from_slice(&bytes).map_err(|_| invalid("invalid Codex token response"))?;
    if body
        .token_type
        .as_deref()
        .is_some_and(|kind| !kind.eq_ignore_ascii_case("bearer"))
    {
        return Err(invalid("unsupported Codex token type"));
    }
    let account_id = account_id_from_response(&body)
        .or_else(|| previous.and_then(|tokens| tokens.account_id.clone()))
        .ok_or_else(|| invalid("Codex token did not include a ChatGPT account ID"))?;
    let refresh_token = body
        .refresh_token
        .filter(|token| !token.trim().is_empty())
        .or_else(|| previous.and_then(|tokens| tokens.refresh_token.clone()));
    let tokens = Tokens {
        access_token: body.access_token,
        refresh_token,
        expires_at: Some(now()?.saturating_add(body.expires_in.unwrap_or(3600))),
        account_id: Some(account_id),
    };
    tokens.validate()?;
    Ok(tokens)
}

fn account_id_from_response(response: &TokenResponse) -> Option<String> {
    response
        .id_token
        .as_deref()
        .and_then(account_id_from_jwt)
        .or_else(|| account_id_from_jwt(&response.access_token))
}

fn account_id_from_jwt(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload))
        .ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let value = claims
        .get("chatgpt_account_id")
        .or_else(|| {
            claims
                .get("https://api.openai.com/auth")
                .and_then(|auth| auth.get("chatgpt_account_id"))
        })
        .or_else(|| {
            claims
                .get("organizations")
                .and_then(|organizations| organizations.as_array())
                .and_then(|organizations| organizations.first())
                .and_then(|organization| organization.get("id"))
        })?;
    value
        .as_str()
        .map(str::to_owned)
        .filter(|id| !id.trim().is_empty() && !id.chars().any(char::is_control))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::post;
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use tokio::net::TcpListener;

    fn jwt(claims: serde_json::Value) -> String {
        format!(
            "e30.{}.sig",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
        )
    }

    #[test]
    fn account_ids_are_read_from_flat_nested_and_organization_claims() {
        assert_eq!(
            account_id_from_jwt(&jwt(serde_json::json!({"chatgpt_account_id": "acct_flat"})))
                .as_deref(),
            Some("acct_flat")
        );
        assert_eq!(
            account_id_from_jwt(&jwt(serde_json::json!({
                "https://api.openai.com/auth": {"chatgpt_account_id": "acct_nested"}
            })))
            .as_deref(),
            Some("acct_nested")
        );
        assert_eq!(
            account_id_from_jwt(&jwt(serde_json::json!({
                "organizations": [{"id": "acct_org"}]
            })))
            .as_deref(),
            Some("acct_org")
        );
        assert_eq!(account_id_from_jwt("not-a-jwt"), None);
        assert_eq!(account_id_from_jwt(&jwt(serde_json::json!({}))), None);
    }

    #[test]
    fn authorization_url_uses_the_registered_loopback_and_pkce() {
        let url = reqwest::Url::parse(&authorization_url(
            "http://localhost:1455/auth/callback",
            "challenge",
            "state",
        ))
        .unwrap();
        assert!(url.as_str().starts_with(AUTHORIZE_URL));
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query["response_type"], "code");
        assert_eq!(query["client_id"], CLIENT_ID);
        assert_eq!(query["redirect_uri"], "http://localhost:1455/auth/callback");
        assert_eq!(query["scope"], SCOPE);
        assert_eq!(query["code_challenge"], "challenge");
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(query["state"], "state");
        assert_eq!(query["id_token_add_organizations"], "true");
        assert_eq!(query["codex_cli_simplified_flow"], "true");
        assert_eq!(query["originator"], "celeste");
    }

    #[tokio::test]
    async fn callback_ignores_bad_state_then_accepts_encoded_code() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!("http://{}{CALLBACK_PATH}", listener.local_addr().unwrap());
        let waiter = tokio::spawn(receive(listener, "expected".into()));
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        for query in ["state=wrong&code=bad", "code=bad"] {
            let response = client.get(format!("{url}?{query}")).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        let response = client
            .get(format!("{url}?state=expected&code=a%2Bb"))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        assert_eq!(waiter.await.unwrap().unwrap(), "a+b");
    }

    #[tokio::test]
    async fn token_exchange_and_refresh_preserve_or_replace_credentials() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let id_one = jwt(serde_json::json!({
            "https://api.openai.com/auth": {"chatgpt_account_id": "acct-1"}
        }));
        let id_three = jwt(serde_json::json!({"chatgpt_account_id": "acct-3"}));
        let exchange_body = serde_json::json!({
            "access_token": "at-1",
            "refresh_token": "rt-1",
            "id_token": id_one,
            "expires_in": 3600,
            "token_type": "Bearer"
        })
        .to_string();
        let rotate_body = serde_json::json!({
            "access_token": "at-2",
            "expires_in": 3600
        })
        .to_string();
        let replace_body = serde_json::json!({
            "access_token": "at-3",
            "refresh_token": "rt-3",
            "id_token": id_three,
            "expires_in": 3600
        })
        .to_string();
        let app = Router::new()
            .route(
                "/exchange",
                post(move |body: String| {
                    let exchange_body = exchange_body.clone();
                    async move {
                        assert!(body.contains("grant_type=authorization_code"));
                        assert!(body.contains("code=the-code"));
                        assert!(body.contains("client_id="));
                        assert!(body.contains("code_verifier=v"));
                        exchange_body
                    }
                }),
            )
            .route(
                "/rotate",
                post(move |body: String| {
                    let rotate_body = rotate_body.clone();
                    async move {
                        assert!(body.contains("grant_type=refresh_token"));
                        assert!(body.contains("refresh_token=rt-1"));
                        rotate_body
                    }
                }),
            )
            .route(
                "/replace",
                post(move || {
                    let replace_body = replace_body.clone();
                    async move { replace_body }
                }),
            )
            .route(
                "/reject",
                post(|| async { (StatusCode::UNAUTHORIZED, "private response") }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut tokens = request_tokens(
            &format!("{base}/exchange"),
            &[
                ("grant_type", "authorization_code"),
                ("code", "the-code"),
                ("client_id", CLIENT_ID),
                ("code_verifier", "v"),
            ],
            None,
        )
        .await
        .unwrap();
        assert_eq!(tokens.access_token(), "at-1");
        assert_eq!(tokens.refresh_token.as_deref(), Some("rt-1"));
        assert_eq!(tokens.account_id(), "acct-1");
        assert!(tokens.expires_at.unwrap() > now().unwrap() + 3000);

        tokens.expires_at = Some(1);
        assert!(
            tokens
                .refresh_if_needed_at(&format!("{base}/rotate"))
                .await
                .unwrap()
        );
        assert_eq!(tokens.access_token(), "at-2");
        assert_eq!(tokens.refresh_token.as_deref(), Some("rt-1"));
        assert_eq!(tokens.account_id(), "acct-1");

        tokens.expires_at = Some(1);
        assert!(
            tokens
                .refresh_if_needed_at(&format!("{base}/replace"))
                .await
                .unwrap()
        );
        assert_eq!(tokens.access_token(), "at-3");
        assert_eq!(tokens.refresh_token.as_deref(), Some("rt-3"));
        assert_eq!(tokens.account_id(), "acct-3");

        tokens.expires_at = Some(1);
        let error = tokens
            .refresh_if_needed_at(&format!("{base}/reject"))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(!error.to_string().contains("private response"));
        assert_eq!(tokens.access_token(), "at-3");
        server.abort();
    }

    #[tokio::test]
    async fn token_exchange_requires_an_account_id() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/token",
            post(|| async { r#"{"access_token":"opaque","refresh_token":"r","expires_in":60}"# }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let error = request_tokens(&format!("{base}/token"), &[("grant_type", "x")], None)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        server.abort();
    }

    #[test]
    fn credential_bundle_validation_and_redaction() {
        let valid = Tokens {
            access_token: "secret-access".into(),
            refresh_token: Some("secret-refresh".into()),
            expires_at: Some(10),
            account_id: Some("acct".into()),
        };
        assert!(valid.validate().is_ok());
        let parsed = Tokens::parse(&serde_json::to_string(&valid).unwrap()).unwrap();
        assert_eq!(parsed.account_id(), "acct");
        let debug = format!("{parsed:?}");
        assert!(!debug.contains("secret"));

        for tokens in [
            Tokens {
                access_token: String::new(),
                ..valid.clone()
            },
            Tokens {
                access_token: "line\nbreak".into(),
                ..valid.clone()
            },
            Tokens {
                account_id: None,
                ..valid.clone()
            },
            Tokens {
                refresh_token: Some(String::new()),
                ..valid.clone()
            },
        ] {
            assert!(tokens.validate().is_err());
            assert!(Tokens::parse(&serde_json::to_string(&tokens).unwrap()).is_err());
        }
        assert!(Tokens::parse("not-json").is_err());
    }

    #[tokio::test]
    async fn callback_ports_fall_through_when_the_first_is_busy() {
        let busy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let busy_port = busy.local_addr().unwrap().port();
        let listener = bind_callback(&[busy_port, 0]).await.unwrap();
        assert_ne!(listener.local_addr().unwrap().port(), busy_port);
    }
}
