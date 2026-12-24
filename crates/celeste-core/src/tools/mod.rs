//! Async tools independent of any particular workspace or approval policy.

use crate::Message;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;

mod cancel;
mod error;
pub mod wire;

pub use cancel::CancelToken;
pub use error::ToolError;
pub use wire::*;

/// Runtime facts available to a tool call.
#[derive(Debug, Clone, Default)]
pub struct ToolContext {
    pub cancel: CancelToken,
    pub input: Option<crate::InputCapabilities>,
    /// Runtime-supplied label for delegated calls, never a model argument.
    pub subagent: Option<String>,
    /// The conversation committed before this call, so an executor can make
    /// context-aware policy decisions without racing external state.
    pub history: Arc<Vec<Arc<Message>>>,
}

impl ToolContext {
    pub fn new(cancel: CancelToken) -> Self {
        Self {
            cancel,
            input: None,
            subagent: None,
            history: Arc::default(),
        }
    }

    pub fn with_history(mut self, history: Arc<Vec<Arc<Message>>>) -> Self {
        self.history = history;
        self
    }
}

/// A single model-facing capability.
#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    async fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError>;
}

#[async_trait]
impl<T: Tool + ?Sized> Tool for Box<T> {
    fn spec(&self) -> ToolSpec {
        (**self).spec()
    }

    async fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        (**self).execute(args, ctx).await
    }
}

/// A runtime can implement this to intercept dispatch. Every call, including
/// an invalid or cancelled one, must be answered with its original ID.
#[async_trait]
pub trait ToolExecutor: Send + Sync {
    fn specs(&self) -> Vec<ToolSpec>;
    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolResult;
}

/// Tools in the order they are offered to the model.
#[derive(Clone, Default)]
pub struct Toolbox {
    tools: Vec<(ToolSpec, Arc<dyn Tool>)>,
}

impl Toolbox {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, tool: impl Tool + 'static) -> Result<(), ToolError> {
        self.insert_shared(Arc::new(tool))
    }

    pub fn with(mut self, tool: impl Tool + 'static) -> Result<Self, ToolError> {
        self.insert(tool)?;
        Ok(self)
    }

    pub fn insert_shared(&mut self, tool: Arc<dyn Tool>) -> Result<(), ToolError> {
        let spec = tool.spec();
        if self.get(&spec.name).is_some() {
            return Err(ToolError::failed(format!(
                "a tool named {:?} is already registered",
                spec.name
            )));
        }
        self.tools.push((spec, tool));
        Ok(())
    }

    /// Share a selected implementation without exposing the rest of the toolbox.
    pub fn get_shared(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools
            .iter()
            .find(|(spec, _)| spec.name == name)
            .map(|(_, tool)| tool.clone())
    }

    pub fn get(&self, name: &str) -> Option<&dyn Tool> {
        self.tools
            .iter()
            .find(|(spec, _)| spec.name == name)
            .map(|(_, tool)| tool.as_ref())
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|(spec, _)| spec.clone()).collect()
    }

    async fn dispatch(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let tool = self
            .get(&call.name)
            .ok_or_else(|| ToolError::invalid(format!("unknown tool {:?}", call.name)))?;
        // Some providers leave the arguments as JSON text or omit them entirely.
        let decoded;
        let args = match &call.arguments {
            Value::String(text) => {
                decoded = serde_json::from_str(text).map_err(|err| {
                    ToolError::invalid(format!(
                        "could not parse arguments ({} bytes): {err}",
                        text.len()
                    ))
                })?;
                &decoded
            }
            Value::Null => {
                decoded = Value::Object(Default::default());
                &decoded
            }
            value => value,
        };
        tool.execute(args, ctx).await
    }
}

#[async_trait]
impl ToolExecutor for Toolbox {
    fn specs(&self) -> Vec<ToolSpec> {
        self.specs()
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolResult {
        let start = std::time::Instant::now();
        let outcome = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(ToolError::Cancelled),
            result = self.dispatch(call, ctx) => result,
        };
        let mut result = ToolResult::new(&call.id, &call.name, outcome);
        result.output.duration = start.elapsed();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Echo(&'static str);

    #[async_trait]
    impl Tool for Echo {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.0.into(),
                description: "echo arguments".into(),
                schema: json!({"type":"object"}),
            }
        }

        async fn execute(&self, args: &Value, _: &ToolContext) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text(args.to_string()))
        }
    }

    #[tokio::test]
    async fn executor_preserves_order_and_answers_each_call() {
        let mut tools = Toolbox::new().with(Echo("z")).unwrap();
        tools.insert(Echo("a")).unwrap();
        assert!(tools.insert(Box::new(Echo("z"))).is_err());
        let executor: &dyn ToolExecutor = &tools;
        assert_eq!(executor.specs(), [Echo("z").spec(), Echo("a").spec()]);
        let ctx = ToolContext::default();
        for (name, args, status, expected) in [
            ("z", json!(r#"{"x":1}"#), ToolStatus::Ok, Some(r#"{"x":1}"#)),
            ("a", Value::Null, ToolStatus::Ok, Some("{}")),
            ("z", json!("{"), ToolStatus::InvalidArguments, None),
            ("missing", json!({}), ToolStatus::InvalidArguments, None),
        ] {
            let result = executor
                .execute(&ToolCall::new("id", name, args), &ctx)
                .await;
            assert_eq!(result.id, "id");
            assert_eq!(result.tool, name);
            assert_eq!(result.status, status);
            if let Some(text) = expected {
                assert_eq!(result.text(), text);
            }
        }
        ctx.cancel.cancel();
        let call = ToolCall::new("id", "a", Value::Null);
        assert!(executor.execute(&call, &ctx).await.is_cancelled());
    }
}
