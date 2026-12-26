use crate::{
    PidFile, Result, Server,
    sessions::{Attachment, Sessions},
};
use axum::{
    Extension, Json, Router,
    extract::{
        DefaultBodyLimit, Path, Request, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{
        StatusCode,
        header::{AUTHORIZATION, CACHE_CONTROL, ORIGIN},
    },
    middleware::{self, Next},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{delete, get, patch, post, put},
};
use celeste_core::{Model, ModelError};
use celeste_protocol::{
    ClientCommand, ENDPOINT_FILE, Endpoint, EventKind, IdleReason, MAX_FRAME, ProviderRegistration,
    ServerEvent, ThreadId, http::*,
};
use celeste_providers::{ProviderId, ProviderModel};
use futures_util::StreamExt;
use hyper::server::conn::http1;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use std::{
    io::{self, Write},
    net::Ipv4Addr,
    path::Path as FilePath,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::{OwnedSemaphorePermit, Semaphore, watch},
    task::{JoinSet, spawn_blocking},
    time::timeout,
};

pub(crate) fn resolve(provider: &str, name: &str) -> celeste_core::Result<Arc<dyn Model>> {
    let kind = provider
        .parse::<ProviderId>()
        .map_err(|message| ModelError::BadModel {
            model: name.into(),
            message,
        })?;
    if kind == ProviderId::Codex {
        return Err(ModelError::BadModel {
            model: name.into(),
            message: "sign in with provider add codex first".into(),
        });
    }
    Ok(Arc::new(ProviderModel::new(kind.config(), name)?))
}

fn save(path: &FilePath, value: &Endpoint) -> io::Result<()> {
    let text = ron::ser::to_string_pretty(value, ron::ser::PrettyConfig::default())
        .map_err(io::Error::other)?;
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    file.write_all(text.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn secret() -> io::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

pub struct Listener {
    socket: TcpListener,
    endpoint: Endpoint,
    server: Server,
    _pid: PidFile,
}
impl Drop for Listener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.server.config_dir().join(ENDPOINT_FILE));
    }
}

