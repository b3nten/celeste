//! Client-owned tools for an ephemeral realtime conversation: the client owns
//! validation, authorization and execution; the server correlates and bounds calls.

use std::{
    collections::{HashMap, HashSet},
    io,
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use celeste_core::{
    ToolCall, ToolContext, ToolError, ToolExecutor, ToolOutput, ToolResult, ToolSpec, ToolStatus,
};
use celeste_protocol::voice::Event;
use serde_json::Value;
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, sleep_until},
};

const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_TOOLS: usize = 32;
const MAX_NAME: usize = 64;
const MAX_SCHEMA: usize = 16 * 1024;
const MAX_ARGUMENTS: usize = 16 * 1024;

const CANCELLED: &str = "client tool cancelled before returning a result; the call may still have run and was not retried";
const DISCONNECTED: &str = "client disconnected before returning a tool result; the call may still have run and was not retried";

type Outcome = Result<Result<String, String>, Abort>;

#[derive(Clone, Copy)]
enum Abort {
    Cancelled,
    Disconnected,
}

pub(super) struct Remote {
    specs: Vec<ToolSpec>,
    names: HashSet<String>,
    events: mpsc::Sender<Event>,
    next: AtomicU64,
    timeout: Duration,
    pending: Mutex<Pending>,
}

#[derive(Default)]
struct Pending {
    requests: HashMap<u64, oneshot::Sender<Outcome>>,
    closed: bool,
}

impl Remote {
    pub fn new(specs: Vec<ToolSpec>, events: mpsc::Sender<Event>) -> io::Result<Self> {
        Self::with_timeout(specs, events, TIMEOUT)
    }

    fn with_timeout(
        specs: Vec<ToolSpec>,
        events: mpsc::Sender<Event>,
        timeout: Duration,
    ) -> io::Result<Self> {
        if specs.len() > MAX_TOOLS {
            return Err(invalid(format!("at most {MAX_TOOLS} client tools")));
        }
        let mut names = HashSet::with_capacity(specs.len());
        for spec in &specs {
            validate_spec(spec)?;
            if !names.insert(spec.name.clone()) {
                return Err(invalid(format!("duplicate client tool {:?}", spec.name)));
            }
        }
        Ok(Self {
            specs,
            names,
            events,
            next: AtomicU64::new(1),
            timeout,
            pending: Mutex::new(Pending::default()),
        })
    }

    pub fn pending(&self, request: u64) -> bool {
        self.lock().requests.contains_key(&request)
    }

    pub fn resolve(&self, request: u64, result: Result<String, String>) -> bool {
        let Some(reply) = self.lock().requests.remove(&request) else {
            return false;
        };
        reply.send(Ok(result)).is_ok()
    }

    pub fn cancel_pending(&self) {
        self.stop(false, Abort::Cancelled);
    }

    pub fn close(&self) {
        self.stop(true, Abort::Disconnected);
    }

    fn stop(&self, closed: bool, abort: Abort) {
        let mut state = self.lock();
        state.closed |= closed;
        let drained: Vec<_> = state.requests.drain().collect();
        drop(state);
        for (request, reply) in drained {
            let _ = self.events.try_send(Event::ToolCancel { request });
            let _ = reply.send(Err(abort));
        }
    }

