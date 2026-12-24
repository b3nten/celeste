use crate::{catalog::ModelInfo, providers::*, stream::StreamDecoder};
use celeste_core::{CompletionRequest, InputCapabilities, ModelSpec, Result};
use serde_json::Value;
use std::{fmt, str::FromStr};

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum ProviderId {
    OpenAi,
    Codex,
    Mistral,
    DeepSeek,
    OpenRouter,
    Fireworks,
}

impl ProviderId {
    pub const ALL: [Self; 6] = [
        Self::OpenAi,
        Self::Codex,
        Self::Mistral,
        Self::DeepSeek,
        Self::OpenRouter,
        Self::Fireworks,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Codex => "codex",
            Self::Mistral => "mistral",
            Self::DeepSeek => "deepseek",
            Self::OpenRouter => "openrouter",
            Self::Fireworks => "fireworks-ai",
        }
    }

    pub fn implementation(self) -> &'static dyn Provider {
        match self {
            Self::DeepSeek => &DeepSeek,
            Self::Mistral => &Mistral,
            Self::OpenAi => &OpenAi,
            Self::Codex => &Codex,
            Self::OpenRouter => &OpenRouter,
            Self::Fireworks => &Fireworks,
        }
    }

    pub fn inputs(self, catalog: Option<InputCapabilities>) -> InputCapabilities {
        self.implementation().inputs(catalog)
    }

    pub fn config(self) -> ProviderConfig {
        let defaults = self.implementation().defaults();
        ProviderConfig {
            kind: self,
            endpoint: defaults.endpoint.into(),
            key: Key::Default(defaults.variables),
            headers: vec![],
        }
    }
}

pub struct ProviderDefaults {
    pub endpoint: &'static str,
    pub catalog: &'static str,
    pub variables: &'static [&'static str],
    pub model: &'static str,
}

/// The JSON is already in the service's native wire format. Never contains credentials.
pub struct ProviderRequest {
    pub path: &'static str,
    pub headers: &'static [(&'static str, &'static str)],
    pub body: Value,
}

/// Stateless provider behavior; the decoder is fresh for every request.
pub trait Provider: Send + Sync {
    fn id(&self) -> ProviderId;

    fn defaults(&self) -> ProviderDefaults;

    fn inputs(&self, catalog: Option<InputCapabilities>) -> InputCapabilities {
        catalog.unwrap_or(InputCapabilities::ALL)
    }

    fn capabilities(&self, name: &str, info: &ModelInfo) -> ModelSpec {
        let mut spec = info.spec(name, self.id().id());
        spec.input = self.inputs(info.inputs());
        spec
    }

    fn request(&self, model: &ModelSpec, req: &CompletionRequest) -> Result<ProviderRequest>;

    fn decoder(&self, model: &ModelSpec) -> Box<dyn StreamDecoder>;
}

// Keep registration JSON compatible with the original string IDs, but only
// allow supported services to cross the registration boundary.
impl serde::Serialize for ProviderId {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.id())
    }
}

impl<'de> serde::Deserialize<'de> for ProviderId {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let id = <String as serde::Deserialize>::deserialize(deserializer)?;
        id.parse()
            .map_err(|_| serde::de::Error::custom("unsupported provider"))
    }
}

impl FromStr for ProviderId {
    type Err = String;

    fn from_str(id: &str) -> std::result::Result<Self, String> {
        let id = match id {
            "open-router" => "openrouter",
            "fireworks" => "fireworks-ai",
            other => other,
        };
        Self::ALL
            .into_iter()
            .find(|p| p.id() == id)
            .ok_or_else(|| format!("unknown provider {id:?}"))
    }
}

pub(crate) enum Key {
    Default(&'static [&'static str]),
    Env(String),
    Literal(String),
}

pub struct ProviderConfig {
    pub(crate) kind: ProviderId,
    pub(crate) endpoint: String,
    pub(crate) key: Key,
    pub(crate) headers: Vec<(String, String)>,
}

impl fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderConfig")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl ProviderConfig {
    pub fn with_endpoint(mut self, base: impl Into<String>) -> Self {
        self.endpoint = base.into();
        self
    }

    pub fn with_key(mut self, key: impl Into<String>) -> Self {
        self.key = Key::Literal(key.into());
        self
    }

    pub fn with_key_from_env(mut self, variable: impl Into<String>) -> Self {
        self.key = Key::Env(variable.into());
        self
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}
