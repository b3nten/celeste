//! Native inference providers. Only the provider implementations select a protocol.
pub mod catalog;
mod model;
mod protocol;
mod provider;
mod providers;
mod stream;
#[cfg(test)]
mod tests;
mod transport;
pub use model::ProviderModel;
pub use provider::{Provider, ProviderConfig, ProviderDefaults, ProviderId, ProviderRequest};
pub use stream::StreamDecoder;
