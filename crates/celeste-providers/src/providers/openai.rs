use super::*;
use crate::protocol::responses;

pub struct OpenAi;

impl Provider for OpenAi {
    fn id(&self) -> crate::ProviderId {
        crate::ProviderId::OpenAi
    }

    fn defaults(&self) -> ProviderDefaults {
        ProviderDefaults {
            endpoint: "https://api.openai.com/v1",
            catalog: "openai",
            variables: &["OPENAI_API_KEY"],
            model: "gpt-5.4-mini",
        }
    }

    fn request(&self, model: &ModelSpec, req: &CompletionRequest) -> Result<ProviderRequest> {
        responses::request(model, req)
    }

    fn decoder(&self, model: &ModelSpec) -> Box<dyn StreamDecoder> {
        responses::Decoder::boxed(model)
    }
}
