use std::{future::Future, ops::Range, pin::Pin};

use pulldown_cmark::{Event, Parser, Tag};

use crate::{Result, app::App, menu::Page};

pub(crate) type Handler =
    for<'a> fn(&'a mut App, String) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>>;

/// Declares one slash command and its action.
///
/// Commands live as individual statics so a screen can compose exactly the
/// commands it supports, and a screen can also define commands of its own
/// without touching a central catalogue.
macro_rules! command {
    (
        $(#[$meta:meta])*
        $vis:vis $ident:ident {
            name: $name:literal,
            hint: $hint:literal,
            args: none $(,)?
        }

        async fn run($app:ident, $arg:ident) $body:block
    ) => {
        $crate::commands::command!(
            @emit $(#[$meta])* $vis $ident,
            $name,
            $hint,
            $crate::commands::ArgPolicy::None,
            $app,
            $arg,
            $body
        );
    };
    (
        $(#[$meta:meta])*
        $vis:vis $ident:ident {
            name: $name:literal,
            hint: $hint:literal,
            args: optional $(,)?
        }

        async fn run($app:ident, $arg:ident) $body:block
    ) => {
        $crate::commands::command!(
            @emit $(#[$meta])* $vis $ident,
            $name,
            $hint,
            $crate::commands::ArgPolicy::Optional,
            $app,
            $arg,
            $body
        );
    };
    (
        $(#[$meta:meta])*
        $vis:vis $ident:ident {
            name: $name:literal,
            hint: $hint:literal,
            args: required $(,)?
        }

        async fn run($app:ident, $arg:ident) $body:block
    ) => {
        $crate::commands::command!(
            @emit $(#[$meta])* $vis $ident,
            $name,
            $hint,
            $crate::commands::ArgPolicy::Required,
            $app,
            $arg,
            $body
        );
    };
    (
        @emit
        $(#[$meta:meta])*
        $vis:vis $ident:ident,
        $name:literal,
        $hint:literal,
        $policy:path,
        $app:ident,
        $arg:ident,
        $body:block
    ) => {
        $(#[$meta])*
        #[allow(non_upper_case_globals)]
        $vis static $ident: $crate::commands::Command = {
            async fn run($app: &mut $crate::app::App, $arg: &str) -> $crate::Result<()> {
                $body
            }

            fn handler<'a>(
                $app: &'a mut $crate::app::App,
                args: ::std::string::String,
            ) -> ::std::pin::Pin<
                ::std::boxed::Box<
                    dyn ::std::future::Future<Output = $crate::Result<()>> + 'a
                >
            > {
                ::std::boxed::Box::pin(async move { run($app, &args).await })
            }

            $crate::commands::Command {
                name: $name,
                hint: $hint,
                args: $policy,
                run: handler,
            }
        };
    };
}

pub(crate) use command;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ArgPolicy {
    None,
    Optional,
    Required,
}

pub struct Command {
    pub name: &'static str,
    pub hint: &'static str,
    pub(crate) args: ArgPolicy,
    pub(crate) run: Handler,
}

impl Command {
    pub fn matches_prefix(&self, prefix: &str) -> bool {
        self.name
            .get(..prefix.len())
            .is_some_and(|name| name.eq_ignore_ascii_case(prefix))
    }

    pub fn takes_args(&self) -> bool {
        !matches!(self.args, ArgPolicy::None)
    }

    pub fn requires_args(&self) -> bool {
        matches!(self.args, ArgPolicy::Required)
    }

    pub(crate) async fn invoke(&self, app: &mut App, args: &str) -> Result<()> {
        (self.run)(app, args.trim().to_owned()).await
    }
}

fn parse_title(args: &str) -> Result<String> {
    if args.is_empty() || args.contains(char::is_control) {
        return Err("Enter a nonempty, single-line title: /title <text>".into());
    }
    Ok(args.into())
}

fn parse_model(args: &str) -> Result<(Option<String>, String)> {
    let (provider, name) = match args.split_once(':') {
        Some((provider, name)) => (Some(provider), name),
        None => (None, args),
    };
    if provider == Some("")
        || name.is_empty()
        || name.starts_with([':', '/'])
        || args.contains(char::is_whitespace)
        || args.contains(char::is_control)
    {
        return Err("Use /model <model> or /model <provider>:<model>".into());
    }
    Ok((provider.map(str::to_owned), name.into()))
}

command! {
    add_provider {
        name: "provider",
        hint: "Add provider · /provider add [id]",
        args: optional,
    }

    async fn run(app, args) {
        let mut words = args.split_whitespace();
        let usage = "Use /provider add [id] [--catalog-only]. Enter keys only in the masked prompt.";
        match (words.next(), words.next(), words.next(), words.next()) {
            (None | Some("add"), None, None, None) => app.provider_picker(),
            (Some("add"), Some(name), flag @ (None | Some("--catalog-only")), None) => {
                let id = name.to_ascii_lowercase().parse().map_err(|_| "Unsupported provider. Use /provider add to choose one.")?;
                app.add_provider(id, flag.is_some());
            }
            _ => return Err(usage.into()),
        }
        Ok(())
    }
}

command! {
    model {
        name: "model",
        hint: "Choose model · /model [provider:]model",
        args: optional,
    }

    async fn run(app, args) {
        if args.is_empty() {
            app.open_page(Page::Model).await
        } else {
            let (provider, name) = parse_model(args)?;
            app.select_id(false, provider, name).await
        }
    }
}

command! {
    auto_approve {
        name: "auto-approve",
        hint: "Toggle automatic approvals",
        args: none,
    }

    async fn run(app, _args) {
        app.open_page(Page::AutoApprove).await
    }
}

command! {
    theme {
        name: "theme",
        hint: "Choose a color theme",
        args: none,
    }

    async fn run(app, _args) {
        app.open_page(Page::Theme).await
    }
}

command! {
    worker {
        name: "worker",
        hint: "Choose worker model and reasoning, or None",
        args: optional,
    }
    async fn run(app, args) {
        if args.is_empty() { app.open_page(Page::Worker).await }
        else if args.eq_ignore_ascii_case("none") { app.apply_worker(None).await }
        else {
            let (provider, name) = parse_model(args)?;
            app.select_id(true, provider, name).await
        }
    }
}
command! {
    workspaces {
        name: "workspaces",
        hint: "Open or create a workspace",
        args: none,
    }

    async fn run(app, _args) {
        app.open_page(Page::Workspaces).await
    }
}

command! {
    back {
        name: "back",
        hint: "Return to session list",
        args: none,
    }

    async fn run(app, _args) {
        app.open_page(Page::Sessions).await
    }
}

command! {
    sessions {
        name: "sessions",
        hint: "Browse conversations",
        args: none,
    }

    async fn run(app, _args) {
        app.open_page(Page::Sessions).await
    }
}

command! {
    workers {
        name: "workers",
        hint: "View and stop workers",
        args: none,
    }

    async fn run(app, _args) {
        app.open_page(Page::Workers).await
    }
}

command! {
    threads {
        name: "threads",
        hint: "Open, create, promote or delete a thread",
        args: none,
    }

    async fn run(app, _args) {
        app.open_page(Page::Threads).await
    }
}

command! {
    fork {
        name: "fork",
        hint: "Open a copy without stopping the original",
        args: none,
    }

    async fn run(app, _args) {
        app.open_page(Page::Fork).await
    }
}

command! {
    title {
        name: "title",
        hint: "Rename current thread · /title <text>",
        args: required,
    }

    async fn run(app, args) {
        let value = parse_title(args)?;
        app.rename(value).await
    }
}

command! {
    new {
        name: "new",
        hint: "Start a new session · /new [title]",
        args: optional,
    }

    async fn run(app, args) {
        if args.contains(char::is_control) {
            return Err("Enter a single-line title: /new [title]".into());
        }
        app.start_session((!args.is_empty()).then_some(args)).await
    }
}

command! {
    status {
        name: "status",
        hint: "Summarize progress on this thread",
        args: none,
    }

    async fn run(app, _args) {
        app.open_page(Page::Status).await
    }
}

command! {
    dump {
        name: "dump",
        hint: "Save thread as RON · /dump <path>",
        args: required,
    }

    async fn run(app, args) {
        app.dump(args).await
    }
}

command! {
    compact {
        name: "compact",
        hint: "Compact context · /compact [instructions]",
        args: optional,
    }

    async fn run(app, args) {
        app.compact(args.to_owned()).await
    }
}

command! {
    steer {
        name: "steer",
        hint: "Guide the running turn · /steer <text>",
        args: required,
    }

    async fn run(app, args) {
        app.steer(celeste_core::Message::user(args)).await
    }
}

command! {
    retry {
        name: "retry",
        hint: "Resume the last interrupted turn",
        args: none,
    }

    async fn run(app, _args) {
        app.retry().await
    }
}

command! {
    queue {
        name: "queue",
        hint: "Queue for the next turn · /queue [text]",
        args: optional,
    }

    async fn run(app, args) {
        if args.is_empty() {
            app.open_queue()
        } else {
            app.queue(celeste_core::Message::user(args)).await
        }
    }
}

command! {
    reconnect {
        name: "reconnect",
        hint: "Reattach to this thread",
        args: none,
    }

    async fn run(app, _args) {
        app.open_page(Page::Reconnect).await
    }
}

command! {
    quit {
        name: "quit",
        hint: "Leave chat",
        args: none,
    }

    async fn run(app, _args) {
        app.open_page(Page::Quit).await
    }
}

#[derive(Clone, Copy)]
pub struct CommandSet {
    commands: &'static [&'static Command],
}

impl CommandSet {
    pub const fn new(commands: &'static [&'static Command]) -> Self {
        Self { commands }
    }

    pub fn iter(&self) -> impl Iterator<Item = &'static Command> {
        self.commands.iter().copied()
    }

    pub fn lookup(&self, name: &str) -> Option<&'static Command> {
        self.iter()
            .find(|command| command.name.eq_ignore_ascii_case(name))
    }

    fn candidate(
        &self,
        text: &str,
        literal_slashes: &[usize],
    ) -> Option<(&'static Command, usize)> {
        let start = text.rfind('\n').map_or(0, |pos| pos + 1);
        let mut code = None;
        for (offset, _) in text[start..].match_indices('/') {
            let pos = start + offset;
            if !boundary(&text[..pos]) || literal_slashes.binary_search(&pos).is_ok() {
                continue;
            }
            let rest = &text[pos + 1..];
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let Some(command) = self.lookup(&rest[..end]) else {
                continue;
            };
            if !command.takes_args() && !rest[end..].trim().is_empty() {
                continue;
            }
            let ranges = code.get_or_insert_with(|| code_ranges(text));
            if !ranges.iter().any(|range| range.contains(&pos)) {
                return Some((command, pos));
            }
        }
        None
    }

    pub fn parse(&self, text: &str, literal_slashes: &[usize]) -> Option<Invocation> {
        let (command, start) = self.candidate(text, literal_slashes)?;
        let args = text[start + 1 + command.name.len()..].trim().to_owned();
        Some(Invocation {
            command,
            start,
            args,
        })
    }

    pub fn token(
        &self,
        text: &str,
        cursor: usize,
        literal_slashes: &[usize],
    ) -> Option<Range<usize>> {
        let name_char = |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_');
        let before = text[..cursor]
            .trim_end_matches(name_char)
            .strip_suffix('/')?;
        let start = before.len();
        let after = text[cursor..].trim_start_matches(name_char);
        let end = text.len() - after.len();
        let name = &text[start + 1..end];
        if !after.trim().is_empty()
            || after.contains('\n')
            || !boundary(before)
            || !self.iter().any(|command| command.matches_prefix(name))
            || literal_slashes.contains(&start)
            || code_ranges(text).iter().any(|range| range.contains(&start))
            || self
                .candidate(text, literal_slashes)
                .is_some_and(|(_, pos)| pos < start)
        {
            return None;
        }
        Some(start..end)
    }

    pub fn unescape(&self, text: &str, literal_slashes: &[usize]) -> String {
        if !text.contains("\\/") {
            return text.to_owned();
        }
        let code = code_ranges(text);
        let mut result = String::with_capacity(text.len());
        let mut copied = 0;
        for (pos, _) in text.match_indices("\\/") {
            let rest = &text[pos + 2..];
            let name = &rest[..rest.find(char::is_whitespace).unwrap_or(rest.len())];
            if boundary(&text[..pos])
                && self.lookup(name).is_some()
                && literal_slashes.binary_search(&(pos + 1)).is_err()
                && !code.iter().any(|range| range.contains(&pos))
            {
                result.push_str(&text[copied..pos]);
                copied = pos + 1;
            }
        }
        result.push_str(&text[copied..]);
        result
    }
}

pub struct Invocation {
    pub command: &'static Command,
    pub start: usize,
    pub args: String,
}

fn code_ranges(text: &str) -> Vec<Range<usize>> {
    if !text.contains(['`', '~', '\n']) {
        return Vec::new();
    }
    Parser::new(text)
        .into_offset_iter()
        .filter_map(|(event, range)| {
            matches!(event, Event::Code(_) | Event::Start(Tag::CodeBlock(_))).then_some(range)
        })
        .collect()
}

fn boundary(before: &str) -> bool {
    before.is_empty() || before.ends_with(char::is_whitespace)
}

pub mod session_list {
    use super::CommandSet;

    /// Commands available from the session browser.
    pub static COMMANDS: CommandSet = CommandSet::new(&[
        &super::model,
        &super::add_provider,
        &super::auto_approve,
        &super::theme,
        &super::worker,
        &super::workspaces,
        &super::back,
        &super::sessions,
        &super::new,
        &super::reconnect,
        &super::quit,
    ]);
}

pub mod chat {
    use super::CommandSet;

    /// Commands available while a session is open.
    pub static COMMANDS: CommandSet = CommandSet::new(&[
        &super::model,
        &super::add_provider,
        &super::auto_approve,
        &super::theme,
        &super::worker,
        &super::workspaces,
        &super::back,
        &super::sessions,
        &super::threads,
        &super::workers,
        &super::fork,
        &super::title,
        &super::new,
        &super::status,
        &super::dump,
        &super::compact,
        &super::steer,
        &super::retry,
        &super::queue,
        &super::reconnect,
        &super::quit,
    ]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_only_executable_suffixes() {
        let commands = &chat::COMMANDS;
        for text in [
            "/back baz",
            "foo/title X",
            "~/new",
            "/title/file",
            "https://host/quit",
            "/unknown",
            "foo /quit\nnext",
            "`use /title Foo`",
            "```rs\n/quit",
            "~~~\n/quit",
            "\\/quit",
        ] {
            assert!(commands.parse(text, &[]).is_none(), "{text:?}");
            assert_eq!(commands.token(text, text.len(), &[]), None, "{text:?}");
        }
        let text = "```\n/quit\n```\n前 /title Fix /model selection";
        let command = commands.parse(text, &[]).unwrap();
        assert_eq!(&text[..command.start], "```\n/quit\n```\n前 ");
        assert_eq!(command.command.name, "title");
        assert_eq!(command.args, "Fix /model selection");
        assert_eq!(commands.token("/title Fix /quit", 16, &[]), None);
        assert!(commands.parse("draft /quit   ", &[]).is_some());
        assert!(commands.parse("draft /quit", &[6]).is_none());
    }

    #[test]
    fn argument_policies_distinguish_invalid_commands_from_prose() {
        let commands = &chat::COMMANDS;
        assert!(commands.parse("foo bar /back baz", &[]).is_none());
        let back_invocation = commands.parse("foo bar /back  ", &[]).unwrap();
        assert_eq!(back_invocation.command.name, "back");
        assert!(!back_invocation.command.takes_args());
        let title_invocation = commands.parse("foo bar /title Foo bar baz", &[]).unwrap();
        assert_eq!(title_invocation.start, "foo bar ".len());
        assert_eq!(parse_title(&title_invocation.args).unwrap(), "Foo bar baz");
        for text in ["/model a b", "/title"] {
            let invalid = commands.parse(text, &[]).unwrap();
            let valid = match invalid.command.name {
                "model" => parse_model(&invalid.args).is_ok(),
                "title" => parse_title(&invalid.args).is_ok(),
                other => panic!("unexpected command {other}"),
            };
            assert!(!valid, "{text}");
        }
        assert!(commands.parse("/reasoning high", &[]).is_none());
        assert!(commands.parse("/subagents", &[]).is_none());
    }

    #[test]
    fn compact_accepts_optional_instructions_without_reinterpreting_them() {
        for args in ["", "Ignore FoO.rs  but keep Résumé /quit"] {
            let text = format!("draft /COMPACT  {args}  ");
            let command = chat::COMMANDS.parse(&text, &[]).unwrap();
            assert_eq!(&text[..command.start], "draft ");
            assert_eq!(command.command.name, "compact");
            assert!(command.command.takes_args());
            assert_eq!(command.args, args);
        }
    }

    #[test]
    fn screens_recognize_only_their_own_commands() {
        let chat_commands = &chat::COMMANDS;
        let list_commands = &session_list::COMMANDS;
        for name in [
            "threads", "workers", "fork", "title", "status", "dump", "compact", "steer", "retry",
            "queue",
        ] {
            assert!(chat_commands.lookup(name).is_some(), "{name}");
            assert!(list_commands.lookup(name).is_none(), "{name}");
            assert!(
                list_commands.parse(&format!("/{name}"), &[]).is_none(),
                "{name}"
            );
        }
        for name in [
            "model",
            "auto-approve",
            "worker",
            "workspaces",
            "back",
            "sessions",
            "new",
            "reconnect",
            "quit",
        ] {
            assert!(list_commands.lookup(name).is_some(), "{name}");
            assert!(chat_commands.lookup(name).is_some(), "{name}");
        }
        assert_eq!(list_commands.unescape(r"\/title", &[]), r"\/title");
        assert_eq!(chat_commands.unescape(r"\/title", &[]), "/title");
    }

    #[test]
    fn escapes_do_not_rewrite_pastes_code_or_paths() {
        let text = r"\/quit `\/quit` \/model foo \/tmp/file";
        assert_eq!(
            chat::COMMANDS.unescape(text, &[1]),
            r"\/quit `\/quit` /model foo \/tmp/file"
        );
    }
}
