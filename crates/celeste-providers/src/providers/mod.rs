use crate::{Provider, ProviderDefaults, ProviderRequest, StreamDecoder};
use celeste_core::{CompletionRequest, ModelSpec, Result};
mod codex;
mod deepseek;
mod fireworks;
mod mistral;
mod openai;
mod openrouter;
pub(super) use {
    codex::Codex, deepseek::DeepSeek, fireworks::Fireworks, mistral::Mistral, openai::OpenAi,
    openrouter::OpenRouter,
};
