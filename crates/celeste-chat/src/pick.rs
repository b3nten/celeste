//! Standalone model/reasoning picker. It drives the chat's existing picker
//! menu and rendering through `App`, limited to configured eligible models.
use std::io::{self, IsTerminal, stdout};

use celeste_client::{Client, ModelConfig, SessionOptions, WorkspaceInfo};
use crossterm::{
    event::{
        EnableBracketedPaste, Event, EventStream, KeyCode, KeyModifiers, KeyboardEnhancementFlags,
        PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{EnterAlternateScreen, enable_raw_mode},
};
use futures_util::StreamExt;
use ratatui::{Terminal, backend::CrosstermBackend};

use crate::{Screen, app::App, models};

/// Open a full-screen model picker. Returns `None` when Esc cancels, otherwise
/// the selected model together with its chosen reasoning level.
pub async fn pick_model(
    client: Client,
    current: Option<ModelConfig>,
) -> Result<Option<ModelConfig>, Box<dyn std::error::Error>> {
    if !io::stdin().is_terminal() || !stdout().is_terminal() {
        return Err("Model picker needs an interactive terminal.".into());
    }
    crate::theme::load();
    let providers = client.providers().await?;
    if providers.iter().all(|provider| provider.models.is_empty()) {
        return Err(
            "no eligible agent models; configure a provider with `celeste provider add <id>`".into(),
        );
    }
    let preferences = client.preferences().await?;
    let mut options = SessionOptions::new("", "");
    if let Some(config) = &current {
        options.set_main_model(config.clone());
    }
    let mut app = App::new(
        client,
        options,
        WorkspaceInfo {
            id: 0,
            name: String::new(),
            directory: None,
        },
    );
    app.pick_only = true;
    app.menus
        .push(models::eligible(current, providers, preferences.favourites));

    enable_raw_mode()?;
    let _screen = Screen;
    execute!(stdout(), EnterAlternateScreen, EnableBracketedPaste)?;
    let _ = execute!(
        stdout(),
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    );
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
    let mut events = EventStream::new();
    let result = loop {
        terminal.draw(|frame| app.draw_picker(frame))?;
        let event = match events.next().await {
            Some(Ok(event)) => event,
            Some(Err(error)) => return Err(error.into()),
            None => break None,
        };
        if let Event::Key(key) = &event
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'q'))
        {
            break None;
        }
        if let Err(error) = app.handle(event).await {
            app.error(error.to_string());
        }
        if let Some(config) = app.picked.take() {
            break Some(config);
        }
        if app.quit || app.menus.is_empty() {
            break None;
        }
    };
    Ok(result)
}
