use celeste_core::{CompletionRequest, Reasoning, Sampling};
use celeste_providers::{ProviderId, catalog};

#[test]
fn registered_protocols_can_read_real_catalog_metadata() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../models.ron");
    let catalog: serde_json::Value = ron::de::from_bytes(&std::fs::read(path).unwrap()).unwrap();
    // The live models.dev API still returns JSON.
    let fixture = serde_json::to_vec(&catalog).unwrap();
    for id in ProviderId::ALL {
        let service = id.implementation();
        assert_eq!(service.id(), id);
        let models = catalog::parse(service.defaults().catalog, &fixture).unwrap();
        assert!(
            models[service.defaults().model].suitable_for_agent(),
            "{id:?}"
        );
        assert!(models.values().any(|m| m.suitable_for_agent()), "{id:?}");
        for (name, info) in models.iter().filter(|(_, m)| m.suitable_for_agent()) {
            let model = service.capabilities(name, info);
            assert!(model.tools && model.reasoning == Some(true));
            let req = CompletionRequest::user("hello").with_reasoning(Reasoning::High);
            let wire = service.request(&model, &req).unwrap();
            assert_eq!(wire.body["model"], *name);
            assert_eq!(wire.body["stream"], true);
        }
    }
}

#[test]
fn disabled_features_are_not_sent_even_with_explicit_sampling_preferences() {
    let info = serde_json::from_value(serde_json::json!({
        "temperature":false,"reasoning":false,"tool_call":false,
        "limit":{"context":10000,"output":50}
    }))
    .unwrap();
    let request = CompletionRequest::user("hi")
        .with_reasoning(Reasoning::High)
        .with_sampling(Sampling {
            temperature: Some(0.2),
            max_tokens: Some(500),
            ..Default::default()
        });
    for id in ProviderId::ALL {
        let service = id.implementation();
        let spec = service.capabilities("test", &info);
        assert!(!spec.tools);
        assert_eq!(spec.context_window, Some(10000));
        let body = service.request(&spec, &request).unwrap().body;
        for key in ["temperature", "thinking", "reasoning", "reasoning_effort"] {
            assert!(body.get(key).is_none(), "{id:?}: {key}");
        }
        if id != ProviderId::Codex {
            assert_eq!(
                body.get("max_tokens")
                    .or(body.get("max_output_tokens"))
                    .unwrap(),
                50
            );
        }
    }
}
