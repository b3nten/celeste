//! Routes tool calls to executors and gates calls that require approval.

use crate::{
    review::{ReviewError, ReviewRequest, ReviewSetup, Verdict},
    workspace::ExternalFiles,
};
use celeste_core::{DeniedBy, ToolCall, ToolContext, ToolError, ToolExecutor, ToolResult, ToolSpec};
use celeste_protocol::{Approval, ReviewDecision, ReviewEvent as ProtocolReviewEvent, ServerEvent};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{broadcast, mpsc, oneshot},
    time::timeout,
};

pub(crate) const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);

/// A pending human decision sent from a blocked tool call to the thread pump.
pub(crate) struct ApprovalRequest {
    pub approval: Approval,
    pub cancel: celeste_core::CancelToken,
    pub reply: oneshot::Sender<bool>,
}

/// What a routed call needs before it may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// Confined within the workspace policy; run without prompting.
    Open,
    /// Always ask a person, even when auto-approval is enabled.
    Human,
    /// Ask a person unless auto-approval is enabled; when it is, review first.
    AutoOrHuman,
}

struct Route<'a> {
    executor: &'a dyn ToolExecutor,
    gate: Gate,
    reason: &'static str,
}

/// The policy wrapper around a thread's tool executor.
pub(crate) struct Reviewed {
    web: Option<celeste_core::Toolbox>,
    inner: Arc<dyn ToolExecutor>,
    managed: bool,
    turn: Option<celeste_protocol::SandboxMode>,
    external: Option<Arc<ExternalFiles>>,
    auto_approve: Arc<AtomicBool>,
    messages: mpsc::UnboundedSender<ApprovalRequest>,
    review: Option<ReviewSetup>,
    events: broadcast::Sender<Arc<ServerEvent>>,
}

impl Reviewed {
    pub(crate) fn new(
        inner: Arc<dyn ToolExecutor>,
        managed: bool,
        external: Option<Arc<ExternalFiles>>,
        auto_approve: Arc<AtomicBool>,
        messages: mpsc::UnboundedSender<ApprovalRequest>,
        review: Option<ReviewSetup>,
        events: broadcast::Sender<Arc<ServerEvent>>,
    ) -> Self {
        Self {
            web: None,
            turn: None,
            inner,
            managed,
            external,
            auto_approve,
            messages,
            review,
            events,
        }
    }

    /// Stateless callers have no interactive approval channel. Automatic
    /// review still runs; a fallback to human approval must fail closed.
    pub(crate) fn for_turn(
        tools: celeste_core::Toolbox,
        sandbox: celeste_protocol::SandboxMode,
        review: ReviewSetup,
    ) -> Self {
        let mut gate = Self::new(
            Arc::new(tools),
            true,
            None,
            Arc::new(AtomicBool::new(true)),
            mpsc::unbounded_channel().0,
            Some(review),
            broadcast::channel(1).0,
        );
        gate.turn = Some(sandbox);
        gate
    }

    pub(crate) fn with_web(mut self, web: Option<celeste_core::Toolbox>) -> Self {
        self.web = web;
        self
    }

    fn reviewed(name: &str) -> bool {
        matches!(
            name,
            "read"
                | "write"
                | "edit"
                | "view_image"
                | "bash"
                | "host_info"
                | "skill"
                | "web_fetch"
                | "web_search"
        )
    }

