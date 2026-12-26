//! Voice demo client for a running Celeste daemon.
#[path = "demo/notes.rs"]
mod notes;
use anyhow::{Context, Result};
use celeste_client::{
    AssistantEvent::*, AudioMode, AudioOptions, Client, Error as ClientError, Reasoning,
    ServerTool as Capability,
};
use clap::Parser;
use std::io::{self, Write};
#[derive(Parser)]
#[command(about = "Voice demo client for a running Celeste daemon")]
struct Args {
    /// Model reasoning effort: off, low, medium, high, or max.
    #[arg(long, default_value_t = Reasoning::Low)]
    reasoning: Reasoning,
    #[arg(long, help = "Allow the daemon to use its web tools")]
    web: bool,
    #[arg(long, help = "Print input levels")]
    meter: bool,
    #[arg(long, help = "Report text, audio arrival and playback timing")]
    timings: bool,
    #[arg(long, help = "Add local in-memory notes tools")]
    notes: bool,
    #[arg(long, value_parser = parse_audio_mode, help = "Audio mode: raw or native (macOS)")]
    audio: Option<AudioMode>,
}
fn parse_audio_mode(value: &str) -> Result<AudioMode, String> {
    match value {
        "raw" => Ok(AudioMode::Raw),
        #[cfg(target_os = "macos")]
        "native" => Ok(AudioMode::Native),
        #[cfg(not(target_os = "macos"))]
        "native" => Err("native audio requires macOS; use `--audio raw`".into()),
        _ => Err("expected `raw` or `native`".into()),
    }
}
fn hint(err: ClientError) -> anyhow::Error {
    anyhow::Error::new(err).context("no daemon or voice endpoint; start `./target/debug/celeste server up` or install with `./install.sh --voice`")
}
#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let client = Client::local().map_err(hint)?;
    let mut b = client.assistant().reasoning(args.reasoning);
    if args.web {
        b = b.server_tool(Capability::WebFetch);
        b = b.server_tool(Capability::WebSearch);
    }
    if args.notes {
        b = b.executor(notes::Notes::new());
    }
    let mut assistant = b.voice().connect().await.map_err(hint)?;
    eprintln!(
        "Voice ready (reasoning: {}). Audio stays local; transcripts and tool results go to Fireworks.",
        args.reasoning
    );
    if args.notes {
        eprintln!("Notes are in memory only and disappear when the demo exits.");
    }
    if !assistant.tools().is_empty() {
        eprintln!("Tools: {}", assistant.tools().join(", "));
    }
    if args.web && !assistant.tools().iter().any(|name| name == "web_search") {
        eprintln!("Search unavailable: add a DeepSeek key with `celeste provider add deepseek`.");
    }
    let opt = AudioOptions {
        audio: args.audio,
        meter: args.meter,
        timings: args.timings,
    };
    let audio = assistant.start_audio_with(opt).await.context(
        "opening audio devices; check microphone permissions or try --audio raw with headphones",
    )?;
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let mut open = false;
    let result: Result<()> = loop {
        tokio::select! {
            _ = &mut ctrl_c => break Ok(()),
            event = assistant.next() => match event {
                Ok(Some(UserTranscript(text))) => say(&mut open, format_args!("You: {text}")),
                Ok(Some(TextDelta(text))) => delta(&mut open, &text),
                Ok(Some(ServerTool { name, .. })) => say(&mut open, format_args!("Web: {name}")),
                Ok(Some(ToolStarted { name, .. })) => note(&mut open, format_args!("[client: {name}]")),
                Ok(Some(Interrupted { .. })) => note(&mut open, "Interrupted"),
                Ok(Some(Done { .. })) => end_text(&mut open),
                Ok(Some(Error(message))) => note(&mut open, format_args!("Voice error: {message}")),
                Ok(Some(Lagged(count))) => note(&mut open, format_args!("Missed {count} events")),
                Ok(Some(Timing(report))) => note(&mut open, report),
                Ok(Some(_)) => {}
                Ok(None) => break Ok(()),
                Err(err) => break Err(anyhow::Error::new(err).context("voice connection lost")),
            }
        }
    };
    end_text(&mut open);
    drop(audio);
    assistant.close().await;
    result
}
fn end_text(open: &mut bool) {
    if std::mem::take(open) {
        println!();
        let _ = io::stdout().flush();
    }
}
fn say(open: &mut bool, line: impl std::fmt::Display) {
    end_text(open);
    println!("{line}");
}
fn note(open: &mut bool, line: impl std::fmt::Display) {
    end_text(open);
    eprintln!("{line}");
}
fn delta(open: &mut bool, text: &str) {
    if !*open {
        print!("Celeste: ");
        *open = true;
    }
    print!("{text}");
    let _ = io::stdout().flush();
}
