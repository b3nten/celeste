//! Shared model, transcript and async tool interfaces.

mod delta;
pub mod message;
pub mod model;
pub mod round;
pub mod tools;

pub use delta::Delta;
pub use message::{Message, Part, ProviderEcho, Role, StopReason, Usage};
pub use model::{
    CompletionRequest, CompletionStream, InputCapabilities, Model, ModelError, ModelSource,
    ModelSpec, Reasoning, ResponseFormat, Result, Sampling, StreamItem, ToolChoice, ask,
};
#[cfg(any(test, feature = "testing"))]
pub use model::{Script, ScriptedModel};
pub use round::{Broken, check, repair, unanswered};
pub use tools::*;