impl Listener {
    pub(crate) async fn bind(server: Server) -> Result<Self> {
        let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let endpoint = Endpoint {
            port: socket.local_addr()?.port(),
            token: secret()?,
        };
        let pid = PidFile::acquire(server.pid_path())?;
        save(&server.config_dir().join(ENDPOINT_FILE), &endpoint)?;
        Ok(Self {
            socket,
            endpoint,
            server,
            _pid: pid,
        })
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub async fn serve(self) -> Result<()> {
        let server = self.server.clone();
        let sessions = blocking(move || Sessions::new(server)).await?;
        let (_lifetime, shutdown) = watch::channel(());
        let routes = api()
            .with_state(Arc::new(sessions))
            .layer(Extension(shutdown));
        let capacity = Arc::new(Semaphore::new(128));
        let mut tasks = JoinSet::new();
        loop {
            tokio::select! {
                Some(_) = tasks.join_next(), if !tasks.is_empty() => (),
                conn = self.socket.accept() => {
                    let (stream, _) = conn?;
                    let Ok(permit) = capacity.clone().try_acquire_owned() else { continue };
                    if stream.set_nodelay(true).is_err() { continue; }
                    let auth = Arc::new(Auth {
                        endpoint: self.endpoint.clone(),
                        pending: Mutex::new(None),
                    });
                    let service = routes.clone()
                        .layer(Extension(Arc::new(permit)))
                        .layer(middleware::from_fn_with_state(auth, authenticate));
                    tasks.spawn(async move {
                        let _ = http1::Builder::new()
                            .timer(TokioTimer::new())
                            .header_read_timeout(Duration::from_secs(10))
                            .max_buf_size(32 * 1024)
                            .serve_connection(TokioIo::new(stream), TowerToHyperService::new(service))
                            .with_upgrades().await;
                    });
                }
            }
        }
    }
}

struct Auth {
    endpoint: Endpoint,
    pending: Mutex<Option<String>>,
}

async fn authenticate(State(auth): State<Arc<Auth>>, request: Request, next: Next) -> Response {
    if request.headers().contains_key(ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let pending = auth.pending.lock().unwrap().take();
    let mut reply = if request.uri().path() == AUTH && request.method() == "GET" {
        let Some(client) = request
            .headers()
            .get(CHALLENGE)
            .and_then(|v| v.to_str().ok())
        else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let Ok(server) = secret() else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        let Some(proof) = Handshake::new(&auth.endpoint, client, &server) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        *auth.pending.lock().unwrap() = Some(proof.client);
        (
            StatusCode::NO_CONTENT,
            [(CHALLENGE, server), (PROOF, proof.server)],
        )
            .into_response()
    } else {
        let Some(expected) = pending else {
            return StatusCode::UNAUTHORIZED.into_response();
        };
        if !request
            .headers()
            .get(AUTHORIZATION)
            .is_some_and(|v| v == expected.as_str())
        {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        match timeout(Duration::from_secs(90), next.run(request)).await {
            Ok(reply) => reply,
            Err(_) => StatusCode::REQUEST_TIMEOUT.into_response(),
        }
    };
    reply
        .headers_mut()
        .insert(CACHE_CONTROL, "no-store".parse().unwrap());
    reply
}

type App = Arc<Sessions>;

fn api() -> Router<App> {
    let routes = Router::new();
    let routes = routes
        .route(celeste_protocol::voice::PATH, get(crate::voice::upgrade))
        .layer(Extension(Arc::new(crate::voice::Service::default())));
    routes
        .route(AUTH, get(|| async { StatusCode::UNAUTHORIZED }))
        .route(WORKSPACES, get(workspaces).post(create_workspace))
        .route(
            &format!("{WORKSPACES}/{{id}}/sessions"),
            get(sessions).post(create_session),
        )
        .route(
            &format!("{SESSIONS}/{{id}}"),
            patch(update_session).delete(delete_session),
        )
        .route(&format!("{SESSIONS}/{{id}}/title"), put(set_title))
        .route(&format!("{SESSIONS}/{{id}}/threads"), get(threads))
        .route(&format!("{THREADS}/{{id}}"), delete(delete_thread))
        .route(&format!("{THREADS}/{{id}}/worker"), put(set_worker))
        .route(&format!("{THREADS}/{{id}}/workers/stop"), post(stop_worker))
        .route(&format!("{THREADS}/{{id}}/title"), put(set_thread_title))
        .route(&format!("{THREADS}/{{id}}/promote"), post(promote_thread))
        .route(&format!("{THREADS}/{{id}}/fork"), post(fork_thread))
        .route(&format!("{THREADS}/{{id}}/status"), post(status))
        .route(PREFERENCES, get(preferences).patch(update_preferences))
        .route(THREADS, get(list))
        .route(PROVIDERS, get(providers).post(add_provider))
        .route(TURNS, post(turn).layer(DefaultBodyLimit::max(MAX_FRAME)))
        .route(VALIDATE_MODEL, post(validate_model))
        .route(
            COMPLETIONS,
            post(complete).layer(DefaultBodyLimit::max(MAX_FRAME)),
        )
        .route(LIVE, get(live))
}

async fn workspaces(State(s): State<App>) -> Response {
    json(move || s.store.workspaces()).await
}

async fn create_workspace(State(s): State<App>, Json(body): Json<CreateWorkspace>) -> Response {
    json(move || s.create_workspace(&body.directory)).await
}

async fn sessions(State(s): State<App>, Path(id): Path<u64>) -> Response {
    json(move || s.store.sessions(id)).await
}

async fn create_session(
    State(s): State<App>,
    Path(id): Path<u64>,
    Json(body): Json<CreateSession>,
) -> Response {
    json(move || {
        s.store
            .create_session_with_web(id, &body.title, Some(s.server.registry.web_backend()?))
    })
    .await
}

async fn delete_session(State(s): State<App>, Path(id): Path<u64>) -> Response {
    json(move || s.delete_session(id)).await
}

async fn update_session(
    State(s): State<App>,
    Path(id): Path<u64>,
    Json(body): Json<UpdateSession>,
) -> Response {
    json(move || s.set_auto_approve(id, body.auto_approve)).await
}

async fn set_title(
    State(s): State<App>,
    Path(id): Path<u64>,
    Json(body): Json<SetTitle>,
) -> Response {
    json(move || s.set_title(id, &body.title)).await
}

async fn threads(State(s): State<App>, Path(id): Path<u64>) -> Response {
    json(move || s.store.threads(id)).await
}

async fn delete_thread(State(s): State<App>, Path(id): Path<ThreadId>) -> Response {
    json(move || s.delete_thread(id)).await
}

async fn stop_worker(
    State(s): State<App>,
    Path(id): Path<ThreadId>,
    Json(name): Json<String>,
) -> Response {
    json(move || s.stop_worker(id, &name)).await
}

async fn preferences(State(s): State<App>) -> Response {
    json(move || s.store.preferences()).await
}

async fn update_preferences(
    State(s): State<App>,
    Json(change): Json<celeste_protocol::PreferenceChange>,
) -> Response {
    json(move || s.update_preferences(change)).await
}

async fn set_worker(
    State(s): State<App>,
    Path(id): Path<ThreadId>,
    Json(body): Json<SetWorker>,
) -> Response {
    json(move || s.set_worker(id, body.worker)).await
}

async fn set_thread_title(
    State(s): State<App>,
    Path(id): Path<ThreadId>,
    Json(body): Json<SetTitle>,
) -> Response {
    json(move || s.set_thread_title(id, &body.title)).await
}

async fn promote_thread(State(s): State<App>, Path(id): Path<ThreadId>) -> Response {
    json(move || s.promote_thread(id)).await
}

async fn fork_thread(State(s): State<App>, Path(id): Path<ThreadId>) -> Response {
    json(move || s.fork_thread(id)).await
}

async fn list(State(s): State<App>) -> Response {
    json(move || s.list()).await
}

async fn status(State(s): State<App>, Path(id): Path<ThreadId>) -> Response {
    match s.status(id).await {
        Ok(report) => Json(report).into_response(),
        Err(error) => failure(error),
    }
}

async fn providers(State(s): State<App>) -> Response {
    json(move || s.server.registry.providers()).await
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    spawn_blocking(f).await.map_err(io::Error::other)?
}

async fn json<T: serde::Serialize + Send + 'static>(
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Response {
    match blocking(f).await {
        Ok(data) => Json(data).into_response(),
        Err(error) => failure(error),
    }
}

fn failure(error: io::Error) -> Response {
    let status = match error.kind() {
        io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => StatusCode::BAD_REQUEST,
        io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
        io::ErrorKind::WouldBlock => StatusCode::CONFLICT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, Json(error.to_string())).into_response()
}

async fn add_provider(
    State(s): State<App>,
    body: std::result::Result<Json<ProviderRegistration>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(registration)) = body else {
        return (
            StatusCode::BAD_REQUEST,
            Json("invalid provider registration"),
        )
            .into_response();
    };
    match s.server.registry.add(registration).await {
        Ok(provider) => Json(provider).into_response(),
        Err(error) => failure(error),
    }
}

async fn validate_model(State(s): State<App>, Json(body): Json<ValidateModel>) -> Response {
    json(move || {
        s.server
            .resolve_agent(&body.provider, &body.model)
            .map(drop)
            .map_err(|error| match error {
                ModelError::BadModel { .. } => io::Error::new(io::ErrorKind::InvalidInput, error),
                _ => io::Error::other(error),
            })
    })
    .await
}

async fn turn(State(s): State<App>, Json(body): Json<celeste_protocol::TurnRequest>) -> Response {
    let events = match blocking(move || s.server.prepare_turn(body)).await {
        Ok(events) => events,
        Err(error) => return failure(error),
    };
    Sse::new(events.map(|event| Event::default().json_data(event)))
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn complete(State(s): State<App>, Json(body): Json<Completion>) -> Response {
    let Completion {
        provider,
        model,
        request,
    } = body;
    let model = match blocking(move || {
        s.server
            .resolve_model(&provider, &model)
            .map_err(io::Error::other)
    })
    .await
    {
        Ok(model) => model,
        Err(error) => return failure(error),
    };
    let events = async_stream::stream! {
        let result = async_stream::try_stream! {
            let mut stream = model.stream(&request).await?;
            while let Some(delta) = stream.next().await {
                yield CompletionEvent::Delta(delta?);
            }
            yield CompletionEvent::Completed(stream.finish().await?);
        };
        tokio::pin!(result);
        while let Some(item) = result.next().await {
            let event = item.unwrap_or_else(|e: ModelError| CompletionEvent::Error(e.to_string()));
            yield Event::default().json_data(event);
        }
    };
    Sse::new(events)
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn live(
    State(sessions): State<App>,
    Extension(permit): Extension<Arc<OwnedSemaphorePermit>>,
    Extension(mut shutdown): Extension<watch::Receiver<()>>,
    upgrade: WebSocketUpgrade,
) -> Response {
    upgrade
        .max_frame_size(MAX_FRAME)
        .max_message_size(MAX_FRAME)
        .on_upgrade(move |mut socket| async move {
            let _permit = permit;
            tokio::select! {
                _ = shutdown.changed() => (),
                _ = interact(&mut socket, sessions) => (),
            }
        })
}

async fn receive<T: serde::de::DeserializeOwned>(socket: &mut WebSocket) -> io::Result<T> {
    loop {
        match socket.recv().await {
            Some(Ok(Message::Text(text))) => return Ok(serde_json::from_str(&text)?),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            _ => return Err(io::ErrorKind::UnexpectedEof.into()),
        }
    }
}

async fn send(socket: &mut WebSocket, data: &impl serde::Serialize) -> io::Result<()> {
    timeout(Duration::from_secs(60), send_record(socket, data)).await?
}

async fn send_record(socket: &mut WebSocket, data: &impl serde::Serialize) -> io::Result<()> {
    let text = serde_json::to_string(data)?;
    if text.len() <= CHUNK_SIZE {
        return socket
            .send(Message::Text(text.into()))
            .await
            .map_err(io::Error::other);
    }
    if text.len() > MAX_RECORD {
        return Err(io::Error::other("record exceeds size limit"));
    }
    let mut bytes = axum::body::Bytes::from(text);
    while !bytes.is_empty() {
        let part = bytes.split_to(CHUNK_SIZE.min(bytes.len()));
        socket
            .send(Message::Binary(part))
            .await
            .map_err(io::Error::other)?;
    }
    socket
        .send(Message::Binary(Default::default()))
        .await
        .map_err(io::Error::other)
}

async fn interact(socket: &mut WebSocket, sessions: App) -> io::Result<()> {
    let open: Open = timeout(Duration::from_secs(10), receive(socket)).await??;
    let result = blocking(move || match open {
        Open::Create {
            session_id,
            options,
        } => sessions.open(None, session_id, Some(options)),
        Open::Attach { id } => sessions.open(Some(id), None, None),
    })
    .await;
    let Attachment {
        active,
        snapshot,
        commands,
        mut events,
        pending,
        preview,
    } = match result {
        Ok(attachment) => attachment,
        Err(error) => {
            return send(
                socket,
                &Snapshot::Error {
                    error: error.to_string(),
                },
            )
            .await;
        }
    };
    let count = snapshot.history.len();
    let turn = snapshot.turn;
    send(
        socket,
        &Snapshot::Start {
            id: snapshot.id,
            options: snapshot.options,
            count,
            active,
            turn,
            pending: snapshot.pending,
        },
    )
    .await?;
    for item in snapshot.history.items {
        send(socket, &item).await?;
    }
    send(socket, &Snapshot::End).await?;
    for event in preview {
        send(socket, &event).await?;
    }
    for approval in pending {
        send(socket, &ServerEvent::Approval(approval)).await?;
    }
    loop {
        tokio::select! {
            command = receive::<ClientCommand>(socket) => {
                commands.send(command?).map_err(|_| io::Error::other("thread closed"))?;
            }
            event = events.recv() => {
                let event = event.map_err(io::Error::other)?;
                send(socket, event.as_ref()).await?;
                if let ServerEvent::Agent(event) = event.as_ref()
                    && matches!(event.kind, EventKind::Idle { reason: IdleReason::Shutdown })
                {
                    return Ok(());
                }
            }
        }
    }
}
