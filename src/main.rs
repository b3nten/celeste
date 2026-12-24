mod ask;
mod provider;

use std::io::IsTerminal;
use std::process::{Child, Command as Process, ExitCode, Stdio};
use std::time::{Duration, Instant};

use celeste_core::Reasoning;
use celeste_providers::ProviderId;
use clap::{Args, Parser, Subcommand};

const START_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Parser)]
#[command(
    name = "celeste",
    version,
    about = "celeste CLI",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// Chat options when no subcommand is given; `celeste` is an alias for `celeste chat`.
    #[command(flatten)]
    chat: ChatArgs,
}

#[derive(Subcommand)]
enum Command {
    /// Ask a model one thing and print the answer.
    Ask(AskArgs),
    #[command(about = "Chat with a persistent agent in the terminal")]
    Chat(ChatArgs),
    #[command(subcommand, about = "Manage server providers and models")]
    Provider(provider::Action),
    /// Manage the celeste server.
    Server(ServerArgs),
}

#[derive(Args)]
struct ChatArgs {
    /// Open a new session, optionally prefilling the composer without sending.
    #[arg(short = 'n', long = "new", value_name = "PROMPT", num_args = 0..=1, default_missing_value = "")]
    new_session: Option<String>,
    #[arg(short, long)]
    provider: Option<String>,
    #[arg(short, long)]
    model: Option<String>,
    #[arg(short, long)]
    reasoning: Option<Reasoning>,
}

#[derive(Args)]
struct AskArgs {
    /// What to ask. Words are joined into one prompt; piped stdin is appended
    /// when present, or becomes the prompt when no words are given.
    #[arg(num_args = 0..)]
    prompt: Vec<String>,
    /// Choose the model and reasoning for future questions.
    #[arg(long, conflicts_with_all = ["prompt", "unsandboxed"])]
    configure: bool,
    /// Request host Bash for this invocation (requires server permission).
    #[arg(long)]
    unsandboxed: bool,
}

#[derive(Args)]
struct ServerArgs {
    #[command(subcommand)]
    command: ServerCommand,
}

#[derive(Subcommand)]
enum ServerCommand {
    /// Start the server in the background.
    Up,
    /// Stop the server.
    Down,
    /// Run the server in the foreground.
    Run,
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    match cli.command.unwrap_or(Command::Chat(cli.chat)) {
        Command::Ask(args) => ask::run(args),
        Command::Chat(args) => {
            if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                return Err(
                    "chat requires an interactive terminal; use celeste ask for scripts".into(),
                );
            }
            let client = local_client()?;
            tokio::runtime::Runtime::new()?.block_on(chat(client, args))
        }
        Command::Provider(action) => {
            let client = local_client()?;
            tokio::runtime::Runtime::new()?.block_on(action.run(client))
        }
        Command::Server(args) => match args.command {
            ServerCommand::Up => server_up(true),
            ServerCommand::Down => server_down(),
            ServerCommand::Run => server_run(),
        },
    }
}

fn local_client() -> Result<celeste_client::Client, Box<dyn std::error::Error>> {
    let dir = celeste_server::server::config_dir()?;
    let pid = celeste_server::server::pid_path_in(&dir);
    if celeste_server::pidfile::running_pid(&pid)?.is_none() {
        server_up(false)?;
    }
    Ok(celeste_client::Client::local_in(dir)?)
}

async fn chat(
    client: celeste_client::Client,
    args: ChatArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let prefs = client.preferences().await?;
    let saved = prefs
        .model
        .as_ref()
        .filter(|_| args.provider.is_none() && args.model.is_none());
    let registry = client.providers().await?;
    let provider = args
        .provider
        .or_else(|| saved.map(|c| c.provider.clone()))
        .or_else(|| {
            registry
                .iter()
                .find(|entry| !entry.models.is_empty())
                .map(|entry| entry.id.clone())
        })
        .unwrap_or_else(|| "deepseek".into());
    if args.model.is_none()
        && saved.is_none()
        && registry
            .iter()
            .any(|p| p.id == provider && p.models.is_empty())
    {
        return Err(format!("no eligible agent models for {provider}; refresh with `celeste provider add {provider} --catalog-only` or specify --model").into());
    }
    let model = select_model(
        &provider,
        args.model.or_else(|| saved.map(|c| c.model.clone())),
        &registry,
    );
    let mut options = celeste_client::SessionOptions::new(provider, model);
    options.reasoning = args.reasoning.or_else(|| saved.and_then(|c| c.reasoning));
    options.worker = prefs.worker;
    celeste_chat::run(client, options, args.new_session).await
}

