//! Ephemeral turns share the agent driver, not the session store or supervisor.
use crate::{
    Server,
    approval::Reviewed,
    review::{ModelReviewer, REVIEW_TIMEOUT, ReviewSetup, ReviewThread},
};
use celeste_agent::{Agent, TurnLimits};
use celeste_core::{Message, Role, Usage};
use celeste_protocol::{TurnEvent, TurnRequest};
use futures_util::Stream;
use std::{io, sync::Arc, time::Duration};

impl Server {
    pub(crate) fn prepare_turn(
        &self,
        req: TurnRequest,
    ) -> io::Result<impl Stream<Item = TurnEvent> + use<>> {
        celeste_protocol::validate_input(&req.input)
            .map_err(|why| io::Error::new(io::ErrorKind::InvalidInput, why))?;
        let invalid = |why: &str| io::Error::new(io::ErrorKind::InvalidInput, why);
        let rounds = req.limits.max_rounds.unwrap_or(32);
        let seconds = req.limits.timeout_seconds.unwrap_or(600);
        if !(1..=1024).contains(&rounds) || !(1..=600).contains(&seconds) {
            return Err(invalid("expected 1..=1024 rounds and 1..=600 seconds"));
        }
        let tools = self.turn_tools(&req)?;
        let config = req.model;
        let review_config = config.clone();
        let sandbox = req
            .workspace
            .as_ref()
            .map(|w| w.sandbox)
            .unwrap_or_default();
        let workspace = req.workspace.map(|w| w.directory);
        let review = ReviewSetup {
            reviewer: Arc::new(ModelReviewer::new(
                self.resolve.clone(),
                self.config().review_model.clone(),
                REVIEW_TIMEOUT,
            )),
            thread: Arc::new(move || ReviewThread {
                provider: review_config.provider.clone(),
                model: review_config.model.clone(),
                workspace: workspace.clone(),
            }),
        };
        let tools = Reviewed::for_turn(tools, sandbox, review);
        let model = if req.tools.is_empty() {
            self.resolve_model(&config.provider, &config.model)
        } else {
            self.resolve_agent(&config.provider, &config.model)
        }
        .map_err(io::Error::other)?;
        let policy = self.config();
        let mut builder = Agent::builder(model)
            .compaction(policy.compaction.clone())
            .tools(Arc::new(tools))
            .limits(TurnLimits {
                max_rounds: Some(rounds.min(policy.max_turns.unwrap_or(u32::MAX))),
                max_duration: Some(Duration::from_secs(
                    u64::from(seconds).min(policy.max_duration.unwrap_or(u64::MAX)),
                )),
            });
        if let Some(system) = req.system {
            builder = builder.system(system);
        }
        if let Some(reasoning) = config.reasoning {
            builder = builder.reasoning(reasoning);
        }
        let start = req.history.len();
        let agent = builder.build().with_history(req.history);
        Ok(events(agent, req.input, start))
    }
}

fn events(agent: Agent, input: Message, start: usize) -> impl Stream<Item = TurnEvent> {
    async_stream::stream! {
        // The response owns the future: disconnects drop the driver, even when
        // the provider hasn't produced its first token. Never detach a task.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let run = agent.run_observed(input, tx);
        tokio::pin!(run);
        let outcome = loop {
            tokio::select! {
                biased;
                Some(event) = rx.recv() => yield TurnEvent::Event(event),
                result = &mut run => break result,
            }
        };
        // A single poll may have committed the final message and finished.
        while let Ok(event) = rx.try_recv() {
            yield TurnEvent::Event(event);
        }
        yield match outcome {
            Err(error) => TurnEvent::Error(error.to_string()),
            Ok(run) => {
                let mut usage = Usage::default();
                for item in run.messages[start..].iter().filter(|m| m.role == Role::Assistant).filter_map(|m| m.usage) {
                    usage.input_tokens = usage.input_tokens.saturating_add(item.input_tokens);
                    usage.output_tokens = usage.output_tokens.saturating_add(item.output_tokens);
                    add(&mut usage.cached_input_tokens, item.cached_input_tokens);
                    add(&mut usage.reasoning_tokens, item.reasoning_tokens);
                }
                TurnEvent::Completed(usage)
            }
        };
    }
}

fn add(total: &mut Option<u32>, count: Option<u32>) {
    if let Some(n) = count {
        *total = Some(total.unwrap_or_default().saturating_add(n));
    }
}
