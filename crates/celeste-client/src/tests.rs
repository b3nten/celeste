use super::*;
use celeste_protocol::voice::{self, Command as VoiceCommand, Event as VoiceControl};
use futures_util::SinkExt as _;
use std::{net::Ipv4Addr, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};
use tokio_tungstenite::tungstenite::Message as WireMessage;

pub(crate) async fn endpoint() -> (TcpListener, Client) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let client = Client::new(Endpoint {
        port: listener.local_addr().unwrap().port(),
        token: format!("{}{}", "a".repeat(32), "b".repeat(32)),
    });
    (listener, client)
}

async fn headers(reader: &mut BufReader<TcpStream>) -> String {
    let mut request = String::new();
    while !request.ends_with("\r\n\r\n") {
        assert_ne!(reader.read_line(&mut request).await.unwrap(), 0);
    }
    request
}

fn field<'a>(request: &'a str, name: &str) -> Option<&'a str> {
    request
        .lines()
        .filter_map(|line| line.split_once(": "))
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

async fn verified_request(
    socket: &TcpListener,
    endpoint: &Endpoint,
) -> (BufReader<TcpStream>, String, Vec<u8>) {
    let (conn, _) = socket.accept().await.unwrap();
    let mut io = BufReader::new(conn);
    let hello = headers(&mut io).await;
    let server = "f".repeat(64);
    let proof = Handshake::new(endpoint, field(&hello, CHALLENGE).unwrap(), &server).unwrap();
    let reply = format!(
        "HTTP/1.1 204 No Content\r\n{CHALLENGE}: {server}\r\n{PROOF}: {}\r\n\r\n",
        proof.server
    );
    io.write_all(reply.as_bytes()).await.unwrap();
    let request = headers(&mut io).await;
    assert_eq!(field(&request, "authorization").unwrap(), proof.client);
    let len = field(&request, "content-length").unwrap_or("0");
    let mut body = vec![0; len.parse().unwrap()];
    io.read_exact(&mut body).await.unwrap();
    (io, request, body)
}

#[tokio::test]
async fn an_impostor_on_a_reused_port_never_receives_the_request() {
    let (socket, client) = endpoint().await;
    let peer = tokio::spawn(async move {
        for _ in 0..4 {
            let (conn, _) = socket.accept().await.unwrap();
            let mut io = BufReader::new(conn);
            let hello = headers(&mut io).await;
            assert!(hello.starts_with("GET /v3/auth HTTP/1.1\r\n"));
            assert!(!hello.contains(&"a".repeat(32)));
            assert!(!hello.contains(&"b".repeat(32)));
            assert!(!hello.contains("sensitive"));
            let nonce = field(&hello, CHALLENGE).unwrap();
            let echo = format!(
                "HTTP/1.1 204 No Content\r\n{CHALLENGE}: {nonce}\r\n{PROOF}: {nonce}\r\n\r\n"
            );
            io.write_all(echo.as_bytes()).await.unwrap();
            let mut rest = vec![];
            io.read_to_end(&mut rest).await.unwrap();
            assert!(rest.is_empty());
        }
    });
    assert!(matches!(client.list().await, Err(Error::Protocol)));
    assert!(matches!(
        client
            .add_provider(ProviderRegistration {
                id: ProviderId::OpenAi,
                api_key: Some("sensitive".into()),
            })
            .await,
        Err(Error::Protocol)
    ));
    assert!(
        client
            .model("provider", "model")
            .complete(&CompletionRequest::user("sensitive"))
            .await
            .is_err()
    );
    assert!(matches!(
        client
            .create(SessionOptions::new("provider", "sensitive"))
            .await,
        Err(Error::Protocol)
    ));
    peer.await.unwrap();
}

#[tokio::test]
async fn a_verified_connection_cannot_redirect_a_provider_registration() {
    let (socket, client) = endpoint().await;
    let endpoint = client.0.clone();
    let other = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let target = other.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut io, request, _) = verified_request(&socket, &endpoint).await;
        assert!(request.starts_with("POST /v3/providers HTTP/1.1\r\n"));
        let redirect = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{target}/\r\nContent-Length: 0\r\n\r\n"
        );
        io.write_all(redirect.as_bytes()).await.unwrap();
    });
    let registration = ProviderRegistration {
        id: ProviderId::Mistral,
        api_key: Some("sensitive".into()),
    };
    tokio::select! {
        result = client.add_provider(registration) => assert!(matches!(result, Err(Error::Server(_)))),
        _ = other.accept() => panic!("redirect followed"),
    }
    peer.await.unwrap();
}

