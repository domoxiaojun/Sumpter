//! Data-plane and configuration regression contract, run by both adapters.
use super::*;
use sumpter_engine::model_catalog::{
    CatalogApplyOutcome, ProviderCatalogSnapshot, endpoint_fingerprint,
};

fn snapshot(endpoint: &Endpoint) -> ProviderCatalogSnapshot {
    ProviderCatalogSnapshot {
        endpoint_id: endpoint.id.clone(),
        endpoint_fingerprint: endpoint_fingerprint(endpoint),
        models: vec!["synthetic-model".into()],
        source: "synthetic-provider".into(),
        attempted_at: "1".into(),
        updated_at: "1".into(),
        error: None,
        route_capabilities: Default::default(),
    }
}

#[tokio::test]
async fn route_capability_snapshots_are_isolated_and_invalidated_by_endpoint_changes() {
    use sumpter_engine::model_catalog::RouteCapabilities;
    let mut config = two_endpoint_config();
    config.endpoints.truncate(1);
    config.endpoints[0].protocol = EndpointProtocolMode::OpenAIResponses;
    config.endpoints[0].mappings[0].client_pattern = "claude-opus-5".into();
    let config = config.normalized();
    let engine = engine_with(config.clone(), FakeTransport::new());
    let mut discovery = snapshot(&config.endpoints[0]);
    let mapping = config.endpoints[0].mapping_for("claude-opus-5").unwrap();
    discovery.route_capabilities.insert(
        mapping.upstream_model_for("claude-opus-5"),
        RouteCapabilities {
            supports_search_tool: Some(true),
            supports_web_search: Some(true),
            prefer_websockets: Some(true),
            service_tiers: Some(vec![]),
            ..Default::default()
        },
    );
    engine
        .apply_provider_catalog_snapshot(&discovery)
        .await
        .unwrap();
    let render = |engine: Engine| async move {
        let response = engine
            .handle_request(
                loopback(),
                "GET",
                "/v1/models?client_version=cpa",
                vec![],
                Bytes::new(),
            )
            .await;
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["slug"] == "claude-opus-5")
            .unwrap()
            .clone()
    };
    assert_eq!(render(engine.clone()).await["supports_search_tool"], true);
    let isolated = engine_with(config.clone(), FakeTransport::new());
    assert_eq!(render(isolated).await["supports_search_tool"], false);
    let mut failed = discovery.clone();
    failed.error = Some("synthetic discovery failure".into());
    engine
        .apply_provider_catalog_snapshot(&failed)
        .await
        .unwrap();
    assert_eq!(render(engine.clone()).await["supports_search_tool"], false);
    engine
        .apply_provider_catalog_snapshot(&discovery)
        .await
        .unwrap();
    assert_eq!(render(engine.clone()).await["supports_search_tool"], true);
    let mut changed = config.clone();
    changed.endpoints[0].api_key = "rotated-synthetic".into();
    engine.replace_config(changed);
    assert_eq!(render(engine.clone()).await["supports_search_tool"], false);
    assert_eq!(
        engine
            .apply_provider_catalog_snapshot(&discovery)
            .await
            .unwrap(),
        CatalogApplyOutcome::Stale
    );
    assert_eq!(
        render(engine.clone()).await["cpa_capabilities"]["web_search"],
        false
    );
}

#[tokio::test]
async fn stale_catalog_results_do_not_touch_memory_or_disk() {
    let dir = temp_config_dir("stale-catalog");
    let mut base = two_endpoint_config();
    base.schema_version = 7;
    let original = snapshot(&base.endpoints[0]);
    let engine = engine_with_dir(base.clone(), dir.clone(), FakeTransport::new());
    for field in 0..7 {
        let mut changed = base.clone();
        match field {
            0 => changed.endpoints[0].base_url = "https://edited.invalid".into(),
            1 => changed.endpoints[0].api_key = "synthetic-new-key".into(),
            2 => changed.endpoints[0].resolve_ip = "127.0.0.2".into(),
            3 => changed.endpoints[0].protocol = EndpointProtocolMode::Auto,
            4 => changed.endpoints[0].enabled = false,
            5 => {
                changed.endpoints.remove(0);
            }
            _ => changed.endpoints[0].id = "replacement".into(),
        }
        {
            let _guard = engine.config_transaction().await;
            let _ = dir.save_config(&changed).unwrap();
            engine.replace_config(changed.clone());
        }
        let bytes = std::fs::read(dir.config_path()).unwrap();
        assert_eq!(
            engine
                .apply_provider_catalog_snapshot(&original)
                .await
                .unwrap(),
            CatalogApplyOutcome::Stale
        );
        assert_eq!(*engine.config(), changed);
        assert_eq!(std::fs::read(dir.config_path()).unwrap(), bytes);
    }
    drop(engine);
    std::fs::remove_dir_all(dir.root).unwrap();
}

