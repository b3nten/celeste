use crate::{Client, Error, Result};
use celeste_protocol::{MAX_FRAME, http::*};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    client::conn::http1,
    header::{AUTHORIZATION, CONTENT_TYPE, HOST},
};
use hyper_util::rt::TokioIo;
use std::{io, net::Ipv4Addr, time::Duration};
use tokio::{net::TcpStream, task::AbortHandle, time::timeout};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, handshake::derive_accept_key};

pub(crate) struct Driver(AbortHandle);

impl Drop for Driver {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) struct Reply {
    pub response: Response<Incoming>,
    pub driver: Driver,
}

impl Reply {
    pub async fn bytes(self) -> Result<Bytes> {
        let body = Limited::new(self.response.into_body(), MAX_FRAME * 2);
        let bytes = timeout(Duration::from_secs(60), body.collect())
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
            .map_err(io::Error::other)?;
        Ok(bytes.to_bytes())
    }
}

fn header<'a>(response: &'a Response<Incoming>, name: &str) -> Result<&'a str> {
    response
        .headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .ok_or(Error::Protocol)
}

impl Client {
    async fn connect(&self) -> Result<(http1::SendRequest<Full<Bytes>>, Driver, String)> {
        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, self.0.port)).await?;
        stream.set_nodelay(true)?;
        let (mut sender, conn) = http1::handshake(TokioIo::new(stream))
            .await
            .map_err(io::Error::other)?;
        let driver = Driver(tokio::spawn(conn.with_upgrades()).abort_handle());
        let mut nonce = [0u8; 32];
        getrandom::fill(&mut nonce).map_err(|e| io::Error::other(e.to_string()))?;
        let client = nonce.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let hello = Request::get(AUTH)
            .header(HOST, self.host())
            .header(CHALLENGE, &client)
            .body(Full::default())
            .map_err(io::Error::other)?;
        let reply = sender.send_request(hello).await.map_err(io::Error::other)?;
        if reply.status() != StatusCode::NO_CONTENT {
            return Err(Error::Protocol);
        }
        let proof = Handshake::new(&self.0, &client, header(&reply, CHALLENGE)?)
            .ok_or_else(|| Error::Server("invalid celeste authentication data".into()))?;
        if header(&reply, PROOF)? != proof.server {
            return Err(Error::Protocol);
        }
        sender.ready().await.map_err(io::Error::other)?;
        Ok((sender, driver, proof.client))
    }

    fn host(&self) -> String {
        format!("127.0.0.1:{}", self.0.port)
    }

    pub(crate) async fn request(&self, method: Method, path: &str, body: Vec<u8>) -> Result<Reply> {
        let (mut sender, driver, proof) =
            timeout(Duration::from_secs(10), self.connect())
                .await
                .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
        let mut request = if is_websocket(path) {
            let request = format!("ws://{}{path}", self.host())
                .into_client_request()
                .map_err(|_| Error::Protocol)?;
            let mut request = request.map(|_| Full::default());
            *request.uri_mut() = path.parse().map_err(|_| Error::Protocol)?;
            request
        } else {
            Request::builder()
                .method(method)
                .uri(path)
                .header(HOST, self.host())
                .header(CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(body)))
                .map_err(io::Error::other)?
        };
        let expected_accept = request
            .headers()
            .get("sec-websocket-key")
            .map(|key| derive_accept_key(key.as_bytes()));
        let mut authorization =
            hyper::header::HeaderValue::from_str(&proof).map_err(|_| Error::Protocol)?;
        authorization.set_sensitive(true);
        request.headers_mut().insert(AUTHORIZATION, authorization);
        let response = timeout(Duration::from_secs(120), sender.send_request(request))
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
            .map_err(io::Error::other)?;
        let reply = Reply { response, driver };
        let status = reply.response.status();
        if status == StatusCode::SWITCHING_PROTOCOLS {
            let expected = expected_accept.ok_or(Error::Protocol)?;
            if header(&reply.response, "sec-websocket-accept")? != expected
                || !header(&reply.response, "upgrade")?.eq_ignore_ascii_case("websocket")
                || !header(&reply.response, "connection")?
                    .split(',')
                    .any(|v| v.trim().eq_ignore_ascii_case("upgrade"))
            {
                return Err(Error::Protocol);
            }
            return Ok(reply);
        }
        if !status.is_success() {
            let bytes = reply.bytes().await?;
            let message =
                serde_json::from_slice::<String>(&bytes).unwrap_or_else(|_| status.to_string());
            return Err(Error::Server(message));
        }
        if is_websocket(path)
            || ((path == COMPLETIONS || path == TURNS)
                && !header(&reply.response, "content-type")?.starts_with("text/event-stream"))
        {
            return Err(Error::Protocol);
        }
        Ok(reply)
    }
}

fn is_websocket(path: &str) -> bool {
    path == LIVE || path == celeste_protocol::voice::PATH
}
