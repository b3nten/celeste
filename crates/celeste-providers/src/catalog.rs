//! Only inference metadata is imported. Endpoints and credentials never come from the catalog.
use celeste_core::{InputCapabilities, ModelSpec};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io};

#[derive(Clone, Default, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct ModelInfo {
    pub name: Option<String>,
    pub family: Option<String>,
    pub status: Option<String>,
    pub modalities: Option<Modalities>,
    pub limit: Option<Limits>,
    pub reasoning: Option<bool>,
    pub reasoning_options: Option<Vec<ReasoningOption>>,
    pub tool_call: Option<bool>,
    pub temperature: Option<bool>,
    pub structured_output: Option<bool>,
    pub cost: Option<Pricing>,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Modalities {
    pub input: Option<Vec<String>>,
    pub output: Option<Vec<String>>,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct ReasoningOption {
    #[serde(rename = "type")]
    pub kind: String,
    pub values: Option<Vec<String>>,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Limits {
    pub context: Option<u32>,
    pub input: Option<u32>,
    pub output: Option<u32>,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Pricing {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

impl ModelInfo {
    pub fn inputs(&self) -> Option<InputCapabilities> {
        let formats = self.modalities.as_ref()?.input.as_ref()?;
        Some(InputCapabilities {
            image: formats.iter().any(|s| s == "image"),
            pdf: formats.iter().any(|s| s == "pdf"),
        })
    }
    /// Unknown metadata is not an explicit prohibition on a manually selected model.
    pub fn supports_text(&self) -> Option<bool> {
        let modes = self.modalities.as_ref()?;
        let text = |v: &Option<Vec<String>>| v.as_ref().map(|v| v.iter().any(|s| s == "text"));
        match (text(&modes.input), text(&modes.output)) {
            (Some(false), _) | (_, Some(false)) => Some(false),
            (Some(true), Some(true)) => Some(true),
            _ => None,
        }
    }

    pub fn suitable_for_agent(&self) -> bool {
        self.supports_text() == Some(true)
            && self.tool_call == Some(true)
            && self.reasoning == Some(true)
            && self.status.as_deref() != Some("deprecated")
    }

    pub(crate) fn spec(&self, name: &str, provider: &str) -> ModelSpec {
        let mut spec = ModelSpec::new(name, provider);
        if let Some(l) = &self.limit {
            spec.context_window = l.context.filter(|n| *n > 0);
            spec.max_output_tokens = l.output.filter(|n| *n > 0);
        }
        spec.tools = self.tool_call.unwrap_or(true);
        spec.reasoning = self.reasoning;
        spec.structured_output = self.structured_output;
        spec.temperature = self.temperature;
        spec.reasoning_efforts = self
            .reasoning_options
            .iter()
            .flatten()
            .find(|r| r.kind == "effort")
            .and_then(|r| r.values.clone())
            .unwrap_or_default();
        spec
    }
}

pub fn parse(id: &str, bytes: &[u8]) -> io::Result<BTreeMap<String, ModelInfo>> {
    let mut catalog: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid models.dev catalog"))?;
    let models = catalog
        .get_mut(id)
        .and_then(|entry| entry.get_mut("models"))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "unknown models.dev provider ID",
            )
        })?;
    let mut models: BTreeMap<String, ModelInfo> =
        serde_json::from_value(models.take()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid models.dev model metadata",
            )
        })?;
    models.retain(|id, _| {
        !id.trim().is_empty() && !id.contains("::") && !id.chars().any(char::is_control)
    });
    if models.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "provider has no models in the catalog",
        ));
    }
    Ok(models)
}