    fn lock(&self) -> MutexGuard<'_, Pending> {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn abandon(&self, request: u64) {
        if self.lock().requests.remove(&request).is_some() {
            // A drop cannot await a slow consumer. If the bounded channel is
            // full, the client will still reject the eventual late result.
            let _ = self.events.try_send(Event::ToolCancel { request });
        }
    }

    async fn run(&self, call: &ToolCall, ctx: &ToolContext) -> ToolResult {
        if !self.names.contains(&call.name) {
            return invalid_result(call, format!("unknown tool {:?}", call.name));
        }
        let arguments = match normalize_arguments(&call.arguments) {
            Ok(arguments) => arguments,
            Err(message) => return invalid_result(call, message),
        };
        if ctx.cancel.is_cancelled() {
            return cancelled_result(call, CANCELLED);
        }

        let (reply, mut rx) = oneshot::channel::<Outcome>();
        let request = {
            let mut state = self.lock();
            if state.closed {
                return cancelled_result(call, DISCONNECTED);
            }
            let request = self.next.fetch_add(1, Ordering::Relaxed);
            state.requests.insert(request, reply);
            request
        };
        // Cleanup runs on every exit, including when this future is dropped.
        let _guard = Guard(self, request);
        let wire = ToolCall::new(call.id.as_str(), call.name.as_str(), arguments);
        let deadline = Instant::now() + self.timeout;
        let event = Event::ToolCall {
            request,
            call: wire,
        };
        let send = self.events.send(event);
        tokio::pin!(send);
        let mut sent = false;
        loop {
            tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => return cancelled_result(call, CANCELLED),
                result = &mut rx => return complete(call, result),
                _ = sleep_until(deadline) => return timed_out_result(call, self.timeout),
                result = &mut send, if !sent => {
                    sent = true;
                    if result.is_err() {
                        return cancelled_result(call, DISCONNECTED);
                    }
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl ToolExecutor for Remote {
    fn specs(&self) -> Vec<ToolSpec> {
        self.specs.clone()
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolResult {
        self.run(call, ctx).await
    }
}

struct Guard<'a>(&'a Remote, u64);

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        self.0.abandon(self.1);
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn validate_spec(spec: &ToolSpec) -> io::Result<()> {
    let name = &spec.name;
    let ok = !name.is_empty()
        && name.len() <= MAX_NAME
        && !name.chars().any(char::is_whitespace)
        && spec.schema.is_object()
        && !matches!(spec.schema.get("type"), Some(k) if k.as_str() != Some("object"))
        && serde_json::to_vec(&spec.schema)
            .map_err(io::Error::other)?
            .len()
            <= MAX_SCHEMA;
    if ok {
        Ok(())
    } else {
        Err(invalid(format!("invalid client tool definition {name:?}")))
    }
}

fn normalize_arguments(arguments: &Value) -> Result<Value, String> {
    let value = match arguments {
        Value::Null => Value::Object(Default::default()),
        Value::String(text) if text.len() <= MAX_ARGUMENTS => {
            serde_json::from_str(text).map_err(|_| "arguments are not valid JSON".to_owned())?
        }
        Value::Object(_) => arguments.clone(),
        _ => return Err("arguments must be a bounded JSON object".into()),
    };
    let size = serde_json::to_vec(&value).map_err(|e| e.to_string())?.len();
    if !value.is_object() || size > MAX_ARGUMENTS {
        return Err("arguments must be a bounded JSON object".into());
    }
    Ok(value)
}

fn invalid_result(call: &ToolCall, message: String) -> ToolResult {
    ToolResult::new(&call.id, &call.name, Err(ToolError::invalid(message)))
}

fn stopped_result(call: &ToolCall, status: ToolStatus, text: String) -> ToolResult {
    let mut result = ToolResult::new(&call.id, &call.name, Err(text));
    result.status = status;
    result.failure = None;
    result
}

fn cancelled_result(call: &ToolCall, message: &str) -> ToolResult {
    stopped_result(call, ToolStatus::Cancelled, message.into())
}

fn timed_out_result(call: &ToolCall, timeout: Duration) -> ToolResult {
    stopped_result(
        call,
        ToolStatus::TimedOut,
        format!(
            "client tool timed out after {timeout:?}; it may still be running and was not retried"
        ),
    )
}

fn complete(call: &ToolCall, result: Result<Outcome, oneshot::error::RecvError>) -> ToolResult {
    match result {
        Ok(Ok(Ok(text))) => ToolResult::ok(&call.id, &call.name, ToolOutput::text(text)),
        Ok(Ok(Err(message))) => ToolResult::new(&call.id, &call.name, Err(message)),
        Ok(Err(Abort::Cancelled)) => cancelled_result(call, CANCELLED),
        Ok(Err(Abort::Disconnected)) | Err(_) => cancelled_result(call, DISCONNECTED),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use celeste_core::CancelToken;
    use serde_json::json;
    use std::sync::Arc;

    fn spec(name: &str) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: "A client tool".into(),
            schema: json!({"type": "object", "properties": {"value": {"type": "string"}}}),
        }
    }

    fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
            echo: Some(json!({"thought_signature": "private"})),
        }
    }

    async fn next_event(rx: &mut mpsc::Receiver<Event>) -> Event {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap()
    }

    fn tool_call(event: Event) -> (u64, ToolCall) {
        match event {
            Event::ToolCall { request, call } => (request, call),
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    fn tool_cancel(event: Event) -> u64 {
        match event {
            Event::ToolCancel { request } => request,
            other => panic!("expected ToolCancel, got {other:?}"),
        }
    }

    fn spawn(remote: &Arc<Remote>, call: ToolCall) -> tokio::task::JoinHandle<ToolResult> {
        spawn_ctx(remote, call, ToolContext::default())
    }

    fn spawn_ctx(
        remote: &Arc<Remote>,
        call: ToolCall,
        ctx: ToolContext,
    ) -> tokio::task::JoinHandle<ToolResult> {
        let remote = remote.clone();
        tokio::spawn(async move { remote.execute(&call, &ctx).await })
    }

    fn remote(specs: Vec<ToolSpec>, capacity: usize) -> (Arc<Remote>, mpsc::Receiver<Event>) {
        let (tx, rx) = mpsc::channel(capacity);
        (Arc::new(Remote::new(specs, tx).unwrap()), rx)
    }

    fn timed(
        specs: Vec<ToolSpec>,
        capacity: usize,
        ms: u64,
    ) -> (Arc<Remote>, mpsc::Receiver<Event>) {
        let (tx, rx) = mpsc::channel(capacity);
        let remote = Remote::with_timeout(specs, tx, Duration::from_millis(ms)).unwrap();
        (Arc::new(remote), rx)
    }

    async fn finish(task: tokio::task::JoinHandle<ToolResult>) -> ToolResult {
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("executor stalled")
            .unwrap()
    }

    #[test]
    fn validates_unique_names_and_schema_objects() {
        let (tx, _rx) = mpsc::channel(4);
        let specs = vec![spec("lookup"), spec("editor.read")];
        let remote = Remote::new(specs.clone(), tx.clone()).unwrap();
        assert_eq!(ToolExecutor::specs(&remote), specs);

        let mut array = spec("array");
        array.schema = json!([]);
        let many: Vec<_> = (0..=MAX_TOOLS)
            .map(|i| spec(&format!("tool_{i}")))
            .collect();
        for specs in [vec![spec("same"), spec("same")], vec![array], many] {
            let error = Remote::new(specs, tx.clone()).err().unwrap();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[tokio::test]
    async fn resolves_pending_calls_and_rejects_duplicate_unknown_and_late() {
        let (remote, mut rx) = remote(vec![spec("echo")], 8);
        let task = spawn(&remote, call("call-1", "echo", json!({"value": "hi"})));
        let (request, sent) = tool_call(next_event(&mut rx).await);
        assert_eq!(request, 1);
        assert_eq!(sent.arguments, json!({"value": "hi"}));
        assert!(sent.echo.is_none(), "private provider echo leaked");
        assert!(remote.pending(request));
        assert!(remote.resolve(request, Ok("done".into())));
        assert!(!remote.pending(request));
        let result = task.await.unwrap();
        assert_eq!((result.status, result.text()), (ToolStatus::Ok, "done"));
        assert!(!remote.resolve(request, Ok("duplicate".into())));
        assert!(!remote.resolve(999, Ok("unknown".into())));

        let task = spawn(&remote, call("call-2", "echo", Value::Null));
        let (request, sent) = tool_call(next_event(&mut rx).await);
        assert_eq!((request, sent.arguments), (2, json!({})));
        assert!(remote.resolve(request, Err("user denied".into())));
        assert_eq!(task.await.unwrap().status, ToolStatus::Failed);
        assert!(!remote.resolve(request, Ok("late".into())));
        assert!(rx.try_recv().is_err(), "unexpected event");
    }

    #[tokio::test]
    async fn cancel_pending_cancels_current_calls_but_keeps_remote_open() {
        let (remote, mut rx) = remote(vec![spec("echo")], 8);
        let task = spawn(&remote, call("c1", "echo", json!({})));
        let (request, _) = tool_call(next_event(&mut rx).await);
        remote.cancel_pending();
        assert!(!remote.pending(request));
        assert_eq!(tool_cancel(next_event(&mut rx).await), request);
        assert_eq!(task.await.unwrap().status, ToolStatus::Cancelled);
        assert!(!remote.resolve(request, Ok("late".into())));
        assert!(rx.try_recv().is_err(), "unexpected event");

        let task = spawn(&remote, call("c2", "echo", json!({})));
        let (next, _) = tool_call(next_event(&mut rx).await);
        assert_eq!(next, 2);
        assert!(remote.resolve(next, Ok("still open".into())));
        assert_eq!(task.await.unwrap().status, ToolStatus::Ok);
    }

    #[tokio::test]
    async fn timeout_cancels_and_rejects_late_result() {
        let (remote, mut rx) = timed(vec![spec("slow")], 8, 40);
        let task = spawn(&remote, call("c1", "slow", json!({})));
        let (request, _) = tool_call(next_event(&mut rx).await);
        assert_eq!(finish(task).await.status, ToolStatus::TimedOut);
        assert_eq!(tool_cancel(next_event(&mut rx).await), request);
        assert!(!remote.resolve(request, Ok("late".into())));
    }

    #[tokio::test]
    async fn context_cancel_close_and_drop_guard_stop_execution() {
        let (remote, mut rx) = remote(vec![spec("wait")], 8);
        let cancel = CancelToken::new();
        let task = spawn_ctx(
            &remote,
            call("c1", "wait", json!({})),
            ToolContext::new(cancel.clone()),
        );
        let (request, _) = tool_call(next_event(&mut rx).await);
        cancel.cancel();
        assert_eq!(finish(task).await.status, ToolStatus::Cancelled);
        assert_eq!(tool_cancel(next_event(&mut rx).await), request);

        let task = spawn(&remote, call("c2", "wait", json!({})));
        let (request, _) = tool_call(next_event(&mut rx).await);
        remote.close();
        let result = task.await.unwrap();
        assert!(result.is_cancelled());
        assert_eq!(tool_cancel(next_event(&mut rx).await), request);
        assert!(!remote.resolve(request, Ok("late".into())));
        let closed = remote
            .execute(&call("c3", "wait", json!({})), &ToolContext::default())
            .await;
        assert!(closed.is_cancelled());
        assert!(rx.try_recv().is_err(), "unexpected event");

        let (remote, mut rx) = self::remote(vec![spec("wait")], 8);
        let task = spawn(&remote, call("c4", "wait", json!({})));
        let (request, _) = tool_call(next_event(&mut rx).await);
        task.abort();
        let _ = task.await;
        assert_eq!(tool_cancel(next_event(&mut rx).await), request);
        assert!(!remote.pending(request));
    }

    #[tokio::test]
    async fn invalid_calls_emit_no_events_and_do_not_consume_requests() {
        let (remote, mut rx) = remote(vec![spec("echo")], 8);
        for invalid in [
            call("c1", "missing", json!({})),
            call("c2", "echo", json!("not json")),
        ] {
            let result = remote.execute(&invalid, &ToolContext::default()).await;
            assert_eq!(result.status, ToolStatus::InvalidArguments);
            assert!(rx.try_recv().is_err(), "unexpected event");
        }
        let task = spawn(&remote, call("c5", "echo", json!("{\"value\":\"ok\"}")));
        let (request, sent) = tool_call(next_event(&mut rx).await);
        assert_eq!((request, sent.arguments), (1, json!({"value": "ok"})));
        assert!(remote.resolve(request, Ok("done".into())));
        assert_eq!(task.await.unwrap().status, ToolStatus::Ok);
    }

    #[tokio::test]
    async fn saturated_channel_and_slow_consumer_do_not_block() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(Event::SpeechStarted).await.unwrap();
        let remote = Arc::new(
            Remote::with_timeout(vec![spec("echo")], tx, Duration::from_millis(40)).unwrap(),
        );
        let task = spawn(&remote, call("c1", "echo", json!({})));
        assert_eq!(finish(task).await.status, ToolStatus::TimedOut);
        assert_eq!(next_event(&mut rx).await, Event::SpeechStarted);
        assert!(rx.try_recv().is_err(), "unexpected event");

        let (remote, mut rx) = timed(vec![spec("slow")], 2, 40);
        let task = spawn(&remote, call("c2", "slow", json!({})));
        assert_eq!(finish(task).await.status, ToolStatus::TimedOut);
        let (request, _) = tool_call(next_event(&mut rx).await);
        assert_eq!(tool_cancel(next_event(&mut rx).await), request);
        assert!(!remote.resolve(request, Ok("late".into())));
        assert!(rx.try_recv().is_err(), "unexpected event");
    }
}