#[tokio::test]
async fn thread_actions_return_metadata_without_attaching() {
    let (socket, client) = endpoint().await;
    let endpoint = client.0.clone();
    let peer = tokio::spawn(async move {
        let mut thread = serde_json::json!({
            "id": 42, "session_id": 7, "title": "Branch", "parent_thread_id": 31,
            "fork_point": 4, "options": SessionOptions::new("mock", "test")
        });
        let fork = thread.to_string();
        thread["title"] = "Revised".into();
        let session = serde_json::json!({
            "id": 7, "workspace_id": 1, "title": "Revised", "main_thread_id": 42, "auto_approve": false
        }).to_string();
        for (action, expected_body, response) in [
            ("POST /v3/threads/31/fork", "", fork),
            (
                "PUT /v3/threads/42/title",
                r#"{"title":"Revised"}"#,
                thread.to_string(),
            ),
            ("POST /v3/threads/42/promote", "", session.clone()),
            ("DELETE /v3/threads/31", "", session),
        ] {
            let (mut io, request, body) = verified_request(&socket, &endpoint).await;
            assert!(request.starts_with(&format!("{action} HTTP/1.1\r\n")));
            assert_eq!(body, expected_body.as_bytes());
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{response}",
                response.len()
            );
            io.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    let parent = ThreadId(31);
    let fork = client.fork_thread(parent).await.unwrap();
    assert_eq!(fork.parent_thread_id, Some(parent));
    assert_eq!(fork.fork_point, 4);
    let renamed = client.set_thread_title(fork.id, "Revised").await.unwrap();
    assert_eq!(renamed.title, "Revised");
    let session = client.promote_thread(renamed.id).await.unwrap();
    assert_eq!(session.main_thread_id, Some(fork.id));
    assert_eq!(client.delete_thread(parent).await.unwrap(), session);
    peer.await.unwrap();
}

#[tokio::test]
async fn premature_eof_is_not_a_successful_partial_answer() {
    let (socket, client) = endpoint().await;
    let endpoint = client.0.clone();
    let peer = tokio::spawn(async move {
        let (mut io, request, _) = verified_request(&socket, &endpoint).await;
        assert!(request.starts_with("POST /v3/completions HTTP/1.1\r\n"));
        let draft = CompletionEvent::Delta(celeste_core::Delta::text("draft"));
        let data = format!("data: {}\r\n\r\n", serde_json::to_string(&draft).unwrap());
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{data}",
            data.len()
        );
        io.write_all(reply.as_bytes()).await.unwrap();
    });
    let mut stream = client
        .model("provider", "model")
        .stream(&CompletionRequest::user("hi"))
        .await
        .unwrap();
    assert_eq!(
        stream.next().await.unwrap().unwrap(),
        celeste_core::Delta::text("draft")
    );
    assert!(stream.finish().await.is_err());
    peer.await.unwrap();
}

fn turn_request() -> TurnRequest {
    TurnRequest::new(
        ModelConfig {
            provider: "mock".into(),
            model: "test".into(),
            reasoning: None,
        },
        celeste_core::Message::user("hello"),
    )
}

#[tokio::test]
async fn turn_rejects_invalid_and_oversized_input_before_connecting() {
    let (_socket, client) = endpoint().await;
    let request = |input| TurnRequest::new(ModelConfig::new("mock", "test"), input);

    let error = client
        .turn(request(celeste_core::Message::assistant("hi")))
        .await
        .err()
        .unwrap();
    assert!(
        matches!(error, Error::Server(ref message) if message.contains("nonempty user message")),
        "{error}"
    );

    let attachment = celeste_core::Attachment::new(
        "big.png",
        "image/png",
        vec![0; celeste_protocol::MAX_INPUT + 1],
    );
    let message = celeste_core::Message::new(
        celeste_core::Role::User,
        vec![celeste_core::Part::Attachment(attachment)],
    );
    let error = client.turn(request(message)).await.err().unwrap();
    assert!(
        matches!(error, Error::Server(ref message) if message.contains("8 MiB") && message.contains("budget")),
        "{error}"
    );

    let input = celeste_core::Message::user("\"".repeat(celeste_protocol::MAX_INPUT));
    let error = client.turn(request(input)).await.err().unwrap();
    assert!(
        matches!(error, Error::Server(ref message) if message.contains("size limit")),
        "{error}"
    );
}

#[tokio::test]
async fn turn_streams_events_and_finish_returns_the_terminal_result() {
    let (socket, client) = endpoint().await;
    let endpoint = client.0.clone();
    let usage = celeste_core::Usage {
        input_tokens: 7,
        output_tokens: 3,
        cached_input_tokens: None,
        reasoning_tokens: None,
    };
    let peer = tokio::spawn(async move {
        let (mut io, request, body) = verified_request(&socket, &endpoint).await;
        assert!(request.starts_with("POST /v3/turns HTTP/1.1\r\n"));
        let request: TurnRequest = serde_json::from_slice(&body).unwrap();
        assert_eq!(request.model.provider, "mock");
        assert_eq!(request.model.model, "test");
        assert_eq!(request.input.text(), "hello");
        let events = [
            celeste_protocol::TurnEvent::Event(EventKind::TurnStarted {
                turn: celeste_protocol::TurnId(1),
            }),
            celeste_protocol::TurnEvent::Event(EventKind::Committed {
                content: celeste_core::Message::user("hello"),
            }),
            celeste_protocol::TurnEvent::Event(EventKind::Delta {
                delta: celeste_core::Delta::text("done"),
            }),
            celeste_protocol::TurnEvent::Event(EventKind::Committed {
                content: celeste_core::Message::assistant("done"),
            }),
            celeste_protocol::TurnEvent::Completed(usage),
        ];
        let mut data = String::new();
        for event in events {
            data.push_str("data: ");
            data.push_str(&serde_json::to_string(&event).unwrap());
            data.push_str("\r\n\r\n");
        }
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{data}",
            data.len()
        );
        io.write_all(reply.as_bytes()).await.unwrap();
    });
    let mut stream = client.turn(turn_request()).await.unwrap();
    assert_eq!(
        stream.next().await.unwrap().unwrap(),
        EventKind::TurnStarted {
            turn: celeste_protocol::TurnId(1)
        }
    );
    let completed = stream.finish().await.unwrap();
    assert_eq!(completed.answer, celeste_core::Message::assistant("done"));
    assert_eq!(
        completed.messages,
        vec![
            celeste_core::Message::user("hello"),
            celeste_core::Message::assistant("done")
        ]
    );
    assert_eq!(completed.usage.input_tokens, 7);
    assert_eq!(completed.usage.output_tokens, 3);
    peer.await.unwrap();
}

