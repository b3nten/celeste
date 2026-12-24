//! Shared model/worker picker. All edits are local until Enter, except explicit
//! favourite changes. An absent worker is distinct from provider-default effort.
use crate::menu::{Action, Choice, Menu, Prompt};
use celeste_client::{ModelConfig, PreferenceChange, ProviderInfo, SessionOptions};
use celeste_core::Reasoning;
use std::collections::BTreeMap;

pub fn short_name(model: &str) -> &str {
    model.rsplit('/').next().unwrap_or(model)
}

pub fn label(config: &ModelConfig) -> String {
    let id = short_name(&config.model);
    let effort = config
        .reasoning
        .map_or_else(|| "default".to_owned(), |r| r.to_string());
    format!("{} {id} {effort}", config.provider)
}

pub struct Entry {
    pub config: ModelConfig,
    pub favourite: bool,
    saved: Option<Reasoning>,
    levels: Vec<Option<Reasoning>>,
    pub budget: bool,
}

impl Entry {
    pub fn step(&mut self, direction: isize) {
        let current = self
            .levels
            .iter()
            .position(|level| *level == self.config.reasoning)
            .unwrap_or(0);
        let next = (current as isize + direction).rem_euclid(self.levels.len() as isize);
        self.config.reasoning = self.levels[next as usize];
    }

    pub fn change(&self) -> PreferenceChange {
        if self.favourite && self.saved == self.config.reasoning {
            PreferenceChange::Unfavourite(self.config.clone())
        } else {
            PreferenceChange::Favourite(self.config.clone())
        }
    }
}

pub struct Picker {
    pub worker: bool,
    entries: BTreeMap<(String, String), Entry>,
}

impl Picker {
    pub fn entry(&self, action: &Action) -> Option<&Entry> {
        let Action::Model(provider, model) = action else {
            return None;
        };
        self.entries.get(&(provider.clone(), model.clone()))
    }
    pub fn entry_mut(&mut self, action: &Action) -> Option<&mut Entry> {
        let Action::Model(provider, model) = action else {
            return None;
        };
        self.entries.get_mut(&(provider.clone(), model.clone()))
    }
    pub fn update(&mut self, favourites: &[ModelConfig]) {
        for entry in self.entries.values_mut() {
            let saved = favourites.iter().find(|f| f.same_model(&entry.config));
            entry.favourite = saved.is_some();
            entry.saved = saved.and_then(|f| f.reasoning);
        }
    }
}

pub fn picker(
    worker: bool,
    options: &SessionOptions,
    providers: Vec<ProviderInfo>,
    favourites: Vec<ModelConfig>,
) -> Menu {
    let current = if worker {
        options.worker.clone()
    } else {
        Some(options.main_model())
    };
    menu(worker, current, providers, favourites, true)
}

/// Standalone picker: only configured eligible models, including favourites
/// and the current selection, with no manual model ID entry.
pub fn eligible(
    current: Option<ModelConfig>,
    providers: Vec<ProviderInfo>,
    favourites: Vec<ModelConfig>,
) -> Menu {
    let configured = |config: &ModelConfig| {
        providers.iter().any(|provider| {
            provider.id == config.provider
                && provider.models.iter().any(|model| model == &config.model)
        })
    };
    let favourites: Vec<_> = favourites.into_iter().filter(configured).collect();
    let current = current.filter(configured);
    menu(false, current, providers, favourites, false)
}

fn menu(
    worker: bool,
    current: Option<ModelConfig>,
    providers: Vec<ProviderInfo>,
    favourites: Vec<ModelConfig>,
    manual: bool,
) -> Menu {
    let mut choices = vec![];
    let mut entries = BTreeMap::new();
    let mut selected = 0;
    if worker {
        choices.push(Choice::new("None", "Disable workers", Action::WorkerOff));
    }
    // Keep manually selected IDs available even when not listed by the provider.
    let catalog = providers.iter().flat_map(|p| {
        p.models.iter().map(|model| ModelConfig {
            provider: p.id.clone(),
            model: model.clone(),
            reasoning: None,
        })
    });
    for mut config in favourites
        .iter()
        .cloned()
        .chain(current.iter().cloned())
        .chain(catalog)
    {
        let key = (config.provider.clone(), config.model.clone());
        if entries.contains_key(&key) {
            continue;
        }
        let saved = favourites.iter().find(|c| c.same_model(&config));
        let details = providers
            .iter()
            .find(|p| p.id == config.provider)
            .and_then(|p| p.details.get(&config.model));
        let allows = |level| details.is_none_or(|d| d.allows(level));
        if let Some(active) = current.as_ref().filter(|c| c.same_model(&config)) {
            selected = choices.len();
            config.reasoning = active.reasoning;
        } else {
            config.reasoning = config.reasoning.filter(|r| allows(*r));
        }
        let mut levels = vec![None];
        for level in [
            Reasoning::Off,
            Reasoning::Low,
            Reasoning::Medium,
            Reasoning::High,
            Reasoning::Max,
        ] {
            if allows(level) {
                levels.push(Some(level));
            }
        }
        if matches!(config.reasoning, Some(Reasoning::Budget(_))) {
            levels.push(config.reasoning);
        }
        let hint = details.map_or_else(|| key.0.clone(), |d| format!("{} · {}", key.0, d.hint()));
        choices.push(Choice::new(
            &key.1,
            hint,
            Action::Model(key.0.clone(), key.1.clone()),
        ));
        entries.insert(
            key,
            Entry {
                config,
                favourite: saved.is_some(),
                saved: saved.and_then(|f| f.reasoning),
                levels,
                budget: allows(Reasoning::Budget(1)),
            },
        );
    }
    if manual {
        choices.push(Choice::new(
            "+ Enter a model ID",
            "provider:model",
            Action::Prompt(Prompt::Model),
        ));
    }
    let mut menu = Menu::new(if worker { "Worker" } else { "Model" }, choices);
    menu.selected = selected;
    menu.picker = Some(Picker { worker, entries });
    menu
}