#[tokio::test]
async fn concurrent_catalog_results_merge_and_failures_keep_last_success() {
    let dir = temp_config_dir("catalog-merge");
    let mut config = two_endpoint_config();
    config.schema_version = 7;
    let first = snapshot(&config.endpoints[0]);
    let second = snapshot(&config.endpoints[1]);
    let engine = engine_with_dir(config, dir.clone(), FakeTransport::new());
    let (a, b) = tokio::join!(
        engine.apply_provider_catalog_snapshot(&first),
        engine.apply_provider_catalog_snapshot(&second)
    );
    assert_eq!(a.unwrap(), CatalogApplyOutcome::Applied);
    assert_eq!(b.unwrap(), CatalogApplyOutcome::Applied);
    assert!(
        engine
            .config()
            .endpoints
            .iter()
            .all(|e| e.catalog.as_ref().unwrap().models == first.models)
    );
    let mut failed = first.clone();
    failed.attempted_at = "2".into();
    failed.error = Some("synthetic timeout".into());
    failed.models.clear();
    assert_eq!(
        engine
            .apply_provider_catalog_snapshot(&failed)
            .await
            .unwrap(),
        CatalogApplyOutcome::Applied
    );
    let current = engine.config();
    let catalog = current.endpoints[0].catalog.as_ref().unwrap();
    assert_eq!(catalog.models, first.models);
    assert_eq!(catalog.updated_at, "1");
    assert_eq!(catalog.attempted_at, "2");
    assert_eq!(dir.load_config().unwrap(), *current);
    drop(engine);
    std::fs::remove_dir_all(dir.root).unwrap();
}

