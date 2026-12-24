mod app;
mod commands;
mod highlight;
mod input;
mod markdown;
mod menu;
mod models;
mod pick;
mod provider;
pub use pick::pick_model;
#[cfg(test)]
mod tests;
mod theme;
mod transcript;
mod view;

use std::io::{self, IsTerminal, stdout};
use std::time::{Duration, Instant};

use celeste_client::{Client, SessionOptions};
use crossterm::{
    cursor::Show,
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        EventStream, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
        PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use futures_util::StreamExt;
use ratatui::{Terminal, backend::CrosstermBackend};

use app::App;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(crate) struct Screen;

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(
            stdout(),
            PopKeyboardEnhancementFlags,
            DisableMouseCapture,
            DisableBracketedPaste,
            Show,
            LeaveAlternateScreen
        );
        let _ = disable_raw_mode();
    }
}

pub async fn run(
    client: Client,
    options: SessionOptions,
    new_session: Option<String>,
) -> Result<()> {
    if !io::stdin().is_terminal() || !stdout().is_terminal() {
        return Err(
            "Chat needs an interactive terminal. For a single prompt, use celeste ask.".into(),
        );
    }
    theme::load();
    let workspace = client.create_workspace(std::env::current_dir()?).await?;
    let mut app = App::new(client, options, workspace);
    app.start(new_session).await?;
    enable_raw_mode()?;
    let _screen = Screen;
    execute!(
        stdout(),
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableMouseCapture
    )?;
    let _ = execute!(
        stdout(),
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    );
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
    let mut input = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(33));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut dirty = true;
    let mut last_draw = Instant::now();
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let shutdown = async {
        #[cfg(unix)]
        tokio::select! {
            _ = terminate.recv() => (),
            _ = tokio::signal::ctrl_c() => (),
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
    };
    tokio::pin!(shutdown);
    while !app.quit {
        tokio::select! {
            _ = &mut shutdown => break,
            _ = tick.tick() => {
                let animate = app.busy() && app.approvals.is_empty() && last_draw.elapsed() >= Duration::from_millis(160);
                if dirty || animate {
                    terminal.draw(|frame| app.draw(frame))?;
                    dirty = false;
                    last_draw = Instant::now();
                }
            }
            // Preserve the insertion point and event order while decoding. Live
            // events, redraws and shutdown continue during the blocking job.
            result = async { app.loading.as_mut().unwrap().await }, if app.loading.is_some() => {
                app.finish_load(result);
                dirty = true;
            }
            event = input.next(), if app.loading.is_none() => {
                let Some(event) = event else { break };
                let event = event?;
                if matches!(&event, crossterm::event::Event::Mouse(mouse) if mouse.kind == crossterm::event::MouseEventKind::Moved) {
                    continue;
                }
                let result = tokio::select! {
                    _ = &mut shutdown => break,
                    result = app.handle(event) => result,
                };
                if let Err(error) = result {
                    app.error(error.to_string());
                }
                dirty = true;
            }
            result = async { app.registration.as_mut().unwrap().advance(&app.client).await }, if app.registration.is_some() => {
                app.registration_result(result);
                dirty = true;
            }
            result = async { app.status.as_mut().unwrap().await }, if app.status_pending() => {
                app.finish_status(result);
                dirty = true;
            }
            event = async { app.live.as_mut().unwrap().next_event().await }, if app.live.is_some() => {
                match event {
                    Ok(event) => app.receive(event),
                    Err(error) => app.disconnected(error.to_string()),
                }
                dirty = true;
            }
        }
    }
    Ok(())
}
