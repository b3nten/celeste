use celeste_client::{ProviderId, QueueId, SessionInfo, ThreadId, ThreadInfo, WorkspaceInfo};

use crate::commands::{Command, CommandSet};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Workspaces,
    Sessions,
    Threads,
    Workers,
    Fork,
    Model,
    Worker,
    AutoApprove,
    Theme,
    Status,
    Reconnect,
    Quit,
}

#[derive(Clone)]
pub enum Prompt {
    Workspace,
    Model,
    Budget,
}

impl Prompt {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Workspace => "Workspace directory · absolute path",
            Self::Model => "Provider and model  ·  provider:model",
            Self::Budget => "Reasoning budget  ·  tokens",
        }
    }
}

#[derive(Clone)]
pub enum Action {
    Command(&'static Command),
    Browse(WorkspaceInfo),
    Attach(Option<ThreadId>),
    Prompt(Prompt),
    Model(String, String),
    AddProvider(ProviderId),
    WorkerOff,
    DropQueue(QueueId),
    Theme(crate::theme::Theme),
}

pub struct Choice {
    pub label: String,
    pub hint: String,
    pub action: Action,
}

impl Choice {
    pub fn new(label: impl Into<String>, hint: impl Into<String>, action: Action) -> Self {
        Self {
            label: label.into(),
            hint: hint.into(),
            action,
        }
    }
}

pub struct Menu {
    pub title: String,
    pub choices: Vec<Choice>,
    pub selected: usize,
    pub query: String,
    pub slash: bool,
    pub searchable: bool,
    pub workers: bool,
    pub picker: Option<crate::models::Picker>,
}

impl Menu {
    pub fn new(title: impl Into<String>, choices: Vec<Choice>) -> Self {
        Self {
            title: title.into(),
            choices,
            selected: 0,
            query: String::new(),
            slash: false,
            searchable: true,
            workers: false,
            picker: None,
        }
    }

    pub fn fixed(title: impl Into<String>, choices: Vec<Choice>) -> Self {
        Self {
            searchable: false,
            ..Self::new(title, choices)
        }
    }

    pub fn workers() -> Self {
        let mut menu = Self::fixed("Workers", Vec::new());
        menu.workers = true;
        menu
    }

    pub fn threads(
        session: &SessionInfo,
        threads: &[ThreadInfo],
        current: Option<ThreadId>,
        model: &str,
    ) -> Self {
        let mut choices = vec![Choice::new("+ New thread", model, Action::Attach(None))];
        for thread in threads {
            let mut hints = vec![format!("#{}", thread.id)];
            if Some(thread.id) == current {
                hints.push("current".into());
            }
            if Some(thread.id) == session.main_thread_id {
                hints.push("main".into());
            }
            if let Some(parent) = thread.parent_thread_id {
                hints.push(format!("fork of #{parent}"));
            }
            hints.push(format!(
                "{} / {}",
                thread.options.provider, thread.options.model
            ));
            choices.push(Choice::new(
                &thread.title,
                hints.join(" · "),
                Action::Attach(Some(thread.id)),
            ));
        }
        Self::new(format!("Threads  /  {}", session.title), choices)
    }

    pub fn is_threads(&self) -> bool {
        matches!(
            self.choices.first().map(|c| &c.action),
            Some(Action::Attach(None))
        )
    }

    pub fn is_models(&self) -> bool {
        self.picker.is_some()
            || self
                .choices
                .first()
                .is_some_and(|choice| matches!(choice.action, Action::Model(..)))
    }

    pub fn is_queue(&self) -> bool {
        self.choices
            .first()
            .is_some_and(|choice| matches!(&choice.action, Action::DropQueue(_)))
    }

    pub fn commands(commands: &CommandSet, prefix: &str, slash: bool) -> Option<Self> {
        let choices: Vec<_> = commands
            .iter()
            .filter(|command| command.matches_prefix(prefix))
            .map(|command| {
                Choice::new(
                    format!("/{}", command.name),
                    command.hint,
                    Action::Command(command),
                )
            })
            .collect();
        (!choices.is_empty()).then(|| Self {
            slash,
            ..Self::new("Commands", choices)
        })
    }

    pub fn filtered(&self) -> Vec<&Choice> {
        let query = self.query.to_lowercase();
        self.choices
            .iter()
            .filter(|item| {
                if query.is_empty() {
                    return true;
                }
                if self.slash {
                    return match item.action {
                        Action::Command(command) => match query.split_once(char::is_whitespace) {
                            Some((name, args)) => {
                                command.name == name
                                    && (command.takes_args() || args.trim().is_empty())
                            }
                            None => command.matches_prefix(&query),
                        },
                        _ => false,
                    };
                }
                let text = format!("{} {}", item.label, item.hint).to_lowercase();
                query.split_whitespace().all(|word| text.contains(word))
            })
            .collect()
    }

    pub fn shift(&mut self, by: isize) {
        let len = self.filtered().len().max(1);
        self.selected = (self.selected as isize + by).rem_euclid(len as isize) as usize;
    }

    pub fn choice(&self) -> Option<Action> {
        self.filtered()
            .get(self.selected)
            .map(|item| item.action.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_matches_only_command_prefixes() {
        let commands = &crate::commands::chat::COMMANDS;
        assert!(Menu::commands(commands, "not-a-command", true).is_none());
        let menu = Menu::commands(commands, "Auto-A", true).unwrap();
        assert!(matches!(
            menu.choice(),
            Some(Action::Command(command)) if command.name == "auto-approve"
        ));
        assert_eq!(
            Menu::commands(commands, "mode", true).unwrap().choices[0].label,
            "/model"
        );
    }

    #[test]
    fn menus_only_offer_commands_available_on_that_screen() {
        let list = Menu::commands(&crate::commands::session_list::COMMANDS, "", true).unwrap();
        let labels: Vec<_> = list
            .choices
            .iter()
            .map(|choice| choice.label.as_str())
            .collect();
        for hidden in ["/title", "/fork", "/compact", "/threads", "/status"] {
            assert!(!labels.contains(&hidden), "{hidden}");
        }
        assert!(labels.contains(&"/model"));
        assert!(labels.contains(&"/new"));

        let chat = Menu::commands(&crate::commands::chat::COMMANDS, "", true).unwrap();
        let labels: Vec<_> = chat
            .choices
            .iter()
            .map(|choice| choice.label.as_str())
            .collect();
        for shown in ["/title", "/fork", "/compact", "/threads", "/status"] {
            assert!(labels.contains(&shown), "{shown}");
        }
    }

    #[test]
    fn search_across_label_and_provider_is_case_insensitive() {
        let mut menu = Menu::new(
            "Models",
            vec![
                Choice::new("small", "provider-one", Action::Prompt(Prompt::Model)),
                Choice::new("large", "provider-two", Action::Prompt(Prompt::Model)),
            ],
        );
        menu.shift(-1);
        assert_eq!(menu.selected, 1);
        menu.query = "ONE SMALL".into();
        assert_eq!(menu.filtered()[0].label, "small");
    }
}