#[tokio::test]
async fn turn_fails_when_the_stream_ends_without_a_terminal_result() {
    let (socket, client) = endpoint().await;
    let endpoint = client.0.clone();
    let peer = tokio::spawn(async move {
        let (mut io, request, _) = verified_request(&socket, &endpoint).await;
        assert!(request.starts_with("POST /v3/turns HTTP/1.1\r\n"));
        let event = celeste_protocol::TurnEvent::Event(EventKind::Delta {
            delta: celeste_core::Delta::text("draft"),
        });
        let data = format!("data: {}\r\n\r\n", serde_json::to_string(&event).unwrap());
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{data}",
            data.len()
        );
        io.write_all(reply.as_bytes()).await.unwrap();
    });
    let mut stream = client.turn(turn_request()).await.unwrap();
    assert_eq!(
        stream.next().await.unwrap().unwrap(),
        EventKind::Delta {
            delta: celeste_core::Delta::text("draft")
        }
    );
    assert!(matches!(stream.finish().await, Err(Error::Protocol)));
    peer.await.unwrap();
}

#[tokio::test]
async fn turn_surfaces_a_server_error_event() {
    let (socket, client) = endpoint().await;
    let endpoint = client.0.clone();
    let peer = tokio::spawn(async move {
        let (mut io, _, _) = verified_request(&socket, &endpoint).await;
        let event = celeste_protocol::TurnEvent::Error("boom".into());
        let data = format!("data: {}\r\n\r\n", serde_json::to_string(&event).unwrap());
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{data}",
            data.len()
        );
        io.write_all(reply.as_bytes()).await.unwrap();
    });
    let stream = client.turn(turn_request()).await.unwrap();
    assert!(matches!(stream.finish().await, Err(Error::Server(message)) if message == "boom"));
    peer.await.unwrap();
}

