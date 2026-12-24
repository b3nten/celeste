//! The application exposes one worker configuration, not a role catalog.
use crate::{Server, context::Context};
use celeste_agent::{ContextSource, Subagent, SubagentContext};
use celeste_core::ModelSpec;
use celeste_protocol::ModelConfig;
use std::{io, sync::Arc};

const PROMPT: &str = "You are a worker. Complete the assigned task within its scope. You share the parent's workspace and AGENTS.md instructions, but you cannot see its conversation, the original user request, plans, or prior tool results. Investigate independently first. If missing context or an unresolved decision blocks the task, use ask_parent for clarification rather than guessing. Respect concurrent work, verify changes where appropriate, and report findings, changes, checks and blockers concisely. Do not assume permission for unrelated changes.";

pub(crate) fn resolve(server: &Server, config: &ModelConfig) -> io::Result<Subagent> {
    let model = server
        .resolve_agent(&config.provider, &config.model)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let mut role = Subagent::new("worker")
        .description("Complete a delegated task")
        .prompt(PROMPT)
        .model(model);
    role.reasoning = config.reasoning;
    role.validate(&[])
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    Ok(role)
}

pub(crate) struct ChildContext(pub String);
impl SubagentContext for ChildContext {
    fn create(&self, prompt: &str, spec: &ModelSpec) -> (String, Arc<dyn ContextSource>) {
        let context = Arc::new(Context::new(format!("{}/{}", spec.provider, spec.name)));
        (context.system(prompt, &self.0), context)
    }
}
