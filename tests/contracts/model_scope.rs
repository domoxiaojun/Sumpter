//! Endpoint model declarations bound routing on both platform adapters.
use super::*;

#[tokio::test]
async fn codex_catalog_places_gpt_63_astra_before_gpt_62_when_template_is_missing() {
    let config: AppConfig = serde_json::from_value(json!({
        "schemaVersion": 7,
        "endpoints": [{
            "id": "cpa",
            "baseURL": "https://cpa.invalid",
            "protocol": "openai-responses",
            "enabled": true,
            "mappings": [
                {"clientPattern": "gpt-6.2-sol"},
                {"clientPattern": "gpt-6.2-astra"},
                {"clientPattern": "gpt-6.3-astra"}
            ]
        }]
    }))
    .unwrap();
    let engine = engine_with(config, FakeTransport::new());
    let (status, body) = call_get(
        &engine,
        loopback(),
        "/v1/models?client_version=0.177.1",
        vec![],
    )
    .await;
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    let models = payload["models"].as_array().unwrap();
    assert_eq!(models.len(), 3);
    assert_eq!(models[0]["slug"], "gpt-6.3-astra");
    assert_eq!(models[0]["priority"], 1);
    assert!(models[1..].iter().all(|model| {
        model["slug"]
            .as_str()
            .is_some_and(|slug| slug.starts_with("gpt-6.2-"))
    }));
}

#[tokio::test]
async fn model_scope_reload_revokes_sticky_and_failover_candidates() {
    for selection in [json!(null), json!(["gpt-6-astra"])] {
        let dir = temp_config_dir("model-scope");
        let fake = FakeTransport::new();
        let mut config = two_endpoint_config();
        config.schema_version = 7;
        config.retry.max_500_retries = 0;
        config.retry.max_deferred_rounds = 1;
        for endpoint in &mut config.endpoints {
            endpoint.protocol = EndpointProtocolMode::Auto;
            endpoint.sticky_group = Some(endpoint.id.clone());
            endpoint.mappings[0].client_pattern = "gpt-6-astra".into();
        }
        config.model_groups = serde_json::from_value(json!([{
            "id":"default", "models":["gpt-6-astra","claude-fable-5-1"], "bindings":[
                {"endpointID":"a","models":selection},
                {"endpointID":"b","models":null}
            ]
        }]))
        .unwrap();
        let engine = engine_with_dir(config.clone(), dir.clone(), fake.clone());
        let session = stable_session("model-scope");
        fake.push("a.example.com", sse_ok(&["data: {}\n\n"]));
        assert_eq!(
            call(
                &engine,
                loopback(),
                "/v1/responses",
                session_header(&session),
                Bytes::from(
                    serde_json::to_vec(
                        &json!({"model":"gpt-6-astra","input":"hello","stream":true})
                    )
                    .unwrap()
                )
            )
            .await
            .0,
            200
        );
        assert_eq!(fake.requests()[0].host, "a.example.com");

        // Retain both the binding and old session affinity while removing
        // astra from a. New requests must use only b after config reload.
        config.endpoints[0].mappings[0].client_pattern = "claude-fable-5-1".into();
        let _ = dir.save_config(&config).unwrap();
        engine.reload_config().await.unwrap();
        fake.push(
            "b.example.com",
            Outcome::Status {
                status: 503,
                headers: vec![],
                chunks: vec![],
            },
        );
        let status = call(
            &engine,
            loopback(),
            "/v1/responses",
            session_header(&session),
            Bytes::from(
                serde_json::to_vec(&json!({"model":"gpt-6-astra","input":"hello","stream":true}))
                    .unwrap(),
            ),
        )
        .await
        .0;
        assert_eq!(status, 503);
        assert_eq!(
            fake.requests()
                .iter()
                .map(|r| r.host.as_str())
                .collect::<Vec<_>>(),
            ["a.example.com", "b.example.com"]
        );
        drop(engine);
        let _ = std::fs::remove_dir_all(dir.root);
    }
}