#[tokio::test]
async fn turn_finish_returns_the_result_after_the_stream_was_consumed() {
    let (socket, client) = endpoint().await;
    let endpoint = client.0.clone();
    let peer = tokio::spawn(async move {
        let (mut io, _, _) = verified_request(&socket, &endpoint).await;
        let events = [
            celeste_protocol::TurnEvent::Event(EventKind::Committed {
                content: celeste_core::Message::assistant("done"),
            }),
            celeste_protocol::TurnEvent::Completed(celeste_core::Usage {
                input_tokens: 1,
                output_tokens: 2,
                cached_input_tokens: None,
                reasoning_tokens: None,
            }),
        ];
        let mut data = String::new();
        for event in events {
            data.push_str("data: ");
            data.push_str(&serde_json::to_string(&event).unwrap());
            data.push_str("\r\n\r\n");
        }
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{data}",
            data.len()
        );
        io.write_all(reply.as_bytes()).await.unwrap();
    });
    let mut stream = client.turn(turn_request()).await.unwrap();
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.unwrap());
    }
    assert_eq!(events.len(), 1);
    let completed = stream.finish().await.unwrap();
    assert_eq!(completed.answer.text(), "done");
    assert_eq!(
        completed.messages,
        vec![celeste_core::Message::assistant("done")]
    );
    assert_eq!(completed.usage.output_tokens, 2);
    peer.await.unwrap();
}

