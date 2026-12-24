use crate::{ProviderConfig, transport};
use async_trait::async_trait;
use celeste_core::{
    CompletionRequest, CompletionStream, InputCapabilities, Model, ModelError, ModelSpec,
    ResponseFormat, Result,
};

pub struct ProviderModel {
    config: ProviderConfig,
    spec: ModelSpec,
}

impl ProviderModel {
    pub fn new(config: ProviderConfig, model: impl Into<String>) -> Result<Self> {
        let mut spec = ModelSpec::new(model, config.kind.id());
        spec.input = config.kind.inputs(None);
        Ok(Self { config, spec })
    }

    pub fn with_spec(mut self, spec: &ModelSpec) -> Result<Self> {
        if spec.provider != self.spec.provider || spec.name != self.spec.name {
            return Err(ModelError::BadModel {
                model: spec.name.clone(),
                message: "mismatched provider or model specification".into(),
            });
        }
        self.spec = spec.clone();
        Ok(self.with_inputs(spec.input))
    }

    pub fn with_inputs(mut self, inputs: InputCapabilities) -> Self {
        self.spec.input = self.config.kind.inputs(Some(inputs));
        self
    }

    pub fn with_context_window(mut self, tokens: u32) -> Self {
        self.spec.context_window = Some(tokens);
        self
    }
}

#[async_trait]
impl Model for ProviderModel {
    fn spec(&self) -> &ModelSpec {
        &self.spec
    }

    async fn stream(&self, request: &CompletionRequest) -> Result<CompletionStream> {
        let implementation = self.config.kind.implementation();
        if (!request.tools.is_empty() && !self.spec.tools)
            || (matches!(request.response_format, Some(ResponseFormat::Schema { .. }))
                && self.spec.structured_output == Some(false))
        {
            return Err(ModelError::BadModel {
                model: self.spec.name.clone(),
                message: "requested tools or structured output not supported by model".into(),
            });
        }
        let wire = implementation.request(&self.spec, request)?;
        transport::send(&self.config, wire, implementation.decoder(&self.spec)).await
    }
}