    fn route(&self, call: &mut ToolCall) -> Result<Route<'_>, ToolError> {
        if let Some(web) = &self.web
            && web.get(&call.name).is_some()
        {
            celeste_tools::web::validate(&call.name, &call.arguments)?;
            return Ok(Route {
                executor: web,
                gate: Gate::AutoOrHuman,
                reason: if web.get("web_search").is_some() {
                    "Web request via DeepSeek"
                } else {
                    "Direct HTTP request"
                },
            });
        }
        if let Some(mode) = self.turn {
            let reason = match call.name.as_str() {
                "web_fetch" | "web_search" => {
                    celeste_tools::web::validate(&call.name, &call.arguments)?;
                    Some("Web request from a stateless turn")
                }
                "bash" if mode == celeste_protocol::SandboxMode::Unsandboxed => {
                    Some("Unsandboxed host command from a stateless turn")
                }
                _ => None,
            };
            if let Some(reason) = reason {
                return Ok(Route {
                    executor: self.inner.as_ref(),
                    gate: Gate::AutoOrHuman,
                    reason,
                });
            }
        }
        if !self.managed {
            return Ok(Route {
                executor: self.inner.as_ref(),
                gate: Gate::Human,
                reason: "tools from a custom executor always require approval",
            });
        }
        match call.name.as_str() {
            "read" | "write" | "edit" | "view_image" => {
                if let Some(external) = &self.external
                    && external.prepare(call)?
                {
                    return Ok(Route {
                        executor: &external.tools,
                        gate: Gate::AutoOrHuman,
                        reason: "path outside the workspace",
                    });
                }
                Ok(Route {
                    executor: self.inner.as_ref(),
                    gate: Gate::Open,
                    reason: "path inside the workspace",
                })
            }
            "bash" => {
                let unsandboxed = call
                    .arguments
                    .get("unsandboxed")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false);
                if unsandboxed {
                    if self.external.is_none() {
                        return Err(ToolError::Denied(
                            "unsandboxed execution is not available in this workspace".into(),
                        ));
                    }
                    Ok(Route {
                        executor: self.inner.as_ref(),
                        gate: Gate::AutoOrHuman,
                        reason: "unsandboxed command requested",
                    })
                } else {
                    Ok(Route {
                        executor: self.inner.as_ref(),
                        gate: Gate::Open,
                        reason: "sandboxed workspace command",
                    })
                }
            }
            "host_info" => Ok(Route {
                executor: self.inner.as_ref(),
                gate: Gate::AutoOrHuman,
                reason: "host probe outside the sandbox",
            }),
            "skill" => Ok(Route {
                executor: self.inner.as_ref(),
                gate: Gate::Open,
                reason: "skill content from the thread's indexed skills",
            }),
            _ => Ok(Route {
                executor: self.inner.as_ref(),
                gate: Gate::Human,
                reason: "tool has no automatic approval policy",
            }),
        }
    }

    async fn approve(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        limit: Duration,
        reason: Option<String>,
    ) -> Result<bool, ToolError> {
        let deny = |text: &str| ToolError::Denied(text.into());
        let id = getrandom::u64().map_err(|_| deny("approval ID unavailable"))?;
        let (reply, decision) = oneshot::channel();
        self.messages
            .send(ApprovalRequest {
                cancel: ctx.cancel.clone(),
                approval: Approval {
                    id,
                    subagent: ctx.subagent.clone(),
                    call: call.clone(),
                    reason,
                },
                reply,
            })
            .map_err(|_| deny("approval unavailable"))?;
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(ToolError::Cancelled),
            result = timeout(limit, decision) => match result {
                Ok(Ok(allow)) => Ok(allow),
                Ok(Err(_)) => Err(deny("approval unavailable")),
                Err(_) => Err(deny("approval timed out")),
            }
        }
    }

    fn notify_review(&self, event: ProtocolReviewEvent) {
        let _ = self.events.send(Arc::new(ServerEvent::Review(event)));
    }

    async fn reviewed_call(
        &self,
        call: &ToolCall,
        spec: &ToolSpec,
        ctx: &ToolContext,
        route: &Route<'_>,
    ) -> Option<ToolResult> {
        let mut human = match route.gate {
            Gate::Open => false,
            Gate::Human => true,
            Gate::AutoOrHuman => !self.auto_approve.load(Ordering::SeqCst),
        };
        let mut reason = None;
        if route.gate == Gate::AutoOrHuman && !human {
            match &self.review {
                None => human = true,
                Some(review) => {
                    self.notify_review(ProtocolReviewEvent::Started {
                        call_id: call.id.clone(),
                        tool: call.name.clone(),
                        gate_reason: route.reason.to_owned(),
                    });
                    let thread = (review.thread)();
                    let request = ReviewRequest {
                        snapshot: crate::review::ReviewSnapshot {
                            provider: thread.provider,
                            model: thread.model,
                            workspace: thread.workspace,
                            conversation: crate::review::excerpt(ctx.history.as_slice()),
                        },
                        spec: spec.clone(),
                        call: call.clone(),
                        gate_reason: route.reason,
                    };
                    match review.reviewer.review(request, ctx).await {
                        Ok(Verdict::Allow { reason: detail }) => {
                            self.notify_review(ProtocolReviewEvent::Finished {
                                call_id: call.id.clone(),
                                tool: call.name.clone(),
                                decision: ReviewDecision::Allow,
                                reason: detail,
                            });
                            if !self.auto_approve.load(Ordering::SeqCst) {
                                human = true;
                                reason = Some(
                                    "Auto-approval was turned off while the reviewer was running"
                                        .into(),
                                );
                            }
                        }
                        Ok(Verdict::Ask { reason: detail }) => {
                            self.notify_review(ProtocolReviewEvent::Finished {
                                call_id: call.id.clone(),
                                tool: call.name.clone(),
                                decision: ReviewDecision::Ask,
                                reason: detail.clone(),
                            });
                            human = true;
                            reason = Some(detail);
                        }
                        Ok(Verdict::Deny { reason: detail }) => {
                            self.notify_review(ProtocolReviewEvent::Finished {
                                call_id: call.id.clone(),
                                tool: call.name.clone(),
                                decision: ReviewDecision::Deny,
                                reason: detail.clone(),
                            });
                            return Some(ToolResult::denied(
                                &call.id,
                                &call.name,
                                DeniedBy::Policy,
                                format!("The reviewer denied this call: {detail}"),
                            ));
                        }
                        Err(ReviewError::Cancelled) => {
                            self.notify_review(ProtocolReviewEvent::Failed {
                                call_id: call.id.clone(),
                                tool: call.name.clone(),
                                error: "review cancelled".into(),
                            });
                            return Some(ToolResult::new(
                                &call.id,
                                &call.name,
                                Err(ToolError::Cancelled),
                            ));
                        }
                        Err(ReviewError::Unavailable(error)) => {
                            self.notify_review(ProtocolReviewEvent::Failed {
                                call_id: call.id.clone(),
                                tool: call.name.clone(),
                                error: error.clone(),
                            });
                            human = true;
                            reason = Some(format!("Automatic review unavailable: {error}"));
                        }
                    }
                }
            }
        }
        if human && self.turn.is_some() {
            return Some(ToolResult::denied(
                &call.id,
                &call.name,
                DeniedBy::Policy,
                "interactive approval unavailable for stateless turns",
            ));
        }
        if human {
            if self
                .web
                .as_ref()
                .is_some_and(|web| web.get(&call.name).is_some())
            {
                reason = Some(match reason {
                    Some(detail) => format!("{}. Reviewer: {detail}", route.reason),
                    None => route.reason.to_owned(),
                });
            }
            match self.approve(call, ctx, APPROVAL_TIMEOUT, reason).await {
                Ok(true) => {}
                Ok(false) => {
                    return Some(ToolResult::denied(
                        &call.id,
                        &call.name,
                        DeniedBy::User,
                        "user denied this call",
                    ));
                }
                Err(error) => return Some(ToolResult::new(&call.id, &call.name, Err(error))),
            }
        }
        None
    }
}