#[tokio::test]
async fn connection_nominated_headers_stay_on_their_hop() {
    let fake = FakeTransport::new();
    let mut config = two_endpoint_config();
    config.endpoints[0].protocol = EndpointProtocolMode::Auto;
    fake.push(
        "a.example.com",
        Outcome::Status {
            status: 200,
            headers: vec![
                ("content-type".into(), "application/json".into()),
                ("Connection".into(), " X-Hop-Secret, ,bad token".into()),
                ("X-Hop-Secret".into(), "synthetic-response-secret".into()),
                ("x-public".into(), "kept".into()),
            ],
            chunks: vec![br#"{"id":"resp_test","status":"completed","output":[]}"#.to_vec()],
        },
    );
    let engine = engine_with(config, fake.clone());
    let response = engine
        .handle_request(
            loopback(),
            "POST",
            "/v1/responses",
            vec![
                ("content-type".into(), "application/json".into()),
                ("Connection".into(), "x-hop-secret, ,bad token".into()),
                ("connection".into(), "X-Other".into()),
                ("X-Hop-Secret".into(), "synthetic-request-secret".into()),
                ("x-other".into(), "private".into()),
                ("x-public".into(), "one".into()),
                ("x-public".into(), "two".into()),
            ],
            Body::from(r#"{"model":"claude-opus-5","input":"hello","stream":false}"#),
        )
        .await;
    assert_eq!(response.status(), 200);
    assert!(!response.headers().contains_key("x-hop-secret"));
    assert!(!response.headers().contains_key("connection"));
    assert_eq!(response.headers()["x-public"], "kept");
    let _ = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let requests = fake.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        !requests[0]
            .headers
            .iter()
            .any(|(name, _)| ["x-hop-secret", "x-other", "connection"].contains(&name.as_str()))
    );
    assert_eq!(
        requests[0]
            .headers
            .iter()
            .filter(|(name, _)| name == "x-public")
            .count(),
        1
    );
}

#[tokio::test]
async fn catalog_cached_parameters_survive_restart_but_never_cross_credentials() {
    use sumpter_engine::model_catalog::{ModelCatalogScheduler, RouteCapabilities};
    let dir = temp_config_dir("catalog-parameters");
    let mut config = two_endpoint_config();
    config.endpoints.truncate(1);
    config.schema_version = 7;
    let ep = &mut config.endpoints[0];
    ep.mappings.truncate(1);
    ep.mappings[0].client_pattern = "test-alias".into();
    ep.mappings[0].upstream_model = "test-upstream".into();
    let mut discovery = snapshot(ep);
    discovery.models = vec!["test-upstream".into()];
    let mut caps = RouteCapabilities::default();
    caps.parameters.context_window = Some(987654);
    discovery
        .route_capabilities
        .insert("test-upstream".into(), caps);
    let engine = engine_with_dir(config.clone(), dir.clone(), FakeTransport::new());
    engine
        .apply_provider_catalog_snapshot(&discovery)
        .await
        .unwrap();
    discovery.error = Some("unavailable".into());
    engine
        .apply_provider_catalog_snapshot(&discovery)
        .await
        .unwrap();
    let restored = engine_with_dir(config.clone(), dir.clone(), FakeTransport::new());
    let _ = ModelCatalogScheduler::new(restored.shared().clone());
    assert_eq!(
        restored.shared().catalog_details()[0]["parameters"]["contextWindow"],
        987654
    );
    config.endpoints[0].api_key = "rotated-synthetic".into();
    restored.replace_config(config);
    assert_ne!(
        restored.shared().catalog_details()[0]["parameters"]["contextWindow"],
        987654
    );
    std::fs::remove_dir_all(dir.root).unwrap();
}

#[tokio::test]
async fn catalog_model_specs_are_distinct_from_codex_windows_on_both_adapters() {
    use sumpter_engine::model_catalog::{ModelCatalogScheduler, RouteCapabilities};
    let dir = temp_config_dir("catalog-source-precedence");
    let cfg:AppConfig=serde_json::from_value(json!({"schemaVersion":7,"endpoints":[{
        "id":"a","name":"test","protocol":"openai-responses","enabled":true,"baseURL":"https://example.invalid",
        "mappings":[{"clientPattern":"spec-alias","upstreamModel":"gpt-6.1-sol"}]
    }]})).unwrap();
    let _=dir.save_model_catalog("models_dev.json",&serde_json::to_vec(&json!({
        "gpt-6.1-sol":{"totalContext":1050000,"maxInputTokens":922000,"serviceTiers":["priority","ultrafast"],"reasoning":true,
        "parameters":{"maxOutputTokens":128000,"reasoningLevels":["low","medium","high","future"],"inputModalities":["text","image","pdf"],"outputModalities":["text"]}}
    })).unwrap()).unwrap();
    let fake = FakeTransport::new();
    let mut discovery = snapshot(&cfg.endpoints[0]);
    let mut caps = RouteCapabilities::default();
    caps.parameters.context_window = Some(272000);
    caps.parameters.max_context_window = Some(872000);
    caps.parameters.max_output_tokens = Some(64000);
    caps.service_tiers = Some(vec!["priority".into()]);
    discovery
        .route_capabilities
        .insert("gpt-6.1-sol".into(), caps);
    let engine = engine_with_dir(cfg, dir.clone(), fake.clone());
    let _scheduler = ModelCatalogScheduler::new(engine.shared().clone());
    engine.shared().publish_endpoint_capabilities(&discovery);
    let (status, bytes) = call_get(&engine, loopback(), "/v1/models", vec![]).await;
    assert_eq!(status, 200);
    let rows: Value = serde_json::from_slice(&bytes).unwrap();
    let model = &rows["data"][0];
    assert_eq!(model["context_length"], 1050000);
    assert_eq!(model["max_input_tokens"], 922000);
    assert_eq!(model["max_output_tokens"], 64000);
    assert_eq!(model["input_modalities"], json!(["text", "image", "pdf"]));
    let (status, bytes) = call_get(
        &engine,
        loopback(),
        "/v1/models?client_version=0.177.1",
        vec![],
    )
    .await;
    assert_eq!(status, 200);
    let rows: Value = serde_json::from_slice(&bytes).unwrap();
    let model = &rows["models"][0];
    assert_eq!(model["slug"], "spec-alias");
    assert_eq!(model["context_window"], 500000);
    assert_eq!(model["max_context_window"], 872000);
    assert_eq!(model["max_tokens"], 64000);
    assert_eq!(
        model["additional_speed_tiers"],
        json!(["fast", "ultrafast"])
    );
    assert!(model["default_service_tier"].is_null());
    assert_eq!(model["input_modalities"], json!(["text", "image"]));
    for level in ["future", "ultra"] {
        assert!(
            model["supported_reasoning_levels"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["effort"] == level)
        );
    }
    let details = engine.shared().catalog_details();
    assert_eq!(details[0]["sources"]["contextWindow"], "Codex 模板");
    assert_eq!(details[0]["reference"]["spec"]["maxInputTokens"], 922000);
    let caps = discovery.route_capabilities.get_mut("gpt-6.1-sol").unwrap();
    caps.parameters.reasoning_levels = Some(vec!["none".into()]);
    caps.parameters.input_modalities = Some(vec!["text".into()]);
    caps.parameters.max_output_tokens = None;
    caps.service_tiers = Some(vec![]);
    engine.shared().publish_endpoint_capabilities(&discovery);
    let details = engine.shared().catalog_details();
    assert_eq!(details[0]["effectiveEfforts"], json!(["none"]));
    assert_eq!(details[0]["effectiveTiers"], json!([]));
    assert_eq!(details[0]["parameters"]["inputModalities"], json!(["text"]));
    assert_eq!(details[0]["parameters"]["maxOutputTokens"], 128000);
    assert!(fake.requests().is_empty());
    std::fs::remove_dir_all(dir.root).unwrap();
}
