use crate::{Client, Error, Result, encode};
use celeste_core::{Message, Role};
use celeste_protocol::{
    EventKind, MAX_FRAME, TurnEvent, TurnRequest, TurnResult,
    http::{MAX_RECORD, TURNS},
};
use futures_util::{Stream, StreamExt, TryStreamExt};
use http_body_util::BodyExt;
use hyper::Method;
use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};
use tokio_util::{
    codec::{FramedRead, LinesCodec},
    io::StreamReader,
};

/// A turn's events as they arrive, ending with the server's terminal result.
/// Call [`TurnStream::finish`] to drain the stream and collect that result.
pub struct TurnStream {
    inner: Pin<Box<dyn Stream<Item = Result<TurnEvent>> + Send>>,
    messages: Vec<Message>,
    answer: Option<Message>,
    result: Option<TurnResult>,
    done: bool,
}

impl TurnStream {
    /// Drains the stream through its terminal result. A stream that ends
    /// without one is a truncated reply, not a successful partial turn.
    pub async fn finish(mut self) -> Result<TurnResult> {
        if let Some(result) = self.result.take() {
            return Ok(result);
        }
        while let Some(item) = self.next().await {
            item?;
        }
        self.result.take().ok_or(Error::Protocol)
    }
}

impl Stream for TurnStream {
    type Item = Result<EventKind>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(None);
        }
        match this.inner.as_mut().poll_next(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) => {
                this.done = true;
                Poll::Ready(Some(Err(Error::Protocol)))
            }
            Poll::Ready(Some(Err(error))) => {
                this.done = true;
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(Some(Ok(TurnEvent::Event(kind)))) => {
                if let EventKind::Committed { content } = &kind {
                    this.messages.push(content.clone());
                    if content.role == Role::Assistant {
                        this.answer = Some(content.clone());
                    }
                }
                Poll::Ready(Some(Ok(kind)))
            }
            Poll::Ready(Some(Ok(TurnEvent::Completed(usage)))) => {
                this.done = true;
                match this.answer.take() {
                    Some(answer) => {
                        this.result = Some(TurnResult {
                            answer,
                            messages: std::mem::take(&mut this.messages),
                            usage,
                        });
                        Poll::Ready(None)
                    }
                    None => Poll::Ready(Some(Err(Error::Protocol))),
                }
            }
            Poll::Ready(Some(Ok(TurnEvent::Error(error)))) => {
                this.done = true;
                Poll::Ready(Some(Err(Error::Server(error))))
            }
        }
    }
}

impl Client {
    /// Runs one turn over HTTP, streaming its events as server-sent data
    /// records until the terminal [`TurnEvent::Completed`] result.
    pub async fn turn(&self, request: TurnRequest) -> Result<TurnStream> {
        celeste_protocol::validate_input(&request.input).map_err(Error::Server)?;
        let body = encode(&request)?;
        if body.len() > MAX_FRAME {
            return Err(Error::Server("turn request exceeds size limit".into()));
        }
        let reply = self.request(Method::POST, TURNS, body).await?;
        let reader = StreamReader::new(
            reply
                .response
                .into_body()
                .into_data_stream()
                .map_err(io::Error::other),
        );
        let mut lines = FramedRead::new(reader, LinesCodec::new_with_max_length(MAX_RECORD));
        let driver = reply.driver;
        let inner = async_stream::stream! {
            let _driver = driver;
            let mut data = String::new();
            while let Some(line) = lines.next().await {
                let line = match line {
                    Ok(line) => line,
                    Err(error) => {
                        yield Err(Error::Io(io::Error::other(error)));
                        return;
                    }
                };
                if let Some(value) = line.strip_prefix("data:") {
                    if data.len() + value.len() > MAX_RECORD {
                        yield Err(Error::Protocol);
                        return;
                    }
                    data.push_str(value);
                    data.push('\n');
                } else if line.is_empty() && !data.is_empty() {
                    let event = serde_json::from_str::<TurnEvent>(&data);
                    data.clear();
                    match event {
                        Ok(event) => {
                            let terminal = !matches!(event, TurnEvent::Event(_));
                            yield Ok(event);
                            if terminal {
                                return;
                            }
                        }
                        Err(_) => {
                            yield Err(Error::Protocol);
                            return;
                        }
                    }
                }
            }
        };
        Ok(TurnStream {
            inner: Box::pin(inner),
            messages: Vec::new(),
            answer: None,
            result: None,
            done: false,
        })
    }
}