#[async_trait::async_trait]
impl ToolExecutor for Reviewed {
    fn specs(&self) -> Vec<ToolSpec> {
        let mut specs = self.inner.specs();
        if let Some(web) = &self.web {
            specs.retain(|s| web.get(&s.name).is_none());
            specs.extend(web.specs());
        }
        specs
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolResult {
        if !Self::reviewed(&call.name) {
            return self.inner.execute(call, ctx).await;
        }
        let deny = |text| ToolResult::denied(&call.id, &call.name, DeniedBy::Policy, text);
        let Some(spec) = self.specs().into_iter().find(|spec| spec.name == call.name) else {
            return deny("tool unavailable in this workspace");
        };
        let mut call = call.clone();
        if let Some(text) = call.arguments.as_str() {
            let Ok(arguments) = serde_json::from_str(text) else {
                return deny("invalid tool arguments");
            };
            call.arguments = arguments;
        }
        if !call.arguments.is_object() || call.arguments.get("sandbox").is_some() {
            return deny("expected an argument object without sandbox overrides");
        }
        let route = match self.route(&mut call) {
            Ok(route) => route,
            Err(error) => return ToolResult::new(&call.id, &call.name, Err(error)),
        };
        if let Some(result) = self.reviewed_call(&call, &spec, ctx, &route).await {
            return result;
        }
        if ctx.cancel.is_cancelled() {
            return ToolResult::new(&call.id, &call.name, Err(ToolError::Cancelled));
        }
        route.executor.execute(&call, ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::ReviewThread;
    use celeste_core::{Tool, ToolOutput, ToolStatus, Toolbox};
    use serde_json::{Value, json};

    struct FakeHost;

    #[async_trait::async_trait]
    impl Tool for FakeHost {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "host_info".into(),
                description: "test host probe".into(),
                schema: json!({"type": "object"}),
            }
        }

        async fn execute(&self, _: &Value, _: &ToolContext) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text("ran"))
        }
    }

    struct FixedReviewer {
        verdict: Result<Verdict, ReviewError>,
    }

    #[async_trait::async_trait]
    impl crate::review::Reviewer for FixedReviewer {
        async fn review(&self, _: ReviewRequest, _: &ToolContext) -> Result<Verdict, ReviewError> {
            self.verdict.clone()
        }
    }

    fn reviewed(
        auto_approve: bool,
        verdict: Option<Result<Verdict, ReviewError>>,
    ) -> (
        Reviewed,
        mpsc::UnboundedReceiver<ApprovalRequest>,
        broadcast::Receiver<Arc<ServerEvent>>,
    ) {
        let inner = Arc::new(Toolbox::new().with(FakeHost).unwrap());
        let (messages, pending) = mpsc::unbounded_channel();
        let (events, seen) = broadcast::channel(16);
        let review = verdict.map(|verdict| ReviewSetup {
            reviewer: Arc::new(FixedReviewer { verdict }),
            thread: Arc::new(|| ReviewThread {
                provider: "test".into(),
                model: "main".into(),
                workspace: Some("/work".into()),
            }),
        });
        let tools = Reviewed::new(
            inner,
            true,
            None,
            Arc::new(AtomicBool::new(auto_approve)),
            messages,
            review,
            events,
        );
        (tools, pending, seen)
    }

    fn allow() -> Result<Verdict, ReviewError> {
        Ok(Verdict::Allow {
            reason: "read-only listing".into(),
        })
    }

    fn ask() -> Result<Verdict, ReviewError> {
        Ok(Verdict::Ask {
            reason: "needs explicit consent".into(),
        })
    }

    fn deny() -> Result<Verdict, ReviewError> {
        Ok(Verdict::Deny {
            reason: "bypasses policy".into(),
        })
    }

    fn host_call() -> ToolCall {
        ToolCall::new("c1", "host_info", json!({"command": "platform"}))
    }

    async fn expect_approval(
        pending: &mut mpsc::UnboundedReceiver<ApprovalRequest>,
        allow: bool,
    ) -> Approval {
        let request = timeout(Duration::from_secs(2), pending.recv())
            .await
            .unwrap()
            .unwrap();
        let approval = request.approval.clone();
        request.reply.send(allow).unwrap();
        approval
    }

    fn review_events(
        events: &mut broadcast::Receiver<Arc<ServerEvent>>,
    ) -> Vec<ProtocolReviewEvent> {
        let mut found = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let ServerEvent::Review(event) = event.as_ref() {
                found.push(event.clone());
            }
        }
        found
    }

    struct NoKey;

    #[async_trait::async_trait]
    impl celeste_tools::web::DeepSeekKey for NoKey {
        async fn key(&self) -> Result<String, ToolError> {
            Err(ToolError::failed("key requested after approval"))
        }
    }

    #[tokio::test]
    async fn stateless_web_calls_fail_closed_without_a_human() {
        let call = ToolCall::new("s", "web_search", json!({"query":"docs"}));
        for verdict in [deny(), ask(), allow()] {
            let allowed = matches!(verdict, Ok(Verdict::Allow { .. }));
            let (policy, _, _) = reviewed(true, Some(verdict));
            let tools = Reviewed::for_turn(
                celeste_tools::web::tools(Some(Arc::new(NoKey))).unwrap(),
                celeste_protocol::SandboxMode::ReadOnly,
                policy.review.unwrap(),
            );
            let result = tools.execute(&call, &ToolContext::default()).await;
            assert_eq!(result.is_denied(), !allowed);
            assert_eq!(
                result.text().contains("key requested after approval"),
                allowed
            );
        }
    }

    #[tokio::test]
    async fn web_approval_precedes_credentials_and_network() {
        let ctx = ToolContext::default();
        let fetch = ToolCall::new("f", "web_fetch", json!({"url":"https://docs.rs/"}));
        let search = ToolCall::new("s", "web_search", json!({"query":"docs"}));
        let (tools, mut pending, _) = reviewed(false, None);
        let tools = tools.with_web(Some(celeste_tools::web::tools(None).unwrap()));
        assert!(tools.execute(&search, &ctx).await.is_denied());
        let (result, approval) = tokio::join!(
            tools.execute(&fetch, &ctx),
            expect_approval(&mut pending, false)
        );
        assert!(result.is_denied());
        assert_eq!(approval.reason.as_deref(), Some("Direct HTTP request"));

        for call in [&fetch, &search] {
            for permitted in [false, true] {
                let (tools, mut pending, _) =
                    reviewed(true, Some(if permitted { allow() } else { deny() }));
                let tools =
                    tools.with_web(Some(celeste_tools::web::tools(Some(Arc::new(NoKey))).unwrap()));
                let result = tools.execute(call, &ctx).await;
                assert_eq!(result.is_denied(), !permitted);
                assert_eq!(
                    result.text().contains("key requested after approval"),
                    permitted
                );
                assert!(pending.try_recv().is_err());
            }
        }
    }

    #[tokio::test]
    async fn reviewer_allow_executes_without_human_approval() {
        let (tools, mut pending, mut events) = reviewed(true, Some(allow()));
        let outcome = tools.execute(&host_call(), &ToolContext::default()).await;
        assert_eq!(outcome.status, ToolStatus::Ok);
        assert_eq!(outcome.text(), "ran");
        assert!(pending.try_recv().is_err());
        let events = review_events(&mut events);
        assert!(matches!(
            events.as_slice(),
            [
                ProtocolReviewEvent::Started { .. },
                ProtocolReviewEvent::Finished {
                    decision: ReviewDecision::Allow,
                    reason,
                    ..
                }
            ] if reason == "read-only listing"
        ));
    }

    #[tokio::test]
    async fn reviewer_ask_requests_a_person_with_the_reason() {
        let (tools, mut pending, mut events) = reviewed(true, Some(ask()));
        let call = host_call();
        let ctx = ToolContext {
            subagent: Some("Ada (reviewer)".into()),
            ..Default::default()
        };
        let execution = tools.execute(&call, &ctx);
        let answer = async {
            let request = timeout(Duration::from_secs(2), pending.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(request.approval.subagent.as_deref(), Some("Ada (reviewer)"));
            assert_eq!(
                request.approval.reason.as_deref(),
                Some("needs explicit consent")
            );
            request.reply.send(true).unwrap();
        };
        let (outcome, ()) = tokio::join!(execution, answer);
        assert_eq!(outcome.status, ToolStatus::Ok);
        let events = review_events(&mut events);
        assert!(matches!(
            events.as_slice(),
            [
                ProtocolReviewEvent::Started { .. },
                ProtocolReviewEvent::Finished {
                    decision: ReviewDecision::Ask,
                    reason,
                    ..
                }
            ] if reason == "needs explicit consent"
        ));
    }

    #[tokio::test]
    async fn reviewer_deny_returns_a_policy_denial() {
        let (tools, mut pending, mut events) = reviewed(true, Some(deny()));
        let outcome = tools.execute(&host_call(), &ToolContext::default()).await;
        assert_eq!(outcome.status, ToolStatus::Denied(DeniedBy::Policy));
        assert!(outcome.text().contains("bypasses policy"));
        assert!(pending.try_recv().is_err());
        let events = review_events(&mut events);
        assert!(matches!(
            events.as_slice(),
            [
                ProtocolReviewEvent::Started { .. },
                ProtocolReviewEvent::Finished {
                    decision: ReviewDecision::Deny,
                    ..
                }
            ]
        ));
    }

    #[tokio::test]
    async fn reviewer_failure_falls_back_to_a_person() {
        let (tools, mut pending, mut events) = reviewed(
            true,
            Some(Err(ReviewError::Unavailable("provider offline".into()))),
        );
        let call = host_call();
        let ctx = ToolContext::default();
        let execution = tools.execute(&call, &ctx);
        let answer = async {
            let request = timeout(Duration::from_secs(2), pending.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(
                request
                    .approval
                    .reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains("provider offline"))
            );
            request.reply.send(false).unwrap();
        };
        let (outcome, ()) = tokio::join!(execution, answer);
        assert_eq!(outcome.status, ToolStatus::Denied(DeniedBy::User));
        let events = review_events(&mut events);
        assert!(matches!(
            events.as_slice(),
            [
                ProtocolReviewEvent::Started { .. },
                ProtocolReviewEvent::Failed { error, .. }
            ] if error.contains("provider offline")
        ));
    }

    #[tokio::test]
    async fn cancelled_review_cancels_the_call() {
        let (tools, mut pending, _events) = reviewed(true, Some(Err(ReviewError::Cancelled)));
        let outcome = tools.execute(&host_call(), &ToolContext::default()).await;
        assert_eq!(outcome.status, ToolStatus::Cancelled);
        assert!(pending.try_recv().is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn auto_approval_does_not_trust_a_custom_executor_by_name() {
        let project = tempfile::tempdir().unwrap();
        let workspace = celeste_tools::Workspace::new(project.path()).unwrap();
        let (messages, mut pending) = mpsc::unbounded_channel();
        let (events, _seen) = broadcast::channel(16);
        let tools = Reviewed::new(
            Arc::new(celeste_tools::files(workspace).unwrap()),
            false,
            None,
            Arc::new(AtomicBool::new(true)),
            messages,
            None,
            events,
        );
        let call = ToolCall::new("test", "write", json!({"path":"data", "content":"blocked"}));
        let ctx = ToolContext::default();
        let review = async {
            let approval = expect_approval(&mut pending, false).await;
            assert_eq!(approval.call, call);
        };
        let (outcome, ()) = tokio::join!(tools.execute(&call, &ctx), review);
        assert!(outcome.is_denied());
        assert!(!project.path().join("data").exists());
    }

    #[tokio::test]
    async fn elapsed_and_cancelled_approvals_reject_late_decisions() {
        let (messages, mut pending) = mpsc::unbounded_channel();
        let (events, _seen) = broadcast::channel(16);
        let tools = Reviewed::new(
            Arc::new(Toolbox::new()),
            false,
            None,
            Arc::default(),
            messages,
            None,
            events,
        );
        let call = ToolCall::new("test", "write", json!({}));
        let ctx = ToolContext::default();
        let expired = tools.approve(&call, &ctx, Duration::ZERO, None).await;
        assert!(matches!(expired, Err(ToolError::Denied(_))));
        let request = pending.try_recv().unwrap();
        assert!(request.reply.send(true).is_err());
        ctx.cancel.cancel();
        assert_eq!(
            tools.approve(&call, &ctx, APPROVAL_TIMEOUT, None).await,
            Err(ToolError::Cancelled)
        );
        let request = pending.try_recv().unwrap();
        assert!(request.reply.send(true).is_err());
    }
}
