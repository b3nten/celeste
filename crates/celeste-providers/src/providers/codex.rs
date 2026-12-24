use super::*;
use crate::protocol::responses;
use celeste_core::InputCapabilities;

pub struct Codex;

impl Provider for Codex {
    fn id(&self) -> crate::ProviderId {
        crate::ProviderId::Codex
    }

    fn defaults(&self) -> ProviderDefaults {
        ProviderDefaults {
            endpoint: "https://chatgpt.com/backend-api/codex",
            catalog: "openai",
            variables: &[],
            model: "gpt-5.4",
        }
    }

    fn inputs(&self, catalog: Option<InputCapabilities>) -> InputCapabilities {
        InputCapabilities {
            pdf: false,
            image: catalog.unwrap_or(InputCapabilities::ALL).image,
        }
    }

    fn request(&self, model: &ModelSpec, req: &CompletionRequest) -> Result<ProviderRequest> {
        let mut wire = responses::request(model, req)?;
        wire.headers = &[("originator", "celeste")];
        let body = wire.body.as_object_mut().expect("Responses request object");
        for key in [
            "max_output_tokens",
            "max_tokens",
            "temperature",
            "top_p",
            "stop",
        ] {
            body.remove(key);
        }
        body.entry("instructions").or_insert_with(|| "".into());
        body.insert("store".into(), false.into());
        Ok(wire)
    }

    fn decoder(&self, model: &ModelSpec) -> Box<dyn StreamDecoder> {
        responses::Decoder::boxed(model)
    }
}