pub(crate) async fn voice_socket(
    socket: &TcpListener,
    endpoint: &Endpoint,
) -> tokio_tungstenite::WebSocketStream<TcpStream> {
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    let (conn, _) = socket.accept().await.unwrap();
    let mut io = BufReader::new(conn);
    let hello = headers(&mut io).await;
    let server = "f".repeat(64);
    let proof = Handshake::new(endpoint, field(&hello, CHALLENGE).unwrap(), &server).unwrap();
    let reply = format!(
        "HTTP/1.1 204 No Content\r\n{CHALLENGE}: {server}\r\n{PROOF}: {}\r\n\r\n",
        proof.server
    );
    io.write_all(reply.as_bytes()).await.unwrap();
    let stream = io.into_inner();
    let expected = proof.client;
    tokio_tungstenite::accept_hdr_async(stream, move |request: &Request, response: Response| {
        assert_eq!(request.method().as_str(), "GET");
        assert_eq!(request.uri().path(), voice::PATH);
        assert_eq!(
            request
                .headers()
                .get("authorization")
                .unwrap()
                .to_str()
                .unwrap(),
            expected.as_str()
        );
        assert_eq!(
            request.headers().get("upgrade").unwrap().to_str().unwrap(),
            "websocket"
        );
        Ok(response)
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn voice_requires_an_authenticated_websocket_upgrade() {
    let (socket, client) = endpoint().await;
    let endpoint = client.0.clone();
    let peer = tokio::spawn(async move {
        let (mut io, request, _) = verified_request(&socket, &endpoint).await;
        assert!(request.starts_with(&format!("GET {} HTTP/1.1\r\n", voice::PATH)));
        assert_eq!(field(&request, "upgrade").unwrap(), "websocket");
        assert!(field(&request, "sec-websocket-key").is_some());
        io.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    });
    assert!(matches!(client.voice().await, Err(Error::Protocol)));
    peer.await.unwrap();
}

#[tokio::test]
async fn voice_sends_control_and_audio_and_receives_events_concurrently() {
    let (socket, client) = endpoint().await;
    let endpoint = client.0.clone();
    let samples: Vec<f32> = (0..voice::INPUT_SAMPLES)
        .map(|i| (i as f32 / voice::INPUT_SAMPLES as f32) * 2.0 - 1.0)
        .collect();
    let sent_samples = samples.clone();
    let peer = tokio::spawn(async move {
        let mut ws = voice_socket(&socket, &endpoint).await;
        let WireMessage::Text(text) = ws.next().await.unwrap().unwrap() else {
            panic!("expected a text control command");
        };
        assert_eq!(
            text.as_str(),
            serde_json::to_string(&VoiceCommand::Start { web: true }).unwrap()
        );
        let WireMessage::Binary(bytes) = ws.next().await.unwrap().unwrap() else {
            panic!("expected a binary audio frame");
        };
        assert_eq!(bytes.len(), voice::INPUT_SAMPLES * 2);
        assert_eq!(
            bytes.as_ref(),
            voice::encode_input(&sent_samples).unwrap().as_slice()
        );
        let event = VoiceControl::Transcript {
            text: "hello".into(),
        };
        ws.send(WireMessage::Text(
            serde_json::to_string(&event).unwrap().into(),
        ))
        .await
        .unwrap();
        let mut audio = 7u64.to_le_bytes().to_vec();
        audio.extend_from_slice(&0i16.to_le_bytes());
        audio.extend_from_slice(&16384i16.to_le_bytes());
        audio.extend_from_slice(&(-32768i16).to_le_bytes());
        ws.send(WireMessage::Binary(audio.clone().into()))
            .await
            .unwrap();
        audio
    });

    let voice = client.voice().await.unwrap();
    let (mut sender, mut receiver) = voice.split();
    let send_samples = samples.clone();
    let send = tokio::spawn(async move {
        sender
            .send(&VoiceCommand::Start { web: true })
            .await
            .unwrap();
        sender.audio(&send_samples).await.unwrap();
        sender
    });
    let receive = tokio::spawn(async move {
        let control = receiver.next().await.unwrap();
        let audio = receiver.next().await.unwrap();
        (receiver, control, audio)
    });
    let (sender, (receiver, control, audio)) =
        tokio::time::timeout(Duration::from_secs(5), async {
            (send.await.unwrap(), receive.await.unwrap())
        })
        .await
        .unwrap();
    let raw_audio = peer.await.unwrap();
    drop(sender);
    drop(receiver);

    match control {
        VoiceEvent::Control(event) => assert_eq!(
            serde_json::to_value(&event).unwrap(),
            serde_json::to_value(&VoiceControl::Transcript {
                text: "hello".into()
            })
            .unwrap()
        ),
        other => panic!("expected a control event, got {other:?}"),
    }
    assert_eq!(&raw_audio[..8], &7u64.to_le_bytes());
    let (expected_id, expected_samples) = voice::decode_output(&raw_audio).unwrap();
    match audio {
        VoiceEvent::Audio { id, samples } => {
            assert_eq!(id, 7);
            assert_eq!(id, expected_id);
            assert_eq!(samples.len(), 3);
            assert_eq!(samples, expected_samples);
        }
        other => panic!("expected an audio event, got {other:?}"),
    }
}

#[tokio::test]
async fn voice_sender_validates_audio_length_before_sending() {
    let (socket, client) = endpoint().await;
    let endpoint = client.0.clone();
    let peer = tokio::spawn(async move {
        let mut ws = voice_socket(&socket, &endpoint).await;
        let WireMessage::Binary(bytes) = ws.next().await.unwrap().unwrap() else {
            panic!("expected a binary audio frame");
        };
        assert_eq!(bytes.len(), voice::INPUT_SAMPLES * 2);
        let WireMessage::Text(text) = ws.next().await.unwrap().unwrap() else {
            panic!("expected a text control command");
        };
        assert_eq!(
            text.as_str(),
            serde_json::to_string(&VoiceCommand::Start { web: false }).unwrap()
        );
    });

    let voice = client.voice().await.unwrap();
    let (mut sender, _receiver) = voice.split();
    for len in [
        0usize,
        1,
        voice::INPUT_SAMPLES - 1,
        voice::INPUT_SAMPLES + 1,
    ] {
        let error = sender.audio(&vec![0.0; len]).await.unwrap_err();
        assert!(
            matches!(error, Error::Server(ref message) if message.contains("512")),
            "{error}"
        );
    }
    sender
        .audio(&vec![0.0; voice::INPUT_SAMPLES])
        .await
        .unwrap();
    sender
        .send(&VoiceCommand::Start { web: false })
        .await
        .unwrap();
    drop(sender);
    peer.await.unwrap();
}

#[tokio::test]
async fn voice_receiver_validates_server_frames() {
    let (socket, client) = endpoint().await;
    let endpoint = client.0.clone();
    let peer = tokio::spawn(async move {
        let mut ws = voice_socket(&socket, &endpoint).await;
        let malformed = vec![
            vec![0u8; 8],
            vec![0u8; 7],
            vec![0u8; 8 + (voice::MAX_AUDIO_SAMPLES + 1) * 2],
            vec![0u8; 9],
        ];
        for bytes in malformed {
            ws.send(WireMessage::Binary(bytes.into())).await.unwrap();
        }
        for text in ["{", "{}"] {
            ws.send(WireMessage::Text(text.to_owned().into()))
                .await
                .unwrap();
        }
        let mut one = 11u64.to_le_bytes().to_vec();
        one.extend_from_slice(&1i16.to_le_bytes());
        ws.send(WireMessage::Binary(one.into())).await.unwrap();
        let mut many = 12u64.to_le_bytes().to_vec();
        for _ in 0..voice::MAX_AUDIO_SAMPLES {
            many.extend_from_slice(&2i16.to_le_bytes());
        }
        ws.send(WireMessage::Binary(many.into())).await.unwrap();
        ws.send(WireMessage::Text(
            serde_json::to_string(&VoiceControl::SpeechStarted)
                .unwrap()
                .into(),
        ))
        .await
        .unwrap();
    });

    let voice = client.voice().await.unwrap();
    let (_sender, mut receiver) = voice.split();
    for _ in 0..6 {
        assert!(matches!(receiver.next().await, Err(Error::Protocol)));
    }
    match receiver.next().await.unwrap() {
        VoiceEvent::Audio { id, samples } => {
            assert_eq!(id, 11);
            assert_eq!(samples.len(), 1);
        }
        other => panic!("expected one-sample audio, got {other:?}"),
    }
    match receiver.next().await.unwrap() {
        VoiceEvent::Audio { id, samples } => {
            assert_eq!(id, 12);
            assert_eq!(samples.len(), voice::MAX_AUDIO_SAMPLES);
        }
        other => panic!("expected full-size audio, got {other:?}"),
    }
    match receiver.next().await.unwrap() {
        VoiceEvent::Control(event) => assert_eq!(
            serde_json::to_value(&event).unwrap(),
            serde_json::to_value(&VoiceControl::SpeechStarted).unwrap()
        ),
        other => panic!("expected a control event, got {other:?}"),
    }
    peer.await.unwrap();
}

#[tokio::test]
async fn voice_receiver_treats_close_as_eof() {
    let (socket, client) = endpoint().await;
    let endpoint = client.0.clone();
    let peer = tokio::spawn(async move {
        let mut ws = voice_socket(&socket, &endpoint).await;
        ws.send(WireMessage::Close(None)).await.unwrap();
    });

    let voice = client.voice().await.unwrap();
    let (_sender, mut receiver) = voice.split();
    let error = tokio::time::timeout(Duration::from_secs(5), receiver.next())
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(error, Error::Io(ref e) if e.kind() == std::io::ErrorKind::UnexpectedEof),
        "{error}"
    );
    peer.await.unwrap();
}

#[tokio::test]
async fn voice_halves_keep_the_connection_alive_independently() {
    let (socket, client) = endpoint().await;
    let endpoint = client.0.clone();
    let peer = tokio::spawn(async move {
        let mut ws = voice_socket(&socket, &endpoint).await;
        let WireMessage::Binary(bytes) = ws.next().await.unwrap().unwrap() else {
            panic!("expected a binary audio frame");
        };
        assert_eq!(bytes.len(), voice::INPUT_SAMPLES * 2);
        drop(ws);

        let mut ws = voice_socket(&socket, &endpoint).await;
        let event = VoiceControl::Done { id: 3 };
        ws.send(WireMessage::Text(
            serde_json::to_string(&event).unwrap().into(),
        ))
        .await
        .unwrap();
        let _ = ws.next().await;
    });

    let voice = client.voice().await.unwrap();
    let (mut sender, receiver) = voice.split();
    drop(receiver);
    sender
        .audio(&vec![0.0; voice::INPUT_SAMPLES])
        .await
        .unwrap();
    drop(sender);

    let voice = client.voice().await.unwrap();
    let (sender, mut receiver) = voice.split();
    drop(sender);
    match tokio::time::timeout(Duration::from_secs(5), receiver.next())
        .await
        .unwrap()
        .unwrap()
    {
        VoiceEvent::Control(event) => assert_eq!(
            serde_json::to_value(&event).unwrap(),
            serde_json::to_value(&VoiceControl::Done { id: 3 }).unwrap()
        ),
        other => panic!("expected a control event, got {other:?}"),
    }
    drop(receiver);
    peer.await.unwrap();
}

#[tokio::test]
async fn dropping_both_voice_halves_closes_the_websocket() {
    let (socket, client) = endpoint().await;
    let endpoint = client.0.clone();
    let peer = tokio::spawn(async move {
        let mut ws = voice_socket(&socket, &endpoint).await;
        let next = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("connection stayed open");
        assert!(
            !matches!(next, Some(Ok(_))),
            "unexpected frame after dropping both halves"
        );
    });

    let voice = client.voice().await.unwrap();
    let (sender, receiver) = voice.split();
    drop(sender);
    drop(receiver);
    peer.await.unwrap();
}