fn select_model(
    provider: &str,
    explicit: Option<String>,
    registry: &[celeste_client::ProviderInfo],
) -> String {
    if let Some(name) = explicit {
        return name;
    }
    let default = default_model(provider);
    let Some(entry) = registry.iter().find(|entry| entry.id == provider) else {
        return default.to_owned();
    };
    entry
        .models
        .iter()
        .find(|name| name.as_str() == default)
        .or_else(|| entry.models.first())
        .cloned()
        .unwrap_or_else(|| default.to_owned())
}

/// Combine command-line words with piped stdin, treating either as optional.
/// Words win as the instruction and stdin follows as context; without words
/// the piped text is the whole prompt.
fn compose_prompt(words: &[String], piped: &str) -> Option<String> {
    let asked = words.join(" ");
    let piped = piped.trim_end();
    match (asked.trim().is_empty(), piped.is_empty()) {
        (true, true) => None,
        (true, false) => Some(piped.to_owned()),
        (false, true) => Some(asked),
        (false, false) => Some(format!("{asked}\n\n{piped}")),
    }
}

/// The model a provider is worth reaching for when the caller does not say.
fn default_model(provider: &str) -> &'static str {
    provider
        .parse::<ProviderId>()
        .unwrap_or(ProviderId::DeepSeek)
        .implementation()
        .defaults()
        .model
}

fn server_run() -> Result<(), Box<dyn std::error::Error>> {
    celeste_server::Server::load_or_init()?
        .with_configured_workspace()?
        .run()?;
    Ok(())
}

fn server_up(announce: bool) -> Result<(), Box<dyn std::error::Error>> {
    let server = celeste_server::Server::load_or_init()?;
    let pid_path = server.pid_path();

    if let Some(pid) = celeste_server::pidfile::running_pid(&pid_path)? {
        return Err(format!("server is already running (pid {pid})").into());
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut child = spawn_detached()?;

    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Some(pid) = celeste_server::pidfile::running_pid(&pid_path)?
            && pid == child.id()
            && let Ok(client) = celeste_client::Client::local_in(server.config_dir())
            && runtime.block_on(async {
                matches!(
                    tokio::time::timeout(POLL_INTERVAL * 10, client.list()).await,
                    Ok(Ok(_))
                )
            })
        {
            if announce {
                println!("server is up (pid {pid})");
                println!("  config: {}", server.config_path().display());
                println!("  pidfile: {}", pid_path.display());
            }
            return Ok(());
        }

        if let Some(status) = child.try_wait()? {
            return Err(format!("server exited during startup ({status})").into());
        }

        if Instant::now() >= deadline {
            let _ = child.kill();
            return Err("timed out waiting for the server to start".into());
        }

        std::thread::sleep(POLL_INTERVAL);
    }
}

fn server_down() -> Result<(), Box<dyn std::error::Error>> {
    let pid_path = celeste_server::server::pid_path_in(&celeste_server::server::config_dir()?);

    match celeste_server::pidfile::running_pid(&pid_path)? {
        Some(pid) => {
            celeste_server::pidfile::stop(&pid_path, pid)?;
            println!("server is down (stopped pid {pid})");
        }
        None => println!("server is down"),
    }

    Ok(())
}

