//! Provider setup is a local modal, never a message or a draft. In particular, the
//! key editor doesn't share the composer's undo history, selections or clipboard writes.
use celeste_client::{Client, ProviderId, ProviderInfo, ProviderRegistration};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures_util::future::BoxFuture;

use crate::Result;

pub struct Registration {
    id: ProviderId,
    step: Step,
}

enum Step {
    Key(String),
    Browser(BoxFuture<'static, std::io::Result<String>>),
    Saving(BoxFuture<'static, celeste_client::Result<ProviderInfo>>),
}

impl Registration {
    pub fn start(id: ProviderId, catalog_only: bool, client: &Client) -> Self {
        let step = if catalog_only {
            Self::save(client.clone(), id, None)
        } else if id == ProviderId::Codex {
            Step::Browser(Box::pin(celeste_auth::codex::authorize_in_chat()))
        } else {
            Step::Key(String::new())
        };
        Self { id, step }
    }

    fn save(client: Client, id: ProviderId, api_key: Option<String>) -> Step {
        Step::Saving(Box::pin(async move {
            client
                .add_provider(ProviderRegistration { id, api_key })
                .await
        }))
    }

    pub fn display(&self) -> (String, String, &'static str) {
        let id = self.id.id();
        match &self.step {
            Step::Key(key) => (
                format!(" {id} · API key "),
                if key.is_empty() {
                    "Type or paste a key".into()
                } else {
                    "•".repeat(key.len().min(48))
                },
                " Enter save · Esc cancel ",
            ),
            Step::Browser(_) => (
                format!(" {id} · Sign in "),
                "Continue in your browser…".into(),
                " Esc cancel ",
            ),
            Step::Saving(_) => (format!(" {id} "), "Registering provider…".into(), ""),
        }
    }

    /// Return true to dismiss. Dropping a browser login closes its callback listener.
    /// Once submitted, the server may already have committed a credential; wait for its reply.
    pub fn handle(&mut self, event: Event, client: &Client) -> Result<bool> {
        if matches!(self.step, Step::Saving(_)) {
            return Ok(false);
        }
        if let Event::Key(key) = &event {
            if key.kind == KeyEventKind::Release {
                return Ok(false);
            }
            if key.code == KeyCode::Esc
                || (key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c'))
            {
                return Ok(true);
            }
        }
        let Step::Key(secret) = &mut self.step else {
            return Ok(false);
        };
        match event {
            Event::Paste(text) => append(secret, text.trim())?,
            Event::Key(KeyEvent {
                code,
                modifiers,
                kind,
                ..
            }) => {
                let ctrl = modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER);
                match code {
                    KeyCode::Enter if modifiers.is_empty() && kind == KeyEventKind::Press => {
                        if secret.is_empty() {
                            return Err("Enter an API key".into());
                        }
                        self.step =
                            Self::save(client.clone(), self.id, Some(std::mem::take(secret)));
                    }
                    KeyCode::Char('v' | 'V') if ctrl && kind == KeyEventKind::Press => {
                        let text = arboard::Clipboard::new()
                            .and_then(|mut c| c.get_text())
                            .map_err(|_| "Could not read clipboard")?;
                        append(secret, text.trim())?;
                    }
                    KeyCode::Char('u') if ctrl => secret.clear(),
                    KeyCode::Backspace => {
                        secret.pop();
                    }
                    KeyCode::Char(c) if !ctrl => append(secret, c.encode_utf8(&mut [0; 4]))?,
                    _ => (),
                }
            }
            _ => (),
        }
        Ok(false)
    }

    // The event loop may stop polling on any tick. Keep each future in the modal
    // so polling resumes the same login/request, never a second registration.
    pub async fn advance(&mut self, client: &Client) -> Result<Option<ProviderInfo>> {
        match &mut self.step {
            Step::Key(_) => std::future::pending().await,
            Step::Browser(login) => {
                let bundle = login.await?;
                self.step = Self::save(client.clone(), self.id, Some(bundle));
                Ok(None)
            }
            Step::Saving(request) => Ok(Some(request.await?)),
        }
    }
}

fn append(secret: &mut String, text: &str) -> Result<()> {
    if !text.bytes().all(|b| b.is_ascii_graphic()) || secret.len() + text.len() > 8192 {
        return Err("Enter a single API key without spaces or line breaks".into());
    }
    secret.push_str(text);
    Ok(())
}
