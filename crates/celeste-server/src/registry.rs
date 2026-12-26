use crate::{codex::Tokens as CodexTokens, store::Store};
use async_trait::async_trait;
use celeste_auth::Keychain;
use celeste_core::{CompletionRequest, CompletionStream, Model, ModelError, ModelSpec};
use celeste_protocol::{ModelDetails, ProviderInfo, ProviderRegistration};
use celeste_providers::{ProviderConfig, ProviderId, ProviderModel};
use reqwest::{Client, redirect::Policy};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io,
    path::Path,
    sync::{Arc, RwLock},
    time::Duration,
};
use tokio::{sync::Mutex, task::spawn_blocking};

const CATALOG: &str = "https://models.dev/api.json";
const MAX_CATALOG_BYTES: usize = 64 * 1024 * 1024;

pub(crate) const VOICE_PROVIDER: &str = "fireworks-ai";
pub(crate) const VOICE_MODEL: &str =
    "accounts/fireworks/routers/deepseek-v4p1-flash-1214-ultrafast";

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn native(id: &str) -> Option<ProviderId> {
    id.parse().ok()
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Registered {
    #[serde(default)]
    catalog: BTreeMap<String, celeste_providers::catalog::ModelInfo>,
    #[serde(default)]
    inputs: BTreeMap<String, celeste_core::InputCapabilities>,
    info: ProviderInfo,
    #[serde(default)]
    context_windows: BTreeMap<String, u32>,
    account: Option<String>,
    #[serde(skip)]
    refresh: Arc<Mutex<()>>,
}

impl Registered {
    fn public_info(&self) -> ProviderInfo {
        let mut info = self.info.clone();
        let kind = native(&info.id);
        info.models.clear();
        for name in &self.info.models {
            let legacy = celeste_providers::catalog::ModelInfo::default();
            let model = self.catalog.get(name).unwrap_or(&legacy);
            let input = kind
                .map(|p| p.inputs(model.inputs().or_else(|| self.inputs.get(name).copied())))
                .unwrap_or(celeste_core::InputCapabilities::TEXT);
            let context = model
                .limit
                .as_ref()
                .and_then(|l| l.context)
                .or_else(|| self.context_windows.get(name).copied());
            let options = model.reasoning_options.as_deref().unwrap_or_default();
            info.details.insert(
                name.clone(),
                ModelDetails {
                    context,
                    max_output: model.limit.as_ref().and_then(|l| l.output),
                    text: model.supports_text(),
                    reasoning: model.reasoning,
                    tools: model.tool_call,
                    image: input.image,
                    pdf: input.pdf,
                    deprecated: model.status.as_deref() == Some("deprecated"),
                    efforts: options
                        .iter()
                        .find(|r| r.kind == "effort")
                        .and_then(|r| r.values.clone())
                        .unwrap_or_default(),
                    toggle: options.iter().any(|r| r.kind == "toggle"),
                    budget: options.iter().any(|r| r.kind == "budget_tokens"),
                },
            );
            if kind.is_some() && model.suitable_for_agent() {
                info.models.push(name.clone());
            }
        }
        info
    }
}

fn parse_catalog(id: ProviderId, bytes: &[u8]) -> io::Result<Registered> {
    let catalog_id = id.implementation().defaults().catalog;
    let catalog = celeste_providers::catalog::parse(catalog_id, bytes)?;
    let models = catalog.keys().cloned().collect();
    Ok(Registered {
        catalog,
        inputs: BTreeMap::new(),
        context_windows: BTreeMap::new(),
        info: ProviderInfo {
            id: id.id().into(),
            models,
            details: BTreeMap::new(),
        },
        account: None,
        refresh: Arc::default(),
    })
}

async fn fetch_catalog() -> io::Result<Vec<u8>> {
    let client = Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(io::Error::other)?;
    let mut response = client.get(CATALOG).send().await.map_err(io::Error::other)?;
    if !response.status().is_success() {
        return Err(io::Error::other(format!(
            "models.dev returned {}",
            response.status()
        )));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(io::Error::other)? {
        if bytes.len() + chunk.len() > MAX_CATALOG_BYTES {
            return Err(io::Error::other("models.dev catalog exceeds size limit"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[derive(Serialize, Deserialize)]
struct Credential {
    provider: String,
    secret: Secret,
}

#[derive(Serialize, Deserialize)]
enum Secret {
    ApiKey(String),
    Codex(CodexTokens),
}

impl Secret {
    fn parse(provider: ProviderId, key: Option<String>) -> io::Result<Option<Self>> {
        match (provider, key) {
            (_, None) => Ok(None),
            (ProviderId::Codex, Some(bundle)) => {
                Ok(Some(Self::Codex(CodexTokens::parse(&bundle)?)))
            }
            (_, Some(key)) if key.trim().is_empty() || key.chars().any(char::is_control) => {
                Err(invalid("invalid provider API key"))
            }
            (_, Some(key)) => Ok(Some(Self::ApiKey(key))),
        }
    }
}

trait Vault: Send + Sync {
    fn set(&self, account: &str, secret: &str) -> io::Result<()>;
    fn get(&self, account: &str) -> io::Result<String>;
    fn delete(&self, account: &str) -> io::Result<()>;
}

struct SystemVault;

const SERVICE: &str = "celeste.providers";

impl Vault for SystemVault {
    fn set(&self, account: &str, secret: &str) -> io::Result<()> {
        Keychain::new(SERVICE, account)?.set(secret)
    }

    fn get(&self, account: &str) -> io::Result<String> {
        Keychain::new(SERVICE, account)?.get()
    }

    fn delete(&self, account: &str) -> io::Result<()> {
        Keychain::new(SERVICE, account)?.delete()
    }
}

pub(crate) type Providers = BTreeMap<String, Arc<Registered>>;

#[derive(Clone)]
pub(crate) struct Registry {
    pub(crate) store: Arc<Store>,
    entries: Arc<RwLock<Providers>>,
    writes: Arc<Mutex<()>>,
    vault: Arc<dyn Vault>,
}

impl Registry {
    pub(crate) fn new(dir: &Path) -> io::Result<Self> {
        let store = Arc::new(Store::open(dir)?);
        let entries = store.providers()?;
        Ok(Self {
            store,
            entries: Arc::new(RwLock::new(entries)),
            writes: Arc::default(),
            vault: Arc::new(SystemVault),
        })
    }

    pub(crate) fn providers(&self) -> io::Result<Vec<ProviderInfo>> {
        let entries = self
            .entries
            .read()
            .map_err(|_| io::Error::other("registry unavailable"))?;
        Ok(entries.values().map(|entry| entry.public_info()).collect())
    }

    pub(crate) async fn add(&self, registration: ProviderRegistration) -> io::Result<ProviderInfo> {
        let ProviderRegistration { id, api_key } = registration;
        let secret = Secret::parse(id, api_key)?;
        let catalog = fetch_catalog().await?;
        let entry = spawn_blocking(move || parse_catalog(id, &catalog))
            .await
            .map_err(io::Error::other)??;
        self.register(entry, secret).await
    }

    async fn register(
        &self,
        mut entry: Registered,
        secret: Option<Secret>,
    ) -> io::Result<ProviderInfo> {
        // Persisted registries can still contain legacy catalog-only entries.
        // Never write a new one, even if no secret was supplied.
        let kind = native(&entry.info.id)
            .filter(|kind| kind.id() == entry.info.id)
            .ok_or_else(|| invalid("unsupported provider"))?;
        let guard = self.writes.clone().lock_owned().await;
        let previous = self.lookup(&entry.info.id)?;
        let old_account = previous.as_ref().and_then(|old| old.account.clone());
        if let Some(old) = previous {
            entry.refresh = old.refresh.clone();
            if secret.is_none() {
                entry.account = old.account.clone();
            }
        }
        let refreshing = entry.refresh.clone().lock_owned().await;
        let registry = self.clone();
        spawn_blocking(move || {
            let _locks = (guard, refreshing);
            let info = entry.public_info();
            if let Some(secret) = secret {
                entry.account = Some(registry.store_credential(kind, secret)?);
            }
            let account = entry.account.clone();
            let result = registry.persist(entry);
            if account != old_account {
                let obsolete = if result.is_ok() { old_account } else { account };
                if let Some(account) = obsolete {
                    let _ = registry.vault.delete(&account);
                }
            }
            result.map(|_| info)
        })
        .await
        .map_err(io::Error::other)?
    }

    fn store_credential(&self, kind: ProviderId, secret: Secret) -> io::Result<String> {
        let id = kind.id();
        if (kind == ProviderId::Codex) != matches!(secret, Secret::Codex(..)) {
            return Err(invalid(
                "codex requires a Codex sign-in credential and other providers require an API key",
            ));
        }
        let nonce = getrandom::u64()
            .map_err(|_| io::Error::other("could not allocate keychain account"))?;
        let account = format!("{id}-{nonce:016x}");
        let credential = Credential {
            provider: id.to_owned(),
            secret,
        };
        self.vault
            .set(&account, &serde_json::to_string(&credential)?)?;
        Ok(account)
    }

    fn persist(&self, entry: Registered) -> io::Result<()> {
        let mut entries = self
            .entries
            .write()
            .map_err(|_| io::Error::other("registry unavailable"))?;
        self.store.save_provider(&entry.info.id, &entry)?;
        entries.insert(entry.info.id.clone(), Arc::new(entry));
        Ok(())
    }

    fn lookup(&self, id: &str) -> io::Result<Option<Arc<Registered>>> {
        Ok(self
            .entries
            .read()
            .map_err(|_| io::Error::other("registry unavailable"))?
            .get(id)
            .cloned())
    }

    pub(crate) fn resolve(
        &self,
        provider: &str,
        model: &str,
    ) -> celeste_core::Result<Arc<dyn Model>> {
        self.resolve_inner(provider, model, false)
    }

    fn resolve_inner(
        &self,
        provider: &str,
        model: &str,
        fixed_router: bool,
    ) -> celeste_core::Result<Arc<dyn Model>> {
        let Some(entry) = self
            .lookup(provider)
            .map_err(|error| ModelError::provider(provider, error.to_string()))?
        else {
            let inner = crate::transport::resolve(provider, model)?;
            if inner.spec().provider == provider {
                return Ok(inner);
            }
            let mut spec = inner.spec().clone();
            spec.provider = provider.into();
            return Ok(Arc::new(ExactProvider { spec, inner }));
        };
        let kind = native(provider).ok_or_else(|| ModelError::BadModel {
            model: model.into(),
            message: format!("{provider} is catalog-only; no native adapter is available"),
        })?;
        if model.contains("::")
            || (!fixed_router && !entry.info.models.iter().any(|name| name == model))
        {
            return Err(ModelError::BadModel {
                model: model.into(),
                message: format!("not registered for {provider}"),
            });
        }
        let spec = if let Some(info) = entry.catalog.get(model) {
            if info.supports_text() == Some(false) {
                return Err(ModelError::BadModel {
                    model: model.into(),
                    message: "model does not accept and produce text".into(),
                });
            }
            kind.implementation().capabilities(model, info)
        } else {
            // Registrations from before the full metadata cache remain explicitly selectable.
            let mut spec = ModelSpec::new(model, provider);
            spec.input = kind.inputs(entry.inputs.get(model).copied());
            spec.context_window = entry.context_windows.get(model).copied();
            spec
        };
        Ok(Arc::new(RegisteredModel {
            kind,
            registry: self.clone(),
            spec,
            refresh: entry.refresh.clone(),
        }))
    }
}

struct ExactProvider {
    spec: ModelSpec,
    inner: Arc<dyn Model>,
}

#[async_trait]
impl Model for ExactProvider {
    fn spec(&self) -> &ModelSpec {
        &self.spec
    }

    async fn stream(&self, request: &CompletionRequest) -> celeste_core::Result<CompletionStream> {
        self.inner.stream(request).await
    }
}

struct RegisteredModel {
    kind: ProviderId,
    registry: Registry,
    spec: ModelSpec,
    refresh: Arc<Mutex<()>>,
}

impl Registry {
    /// Permit just the server's fixed router even when the catalog omits it.
    pub(crate) fn voice_model(&self) -> celeste_core::Result<Arc<dyn Model>> {
        self.resolve_inner(VOICE_PROVIDER, VOICE_MODEL, true)
    }
    /// Snapshot only the capability, never the secret. Catalog-only entries
    /// without an account do not enable billable web requests.
    pub(crate) fn web_backend(&self) -> io::Result<&'static str> {
        Ok(
            if self
                .lookup("deepseek")?
                .is_some_and(|e| e.account.is_some())
            {
                "deepseek"
            } else {
                "generic"
            },
        )
    }

    // Callers hold the provider's refresh lock through keychain access.
    async fn api_key(&self, id: &str, account: String) -> io::Result<String> {
        let vault = self.vault.clone();
        let raw = spawn_blocking(move || vault.get(&account))
            .await
            .map_err(io::Error::other)??;
        let credential: Credential =
            serde_json::from_str(&raw).map_err(|_| invalid("invalid keychain credential"))?;
        if credential.provider != id {
            return Err(invalid("credential does not match provider endpoint"));
        }
        match credential.secret {
            Secret::ApiKey(key) => Ok(key),
            Secret::Codex(_) => Err(invalid("provider requires an API key credential")),
        }
    }

    async fn web_key(&self) -> io::Result<String> {
        let entry = || {
            self.lookup("deepseek")?
                .ok_or_else(|| invalid("DeepSeek not registered"))
        };
        let _guard = entry()?.refresh.clone().lock_owned().await;
        let account = entry()?
            .account
            .clone()
            .ok_or_else(|| invalid("no DeepSeek credential"))?;
        self.api_key("deepseek", account).await
    }
}

#[async_trait::async_trait]
impl celeste_tools::web::DeepSeekKey for Registry {
    async fn key(&self) -> Result<String, celeste_core::ToolError> {
        self.web_key().await.map_err(|_| {
            celeste_core::ToolError::failed(
                "DeepSeek credential unavailable; check provider registration",
            )
        })
    }
}

impl RegisteredModel {
    async fn provider(&self) -> io::Result<ProviderConfig> {
        if self.kind == ProviderId::Codex {
            return self.codex_provider().await;
        }
        let _guard = self.refresh.clone().lock_owned().await;
        let id = &self.spec.provider;
        let entry = self
            .registry
            .lookup(id)?
            .ok_or_else(|| invalid("provider is no longer registered"))?;
        let Some(account) = entry.account.clone() else {
            return Ok(self.kind.config());
        };
        let key = self.registry.api_key(id, account).await?;
        Ok(self.kind.config().with_key(key))
    }

    async fn codex_provider(&self) -> io::Result<ProviderConfig> {
        let _guard = self.refresh.clone().lock_owned().await;
        let id = &self.spec.provider;
        let entry = self
            .registry
            .lookup(id)?
            .ok_or_else(|| invalid("provider is no longer registered"))?;
        let account = entry.account.clone().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "codex is not signed in; run `celeste provider add codex`",
            )
        })?;
        let vault = self.registry.vault.clone();
        let name = account.clone();
        let raw = spawn_blocking(move || vault.get(&name))
            .await
            .map_err(io::Error::other)??;
        let credential: Credential =
            serde_json::from_str(&raw).map_err(|_| invalid("invalid keychain credential"))?;
        if credential.provider != *id {
            return Err(invalid("credential does not match provider endpoint"));
        }
        let Secret::Codex(mut tokens) = credential.secret else {
            return Err(invalid("codex requires a Codex sign-in credential"));
        };
        let refreshed = tokens.refresh_if_needed().await?;
        let key = tokens.access_token().to_owned();
        let account_id = tokens.account_id().to_owned();
        if refreshed {
            let updated = Credential {
                provider: credential.provider,
                secret: Secret::Codex(tokens),
            };
            let value = serde_json::to_string(&updated)?;
            let vault = self.registry.vault.clone();
            spawn_blocking(move || vault.set(&account, &value))
                .await
                .map_err(io::Error::other)??;
        }
        Ok(ProviderId::Codex
            .config()
            .with_key(key)
            .with_header("chatgpt-account-id", account_id))
    }
}

#[async_trait]
impl Model for RegisteredModel {
    fn spec(&self) -> &ModelSpec {
        &self.spec
    }

    async fn stream(&self, request: &CompletionRequest) -> celeste_core::Result<CompletionStream> {
        let provider = self
            .provider()
            .await
            .map_err(|error| ModelError::provider(&self.spec.provider, error.to_string()))?;
        ProviderModel::new(provider, &self.spec.name)?
            .with_spec(&self.spec)?
            .stream(request)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    const FIXTURE: &[u8] = br#"{
        "deepseek": {"models": {"deepseek-flash": {}}},
        "openrouter": {
            "api": "https://untrusted.invalid/",
            "env": ["UNRELATED_SECRET"],
            "models": {"z/model:free": {}, "a/model": {"limit":{"context":8192}}, "genai_1::unsafe": {}}
        },
        "unknown-provider": {
            "npm": "@ai-sdk/openai-compatible",
            "api": "https://untrusted.invalid/",
            "models": {"model": {}}
        },
        "openai": {"models": {"a": {"limit": {"context": 4096},"reasoning":true,"tool_call":true,"modalities":{"input":["text"],"output":["text"]}}}},
        "empty": {"models": {}}
    }"#;

    #[derive(Default)]
    struct FakeVault(StdMutex<BTreeMap<String, String>>);

    impl Vault for FakeVault {
        fn set(&self, account: &str, secret: &str) -> io::Result<()> {
            self.0.lock().unwrap().insert(account.into(), secret.into());
            Ok(())
        }

        fn get(&self, account: &str) -> io::Result<String> {
            self.0
                .lock()
                .unwrap()
                .get(account)
                .cloned()
                .ok_or_else(|| io::Error::other("keychain locked"))
        }

        fn delete(&self, account: &str) -> io::Result<()> {
            self.0.lock().unwrap().remove(account);
            Ok(())
        }
    }

    fn registry(dir: &Path, vault: Arc<FakeVault>) -> Registry {
        Registry {
            vault,
            ..Registry::new(dir).unwrap()
        }
    }

    fn entry(id: &str) -> Registered {
        parse_catalog(id.parse().unwrap(), FIXTURE).unwrap()
    }

    #[test]
    fn catalog_input_modalities_remain_independent_and_survive_persistence() {
        let catalog = br#"{"openai":{"models":{
            "text":{"modalities":{"input":["text"]}},
            "vision":{"modalities":{"input":["text","image"]}},
            "document":{"modalities":{"input":["text","pdf"]}}
        }}}"#;
        let parsed = parse_catalog(ProviderId::OpenAi, catalog).unwrap();
        let entry: Registered =
            serde_json::from_slice(&serde_json::to_vec(&parsed).unwrap()).unwrap();
        assert_eq!(
            entry.catalog["text"].inputs().unwrap(),
            celeste_core::InputCapabilities::TEXT
        );
        assert!(
            entry.catalog["vision"].inputs().unwrap().image
                && !entry.catalog["vision"].inputs().unwrap().pdf
        );
        assert!(
            entry.catalog["document"].inputs().unwrap().pdf
                && !entry.catalog["document"].inputs().unwrap().image
        );
        assert!(
            !ProviderId::Codex
                .inputs(Some(entry.catalog["document"].inputs().unwrap()))
                .pdf
        );
    }

    #[test]
    fn agent_picker_excludes_ineligible_models_but_keeps_the_full_catalog() {
        let bytes=br#"{"mistral":{"models":{
            "agent":{"modalities":{"input":["text"],"output":["text"]},"tool_call":true,"reasoning":true,"reasoning_options":[{"type":"effort","values":["none","high"]}]},
            "deprecated":{"modalities":{"input":["text"],"output":["text"]},"tool_call":true,"reasoning":true,"status":"deprecated"},
            "no-tools":{"modalities":{"input":["text"],"output":["text"]},"tool_call":false,"reasoning":true},
            "no-reasoning":{"modalities":{"input":["text"],"output":["text"]},"tool_call":true,"reasoning":false},
            "audio":{"modalities":{"input":["text"],"output":["audio"]},"tool_call":true,"reasoning":true},
            "unknown":{}
        }}}"#;
        let registered = parse_catalog(ProviderId::Mistral, bytes).unwrap();
        let info = registered.public_info();
        assert_eq!(info.models, ["agent"]);
        assert_eq!(info.details.len(), 6);
        assert_eq!(info.details["audio"].text, Some(false));
        assert!(info.details["agent"].allows(celeste_core::Reasoning::High));
        assert!(!info.details["agent"].allows(celeste_core::Reasoning::Medium));
    }

    #[test]
    fn only_exact_catalog_ids_and_non_routing_model_names_are_imported() {
        assert_eq!(
            entry("openrouter").public_info().details["a/model"]
                .context
                .unwrap(),
            8192
        );
        assert_eq!(entry("openrouter").info.models, ["a/model", "z/model:free"]);
        let codex = entry("codex");
        assert_eq!(codex.info.id, "codex");
        assert_eq!(codex.info.models, ["a"]);
        assert_eq!(codex.public_info().details["a"].context.unwrap(), 4096);
        assert_eq!(entry("open-router").info.id, "openrouter");
        assert!(parse_catalog(ProviderId::Mistral, FIXTURE).is_err());
        assert!(parse_catalog(ProviderId::OpenRouter, b"corrupt").is_err());
        assert!(native("genai_1").is_none());
    }

    #[tokio::test]
    async fn voice_model_handles_unregistered_and_non_catalog_router() {
        let dir = tempfile::tempdir().unwrap();
        let registry = registry(dir.path(), Arc::new(FakeVault::default()));
        let unregistered = registry.voice_model().unwrap();
        assert_eq!(unregistered.spec().provider, VOICE_PROVIDER);
        assert_eq!(unregistered.spec().name, VOICE_MODEL);

        let mut entry = parse_catalog(
            "fireworks-ai".parse().unwrap(),
            br#"{"fireworks-ai":{"models":{"accounts/fireworks/models/deepseek-v4p1-flash":{}}}}"#,
        )
        .unwrap();
        entry.context_windows.insert(VOICE_MODEL.into(), 4096);
        registry
            .register(entry, Some(Secret::ApiKey("fake-key".into())))
            .await
            .unwrap();
        let registered = registry.voice_model().unwrap();
        assert_eq!(registered.spec().provider, VOICE_PROVIDER);
        assert_eq!(registered.spec().name, VOICE_MODEL);
        assert_eq!(registered.spec().context_window, Some(4096));
    }

    #[tokio::test]
    async fn web_backend_uses_registered_account_and_latest_key() {
        let dir = tempfile::tempdir().unwrap();
        let registry = registry(dir.path(), Arc::new(FakeVault::default()));
        assert_eq!(registry.web_backend().unwrap(), "generic");
        registry.register(entry("deepseek"), None).await.unwrap();
        assert_eq!(registry.web_backend().unwrap(), "generic");
        for key in ["first", "rotated"] {
            registry
                .register(entry("deepseek"), Some(Secret::ApiKey(key.into())))
                .await
                .unwrap();
            assert_eq!(registry.web_backend().unwrap(), "deepseek");
            assert_eq!(registry.web_key().await.unwrap(), key);
        }
    }

    #[tokio::test]
    async fn catalog_refresh_does_not_erase_or_disclose_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(FakeVault::default());
        let first = registry(dir.path(), vault.clone());
        first
            .register(
                entry("openrouter"),
                Some(Secret::ApiKey("fake-api-secret".into())),
            )
            .await
            .unwrap();
        let previous = first
            .lookup("openrouter")
            .unwrap()
            .unwrap()
            .account
            .clone()
            .unwrap();
        let info = first.register(entry("openrouter"), None).await.unwrap();
        let metadata = serde_json::to_string(&first.store.providers().unwrap()).unwrap();
        for private in ["fake-api-secret", "untrusted.invalid", "UNRELATED_SECRET"] {
            assert!(!metadata.contains(private));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(dir.path().join("storage/celeste.sqlite3"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o077,
                0
            );
        }
        let reopened = registry(dir.path(), vault.clone());
        assert_eq!(reopened.providers().unwrap(), vec![info]);
        assert_eq!(
            reopened
                .lookup("openrouter")
                .unwrap()
                .unwrap()
                .account
                .as_ref(),
            Some(&previous)
        );
        assert!(vault.get(&previous).unwrap().contains("fake-api-secret"));
        let model = reopened.resolve("openrouter", "z/model:free").unwrap();
        assert_eq!(model.spec().provider, "openrouter");
        assert_eq!(model.spec().name, "z/model:free");
        assert!(reopened.resolve("openrouter", "unknown").is_err());
        vault.delete(&previous).unwrap();
        let Err(error) = model.stream(&CompletionRequest::user("offline")).await else {
            panic!("expected missing keychain error")
        };
        assert!(error.to_string().contains("keychain locked"));
    }

    fn codex_bundle(access: &str, refresh: &str, account: &str) -> String {
        serde_json::json!({
            "access_token": access,
            "refresh_token": refresh,
            "expires_at": 4_000_000_000u64,
            "account_id": account,
        })
        .to_string()
    }

    #[tokio::test]
    async fn codex_bundle_stays_in_keychain_and_credentials_are_replaced_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(FakeVault::default());
        let registry = registry(dir.path(), vault.clone());
        let secret = Secret::parse(
            ProviderId::Codex,
            Some(codex_bundle(
                "sample-access",
                "sample-refresh",
                "sample-account",
            )),
        )
        .unwrap();
        registry.register(entry("codex"), secret).await.unwrap();
        let previous = registry
            .lookup("codex")
            .unwrap()
            .unwrap()
            .account
            .clone()
            .unwrap();
        let metadata = serde_json::to_string(&registry.store.providers().unwrap()).unwrap();
        for value in ["sample-access", "sample-refresh", "sample-account"] {
            assert!(!metadata.contains(value));
            assert!(vault.get(&previous).unwrap().contains(value));
        }
        let db = rusqlite::Connection::open(dir.path().join("storage/celeste.sqlite3")).unwrap();
        db.execute_batch("CREATE TRIGGER fail_write BEFORE UPDATE ON providers BEGIN SELECT RAISE(ABORT, 'test failure'); END;").unwrap();
        assert!(
            registry
                .register(
                    entry("codex"),
                    Secret::parse(
                        ProviderId::Codex,
                        Some(codex_bundle("failed", "failed", "failed")),
                    )
                    .unwrap(),
                )
                .await
                .is_err()
        );
        assert_eq!(vault.0.lock().unwrap().len(), 1);
        assert!(vault.get(&previous).is_ok());
        db.execute_batch("DROP TRIGGER fail_write").unwrap();
        registry
            .register(
                entry("codex"),
                Secret::parse(
                    ProviderId::Codex,
                    Some(codex_bundle("replacement", "replacement", "replacement")),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        assert!(vault.get(&previous).is_err());
        assert_eq!(vault.0.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn codex_resolves_only_registered_models_and_requires_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(FakeVault::default());
        let registry = registry(dir.path(), vault.clone());
        assert!(registry.resolve("codex", "a").is_err());
        registry.register(entry("codex"), None).await.unwrap();
        let model = registry.resolve("codex", "a").unwrap();
        assert_eq!(model.spec().provider, "codex");
        assert_eq!(model.spec().name, "a");
        assert!(registry.resolve("codex", "unknown").is_err());
        let Err(error) = model.stream(&CompletionRequest::user("offline")).await else {
            panic!("expected sign-in error");
        };
        assert!(error.to_string().contains("not signed in"));
        assert!(registry.providers().unwrap()[0].models == ["a"]);
        assert!(Secret::parse(ProviderId::Codex, Some("raw-api-key".into())).is_err());
    }

    #[tokio::test]
    async fn catalog_cannot_supply_an_endpoint_for_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(FakeVault::default());
        let registry = registry(dir.path(), vault.clone());
        let mut unsupported = entry("openrouter");
        unsupported.info.id = "unknown-provider".into();
        for secret in [Some(Secret::ApiKey("fake-api-secret".into())), None] {
            assert!(
                registry
                    .register(unsupported.clone(), secret)
                    .await
                    .is_err()
            );
        }
        assert!(vault.0.lock().unwrap().is_empty());
        assert!(registry.providers().unwrap().is_empty());
        assert!(registry.resolve("unknown-provider", "model").is_err());
        assert_eq!(
            registry
                .resolve("openrouter", "a/model")
                .unwrap()
                .spec()
                .provider,
            "openrouter"
        );
    }

    #[tokio::test]
    async fn concurrent_registrations_both_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path()).unwrap();
        let (first, second) = tokio::join!(
            registry.register(entry("openrouter"), None),
            registry.register(entry("openai"), None),
        );
        let reopened = Registry::new(dir.path()).unwrap();
        assert_eq!(
            reopened.providers().unwrap(),
            vec![second.unwrap(), first.unwrap()]
        );
    }

    #[tokio::test]
    async fn invalid_input_is_rejected_before_fetching() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path()).unwrap();
        for (id, key) in [
            (ProviderId::OpenAi, ""),
            (ProviderId::OpenAi, "line\nbreak"),
            (ProviderId::Codex, "not-a-token-bundle"),
        ] {
            let request = ProviderRegistration {
                id,
                api_key: Some(key.into()),
            };
            assert_eq!(
                registry.add(request).await.unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert!(registry.providers().unwrap().is_empty());
    }
}