/// Spawn `celeste server run` as a detached process, with no stdio and its own
/// session so it outlives the shell that started it.
fn spawn_detached() -> std::io::Result<Child> {
    let mut command = Process::new(std::env::current_exe()?);
    command
        .arg("server")
        .arg("run")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;

        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    command.spawn()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ask_accepts_a_prompt_or_piped_text() {
        let words = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            compose_prompt(&words(&["what", "time"]), ""),
            Some("what time".into())
        );
        assert_eq!(
            compose_prompt(&words(&[]), "a question\n"),
            Some("a question".into())
        );
        assert_eq!(
            compose_prompt(&words(&["summarize"]), "one\ntwo\n"),
            Some("summarize\n\none\ntwo".into())
        );
        assert_eq!(compose_prompt(&words(&[]), "  \n"), None);
        assert_eq!(compose_prompt(&[" ".into()], "\n"), None);
    }

    #[test]
    fn ask_prompt_is_optional_so_stdin_can_supply_it() {
        let cli = Cli::try_parse_from(["celeste", "ask"]).unwrap();
        let Some(Command::Ask(ask)) = cli.command else {
            panic!()
        };
        assert!(ask.prompt.is_empty());
    }

    #[test]
    fn ask_configuration_conflicts_with_execution() {
        assert!(Cli::try_parse_from(["celeste", "ask", "--configure"]).is_ok());
        for arg in ["hello", "--unsandboxed"] {
            assert!(Cli::try_parse_from(["celeste", "ask", "--configure", arg]).is_err());
        }
        assert!(Cli::try_parse_from(["celeste", "ask", "--server", "hello"]).is_err());
    }
    #[test]
    fn bare_celeste_opens_chat() {
        let cli = Cli::try_parse_from(["celeste"]).unwrap();
        assert!(cli.command.is_none());
        assert!(matches!(
            cli.command.unwrap_or(Command::Chat(cli.chat)),
            Command::Chat(_)
        ));
    }

    #[test]
    fn celeste_accepts_chat_flags_without_the_subcommand() {
        let cli = Cli::try_parse_from(["celeste", "-n", "review this", "-m", "example"]).unwrap();
        let Command::Chat(chat) = cli.command.unwrap_or(Command::Chat(cli.chat)) else {
            panic!();
        };
        assert_eq!(chat.new_session.as_deref(), Some("review this"));
        assert_eq!(chat.model.as_deref(), Some("example"));
    }

    #[test]
    fn chat_new_session_accepts_an_optional_prompt() {
        for (args, expected) in [
            (vec!["chat"], None),
            (vec!["chat", "-n", "-m", "example"], Some("")),
            (vec!["chat", "-n", "review this"], Some("review this")),
        ] {
            let cli = Cli::try_parse_from(std::iter::once("celeste").chain(args)).unwrap();
            let Some(Command::Chat(chat)) = cli.command else {
                panic!();
            };
            assert_eq!(chat.new_session.as_deref(), expected);
        }
    }

    #[test]
    fn chat_accepts_direct_model_and_reasoning() {
        let cli = Cli::try_parse_from([
            "celeste", "chat", "-p", "openai", "-m", "example", "-r", "high",
        ])
        .unwrap();
        let Some(Command::Chat(chat)) = cli.command else {
            panic!()
        };
        assert_eq!(chat.model.as_deref(), Some("example"));
        assert_eq!(chat.reasoning, Some(Reasoning::High));
    }

    #[test]
    fn explicit_models_win_over_catalog_defaults() {
        let registry = [celeste_client::ProviderInfo {
            id: "deepseek".into(),
            models: vec!["deepseek-flash".into()],
            details: Default::default(),
        }];
        assert_eq!(select_model("deepseek", None, &registry), "deepseek-flash");
        assert_eq!(
            select_model("deepseek", Some("selected".into()), &registry),
            "selected"
        );
    }

    #[test]
    fn parses_server_up() {
        let cli = Cli::try_parse_from(["celeste", "server", "up"]).unwrap();
        match cli.command {
            Some(Command::Server(args)) => {
                assert!(matches!(args.command, ServerCommand::Up));
            }
            _ => panic!("expected a server command"),
        }
    }

    #[test]
    fn parses_server_down() {
        let cli = Cli::try_parse_from(["celeste", "server", "down"]).unwrap();
        match cli.command {
            Some(Command::Server(args)) => {
                assert!(matches!(args.command, ServerCommand::Down));
            }
            _ => panic!("expected a server command"),
        }
    }

    #[test]
    fn parses_server_run() {
        let cli = Cli::try_parse_from(["celeste", "server", "run"]).unwrap();
        match cli.command {
            Some(Command::Server(args)) => {
                assert!(matches!(args.command, ServerCommand::Run));
            }
            _ => panic!("expected a server command"),
        }
    }
}
