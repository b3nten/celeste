//! Realtime voice replies from Fireworks, streamed as visible text.
//!
//! The brain holds one Fireworks model. Each reply sends the spoken history and
//! the new utterance, asks for plain spoken English with reasoning disabled,
//! and hands only visible text deltas to the caller. Dropping the reply future
//! drops the HTTP stream, which is how interruption cancels a response.

use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use celeste_core::{CompletionRequest, Delta, Message, Model, Reasoning};
use celeste_providers::{ProviderId, ProviderModel};
use futures_util::StreamExt;

/// Full Fireworks model id for the requested fast DeepSeek router.
pub const DEFAULT_MODEL: &str = "accounts/fireworks/routers/deepseek-v4p1-flash-1214-ultrafast";

const API_KEY_ENV: &str = "FIREWORKS_API_KEY";

const SYSTEM_PROMPT: &str = concat!(
    include_str!("../../../assets/persona.md"),
    "\n\n",
    include_str!("../../../assets/voice.md"),
);

pub struct Brain {
    model: ProviderModel,
}

impl Brain {
    /// Prepares a Fireworks client for a full model id. Does no network I/O;
    /// the API key is read from `FIREWORKS_API_KEY` when a reply is requested.
    pub fn new(model: &str) -> Result<Self> {
        let model = model.trim();
        ensure!(!model.is_empty(), "model id must not be empty");
        ensure!(
            std::env::var(API_KEY_ENV).is_ok_and(|key| !key.trim().is_empty()),
            "{API_KEY_ENV} is not set; export a Fireworks API key to chat"
        );
        let config = ProviderId::Fireworks
            .config()
            .with_key_from_env(API_KEY_ENV);
        let model = ProviderModel::new(config, model)
            .with_context(|| format!("cannot use Fireworks model {model:?}"))?;
        Ok(Self { model })
    }

    /// Streams one reply to `user` after `history` of `(user, assistant)`
    /// turns. Only visible text reaches `on_text`; reasoning deltas are
    /// ignored. Dropping this future drops the underlying HTTP stream.
    pub async fn reply(
        &self,
        history: &[(String, String)],
        user: &str,
        mut on_text: impl FnMut(&str),
    ) -> Result<()> {
        let mut messages = Vec::with_capacity(history.len() * 2 + 1);
        for (said, answer) in history {
            if !said.trim().is_empty() {
                messages.push(Arc::new(Message::user(said.clone())));
            }
            if !answer.trim().is_empty() {
                messages.push(Arc::new(Message::assistant(answer.clone())));
            }
        }
        messages.push(Arc::new(Message::user(user)));

        let request = CompletionRequest::new(messages)
            .with_system(SYSTEM_PROMPT)
            .with_reasoning(Reasoning::Off);

        let mut stream = self
            .model
            .stream(&request)
            .await
            .context("Fireworks request failed")?;
        while let Some(delta) = stream.next().await {
            if let Delta::Text { text } = delta.context("Fireworks stream failed")?
                && !text.is_empty()
            {
                on_text(&text);
            }
        }
        Ok(())
    }
}
