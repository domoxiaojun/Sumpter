//! catalog regression tests.

use axum::http::StatusCode;
use serde_json::{Value, json};
use sumpter_core::config::AppConfig;

use crate::engine::catalog::{local_models_json, supports_extended_reasoning_levels};
use crate::model_catalog::{aggregate_metadata, parse_provider_metadata};

#[test]
fn codex_model_reasoning_levels_follow_client_version() {
    assert!(!supports_extended_reasoning_levels("0.143.9"));
    assert!(supports_extended_reasoning_levels("0.144.0"));
    assert!(supports_extended_reasoning_levels("v0.149.1"));
    assert!(!supports_extended_reasoning_levels(""));
    assert!(supports_extended_reasoning_levels("latest"));
    assert!(!supports_extended_reasoning_levels("0"));
}

#[test]
fn route_capability_ledger_uses_effective_routes_and_never_template_guesses() {
    use crate::engine::catalog::local_models_json_with_capabilities;
    use crate::model_catalog::{EndpointCapabilities, RouteCapabilities, endpoint_fingerprint};
    let mut config: AppConfig = serde_json::from_value(json!({"schemaVersion":7, "endpoints":[
        {"id":"codex","name":"Codex","baseURL":"https://codex.invalid","protocol":"openai-responses","enabled":true,
         "mappings":[{"clientPattern":"public", "upstreamModel":"gpt-6.1-sol"}]},
        {"id":"compatible","name":"Compatible","baseURL":"https://compat.invalid","protocol":"openai-responses","enabled":true,
         "mappings":[{"clientPattern":"public", "upstreamModel":"gpt-6.1-sol"}]}
    ]})).unwrap();
    config = config.normalized();
    let mut ledger = EndpointCapabilities::new();
    let caps = RouteCapabilities {
        supports_search_tool: Some(true),
        supports_web_search: Some(false),
        prefer_websockets: Some(true),
        service_tiers: Some(vec!["priority".into()]),
        ..Default::default()
    };
    let render = |config: &AppConfig, ledger: &EndpointCapabilities, version: &str| {
        local_models_json_with_capabilities(
            config,
            "/v1/models",
            Some(&format!("client_version={version}")),
            &[],
            ledger,
        )
        .unwrap()["models"][0]
            .clone()
    };
    ledger.insert(
        "codex".into(),
        (
            endpoint_fingerprint(&config.endpoints[0]),
            [("gpt-6.1-sol".into(), caps.clone())].into(),
        ),
    );
    let unknown = render(&config, &ledger, "cpa");
    assert_eq!(unknown["supports_search_tool"], false);
    assert_eq!(unknown["prefer_websockets"], false);
    assert_eq!(unknown["service_tiers"], json!([]));
    assert_eq!(unknown["additional_speed_tiers"], json!([]));
    ledger.insert(
        "compatible".into(),
        (
            endpoint_fingerprint(&config.endpoints[1]),
            [("gpt-6.1-sol".into(), caps.clone())].into(),
        ),
    );
    let known = render(&config, &ledger, "cpa");
    assert_eq!(known["supports_search_tool"], true);
    assert_eq!(known["prefer_websockets"], false);
    assert_eq!(known["cpa_capabilities"]["web_search"], false);
    assert_eq!(known["service_tiers"][0]["id"], "priority");
    assert_eq!(known["additional_speed_tiers"], json!(["fast"]));
    assert!(
        render(&config, &ledger, "0.163.0")
            .get("cpa_capabilities")
            .is_none()
    );
    for (_, models) in ledger.values_mut() {
        let caps = models.get_mut("gpt-6.1-sol").unwrap();
        caps.supports_search_tool = Some(false);
        caps.supports_web_search = Some(true);
    }
    let web = render(&config, &ledger, "cpa");
    assert_eq!(web["supports_search_tool"], false);
    assert_eq!(web["cpa_capabilities"]["web_search"], true);
    // A translated endpoint is not a failover candidate while a native one
    // exists. A disabled endpoint likewise cannot dilute the native claims.
    let mut translated = config.clone();
    translated.endpoints[1].protocol = sumpter_core::config::EndpointProtocolMode::Anthropic;
    assert_eq!(
        render(&translated, &ledger, "cpa")["cpa_capabilities"]["web_search"],
        true
    );
    translated.endpoints[0].enabled = false;
    assert_eq!(
        render(&translated, &ledger, "cpa")["cpa_capabilities"]["web_search"],
        false
    );
    let mut single = config.clone();
    single.endpoints.truncate(1);
    // Explicitly discovered service tiers also work for custom models without
    // a matching official template.
    single.endpoints[0].mappings[0].upstream_model = "synthetic-custom".into();
    ledger
        .get_mut("codex")
        .unwrap()
        .1
        .insert("synthetic-custom".into(), caps);
    let custom = render(&single, &ledger, "0.171.0");
    assert_eq!(custom["service_tiers"][0]["id"], "priority");
    assert_eq!(custom["service_tiers"][0]["name"], "Fast");
    assert_eq!(custom["additional_speed_tiers"], json!(["fast"]));
    for (protocol, supported) in [
        (sumpter_core::config::EndpointProtocolMode::Auto, true),
        (
            sumpter_core::config::EndpointProtocolMode::OpenAIResponses,
            true,
        ),
        (sumpter_core::config::EndpointProtocolMode::OpenAI, false),
    ] {
        single.endpoints[0].protocol = protocol;
        ledger.get_mut("codex").unwrap().0 = endpoint_fingerprint(&single.endpoints[0]);
        assert_eq!(
            render(&single, &ledger, "cpa")["supports_search_tool"],
            supported
        );
    }
    config.endpoints[1].api_key = "rotated-synthetic".into();
    assert_eq!(
        render(&config, &ledger, "cpa")["cpa_capabilities"]["web_search"],
        false
    );
    let ordinary =
        local_models_json_with_capabilities(&config, "/v1/models", None, &[], &ledger).unwrap();
    assert_eq!(ordinary["data"].as_array().unwrap().len(), 1);
    assert!(ordinary["data"][0].get("cpa_capabilities").is_none());
    assert!(ordinary["data"][0].get("supports_search_tool").is_none());
}

fn catalog_config() -> AppConfig {
    let _ = crate::model_catalog::replace_provider_metadata(&json!({
        "openai": [
            {"id":"gpt-5.6-sol","context_length":272000,"max_context_window":872000,"thinking":{"levels":["low","medium","high","xhigh","max","ultra"]},"supportedInputModalities":["text"],"native_capabilities":{"web_search":true}},
            {"id":"gpt-4o","context_length":128000,"max_context_window":128000,"thinking":{"levels":["low","medium","high","xhigh"]},"supportedInputModalities":["text"]}
        ]
    }));
    AppConfig::from_json(
        r#"{
              "schemaVersion": 6,
              "listener": {"host":"127.0.0.1","port":0},
              "endpoints": [{
                "id": "cpa",
                "name": "CPA",
                "baseURL": "https://cpa.example.invalid",
                  "apiKey": "sk",
                  "protocol": "openai",
                  "enabled": true,
                  "catalog": {
                    "models": ["gpt-4o", "gpt-5.6-sol", "gpt-image-2", "gpt-ignored-other"]
                  },
                  "mappings": [
                  {"clientPattern": "gpt-5.6-sol", "upstreamModel": "gpt-5.6-sol"},
                  {"clientPattern": "gpt-4o", "upstreamModel": "gpt-4o"},
                  {"clientPattern": "*", "upstreamModel": "star"},
                  {"clientPattern": "gpt-image-2", "upstreamModel": "gpt-image-2"}
                ]
              }]
            }"#,
    )
    .expect("catalog fixture")
    .normalized()
}

#[test]
fn codex_catalog_resolves_upstream_templates_without_expanding_authorized_models() {
    let mut config: AppConfig = serde_json::from_value(json!({
        "schemaVersion": 7,
        "endpoints": [{
            "id": "cpa", "name": "CPA", "baseURL": "https://cpa.invalid",
            "protocol": "openai", "enabled": true,
            "catalog": {"models": ["gpt-6.1-sol", "gpt-6-astra"]},
            "mappings": [
                {"clientPattern": "coding-alias", "upstreamModel": "codex/gpt-6.1-sol"},
                {"clientPattern": "gpt-6-astra", "upstreamModel": "gpt-6-astra"}
            ]
        }],
        "modelGroups": [{
            "id": "allowed", "name": "Allowed", "enabled": true, "priority": 0,
            "models": ["coding-alias"],
            "bindings": [{"endpointID": "cpa", "enabled": true, "priority": 0}]
        }]
    }))
    .unwrap();
    let ordinary = local_models_json(&config, "/v1/models", None, &[]).unwrap();
    assert_eq!(ordinary["data"].as_array().unwrap().len(), 1);
    assert_eq!(ordinary["data"][0]["id"], "coding-alias");
    for path in ["/v1/models", "/backend-api/codex/models"] {
        let body = local_models_json(&config, path, Some("client_version=0.156.1"), &[]).unwrap();
        let models = body["models"].as_array().unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["slug"], "coding-alias");
        assert_eq!(models[0]["context_window"], 500000);
        assert_eq!(models[0]["max_context_window"], 872000);
        assert_eq!(models[0]["prefer_websockets"], false);
        assert!(
            serde_json::to_vec(&body).unwrap().len()
                <= crate::model_catalog::MAX_CODEX_CATALOG_BYTES
        );
    }

    // A second authorized route must constrain the catalog even though the
    // first route resolves to an official template.
    let mut second = config.endpoints[0].clone();
    second.id = "limited".into();
    second.mappings[0].upstream_model = "unknown-catalog-regression".into();
    config.endpoints.push(second);
    let groups = config.model_groups.as_mut().unwrap();
    let mut binding = groups[0].bindings[0].clone();
    binding.endpoint_id = "limited".into();
    groups[0].bindings.push(binding);
    let body =
        local_models_json(&config, "/v1/models", Some("client_version=0.156.1"), &[]).unwrap();
    assert_eq!(body["models"].as_array().unwrap().len(), 1);
    assert_eq!(body["models"][0]["context_window"], 128000);
    assert_eq!(body["models"][0]["max_context_window"], 128000);
    assert_eq!(body["models"][0]["prefer_websockets"], false);
}

#[test]
fn codex_catalog_keeps_dynamic_gemini_within_enabled_model_groups() {
    let config: AppConfig = serde_json::from_value(json!({
        "schemaVersion":7,
        "endpoints":[{"id":"cpa","name":"CPA","baseURL":"https://cpa.invalid","protocol":"openai","enabled":true,
            "catalog":{"models":["gemini-dynamic-review","gemini-excluded"]},
            "mappings":[{"clientPattern":"gemini-*","upstreamModel":""}]}],
        "modelGroups":[{"id":"allowed","name":"allowed","enabled":true,"priority":0,
            "models":["gemini-dynamic-review"],"bindings":[{"endpointID":"cpa","enabled":true,"priority":0}]}]
    })).unwrap();
    for version in ["0.143.9", "0.149.1"] {
        let body = local_models_json(
            &config,
            "/v1/models",
            Some(&format!("client_version={version}")),
            &[],
        )
        .unwrap();
        let models = body["models"].as_array().unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["slug"], "gemini-dynamic-review");
        assert_eq!(models[0]["visibility"], "list");
        assert_eq!(models[0]["prefer_websockets"], false);
    }
    let mut disabled = config;
    disabled.endpoints[0].enabled = false;
    let body =
        local_models_json(&disabled, "/v1/models", Some("client_version=0.149.1"), &[]).unwrap();
    assert!(body["models"].as_array().unwrap().is_empty());
}

#[test]
fn codex_catalog_uses_common_metadata_across_upstream_routes() {
    let index = parse_provider_metadata(&json!({
        "provider-a": [{
            "id": "provider-a/shared-metadata",
            "context_length": 256000,
            "max_context_window": 256000,
            "max_completion_tokens": 64000,
            "thinking": {"levels": ["low", "high"]},
            "supportedInputModalities": ["text", "image"],
            "native_capabilities": {"web_search": true}
        }],
        "provider-b": [{
            "id": "provider-b/shared-metadata",
            "context_length": 128000,
            "max_context_window": 128000,
            "max_completion_tokens": 32000,
            "thinking": {"levels": ["low"]},
            "supportedInputModalities": ["text"],
            "native_capabilities": {"web_search": false}
        }]
    }))
    .expect("metadata index");
    let first = index.lookup("provider-a/shared-metadata").unwrap().clone();
    let second = index.lookup("provider-b/shared-metadata").unwrap().clone();
    let model = aggregate_metadata("shared-metadata", [first, second]);
    assert_eq!(model.context_window, Some(128000));
    assert_eq!(model.max_context_window, Some(128000));
    assert_eq!(model.max_output_tokens, Some(32000));
    assert_eq!(model.input_modalities, Some(vec!["text".into()]));
    assert_eq!(model.supports_search_tool, Some(false));
    assert_eq!(model.reasoning_levels, Some(vec!["low".into()]));
}

#[test]
fn local_models_catalog_uses_openai_list_shape() {
    let json = local_models_json(&catalog_config(), "/v1/models", None, &[]).expect("catalog");
    assert_eq!(json["object"], "list");
    let ids: Vec<&str> = json["data"]
        .as_array()
        .expect("data")
        .iter()
        .filter_map(|model| model["id"].as_str())
        .collect();
    assert_eq!(
        ids,
        vec!["gpt-4o", "gpt-5.6-sol", "gpt-ignored-other", "gpt-image-2"]
    );
    assert!(json["data"][0].get("endpointIDs").is_none());
    assert_eq!(json["data"][0]["capabilities"], json!(["text"]));
    assert_eq!(json["data"][0]["owned_by"], "sumpter");
}

#[test]
fn endpoint_live_capability_does_not_fabricate_model_rows() {
    let config: AppConfig = serde_json::from_value(json!({
        "schemaVersion": 7,
        "endpoints": [{
            "id": "cpa",
            "name": "CPA",
            "baseURL": "https://cpa.invalid",
            "protocol": "openai",
            "enabled": true,
            "capabilities": ["live"],
            "mappings": []
        }],
        "modelGroups": [{
            "id": "default",
            "name": "default",
            "enabled": true,
            "priority": 0,
            "models": [],
            "bindings": [{"endpointID": "cpa", "enabled": true, "priority": 0, "models": []}]
        }]
    }))
    .unwrap();

    let body = local_models_json(&config, "/v1/models", None, &[]).unwrap();
    assert!(body["data"].as_array().unwrap().is_empty());
}

#[test]
fn local_models_catalog_uses_codex_client_version_shape() {
    let json = local_models_json(
        &catalog_config(),
        "/v1/models",
        Some("client_version=0.149.1"),
        &[],
    )
    .expect("catalog");
    assert!(json.get("data").is_none());
    let models = json["models"].as_array().expect("models");
    let chat = models
        .iter()
        .find(|model| model["slug"] == "gpt-5.6-sol")
        .expect("chat model");
    assert_eq!(chat["display_name"], "GPT-5.6-Sol");
    assert_eq!(chat["default_reasoning_level"], "low");
    assert_eq!(chat["shell_type"], "shell_command");
    assert!(
        chat["base_instructions"]
            .as_str()
            .is_some_and(|value| value.contains("Codex"))
    );
    assert_eq!(chat["truncation_policy"]["mode"], "tokens");
    let gpt4o = models
        .iter()
        .find(|model| model["slug"] == "gpt-4o")
        .expect("gpt-4o stays a chat model");
    assert_eq!(gpt4o["slug"], "gpt-4o");
    assert_eq!(gpt4o["display_name"], "gpt-4o");
    assert_ne!(
        gpt4o.get("visibility").and_then(Value::as_str),
        Some("hide")
    );
    assert_eq!(gpt4o["shell_type"], "shell_command");
    assert!(
        gpt4o
            .get("base_instructions")
            .and_then(Value::as_str)
            .is_some()
    );
    assert!(
        gpt4o["priority"].as_i64().unwrap_or_default()
            > chat["priority"].as_i64().unwrap_or_default()
    );
    let efforts: Vec<&str> = chat["supported_reasoning_levels"]
        .as_array()
        .expect("levels")
        .iter()
        .filter_map(|level| level["effort"].as_str())
        .collect();
    assert!(efforts.contains(&"xhigh"));
    assert!(efforts.contains(&"max"));
    let image = models
        .iter()
        .find(|model| model["slug"] == "gpt-image-2")
        .expect("image model");
    assert_eq!(image["visibility"], "hide");
    assert_eq!(image["supported_in_api"], false);
    assert_eq!(image["slug"], "gpt-image-2");
    assert!(
        image
            .get("base_instructions")
            .and_then(Value::as_str)
            .is_some()
    );
    assert!(models.iter().all(|model| model["slug"] != "*"));
}

#[test]
fn local_models_catalog_hides_extended_reasoning_for_old_codex() {
    let json = local_models_json(
        &catalog_config(),
        "/v1/models",
        Some("client_version=0.143.9"),
        &[],
    )
    .expect("catalog");
    let chat = json["models"]
        .as_array()
        .expect("models")
        .iter()
        .find(|model| model["slug"] == "gpt-5.6-sol")
        .expect("chat model");
    let efforts: Vec<&str> = chat["supported_reasoning_levels"]
        .as_array()
        .expect("levels")
        .iter()
        .filter_map(|level| level["effort"].as_str())
        .collect();
    assert!(efforts.contains(&"xhigh"));
    assert!(!efforts.contains(&"max"));
    assert!(!efforts.contains(&"ultra"));
}

#[test]
fn local_models_catalog_lookup_and_unknown_id() {
    let found = local_models_json(&catalog_config(), "/v1/models/gpt-5.6-sol", None, &[])
        .expect("known model");
    assert_eq!(found["id"], "gpt-5.6-sol");
    assert_eq!(
        local_models_json(&catalog_config(), "/v1/models/not-a-model", None, &[]).unwrap_err(),
        StatusCode::NOT_FOUND
    );
    let cursor = local_models_json(&catalog_config(), "/v1/models", Some("cursor=next"), &[])
        .expect("cursor stays local");
    assert_eq!(cursor["object"], "list");
    let grok = local_models_json(
        &catalog_config(),
        "/v1/models",
        None,
        &[("user-agent".into(), "grok-shell/1.0".into())],
    )
    .expect("grok catalog");
    assert_eq!(grok["data"][0]["api_backend"], "responses");
    let claude = local_models_json(
        &catalog_config(),
        "/v1/models",
        None,
        &[("anthropic-version".into(), "2023-06-01".into())],
    )
    .expect("anthropic catalog");
    assert_eq!(claude["has_more"], false);
    assert!(claude["data"].as_array().is_some());
    let decoded = local_models_json(
        &catalog_config(),
        "/v1/models",
        Some("client_version=0.149.1"),
        &[],
    )
    .expect("plain version");
    let encoded = local_models_json(
        &catalog_config(),
        "/v1/models",
        Some("client_version=0%2E149%2E1"),
        &[],
    )
    .expect("encoded version");
    let decoded_sol = decoded["models"]
        .as_array()
        .expect("decoded models")
        .iter()
        .find(|model| model["slug"] == "gpt-5.6-sol")
        .expect("sol");
    let encoded_sol = encoded["models"]
        .as_array()
        .expect("encoded models")
        .iter()
        .find(|model| model["slug"] == "gpt-5.6-sol")
        .expect("sol");
    assert_eq!(decoded_sol["default_reasoning_level"], "low");
    assert_eq!(encoded_sol["default_reasoning_level"], "low");
}

#[test]
fn local_models_catalog_resolves_each_capability_independently() {
    let config: AppConfig = serde_json::from_value::<AppConfig>(json!({
        "schemaVersion": 6,
        "listener": {"host": "127.0.0.1", "port": 0},
        "endpoints": [{
            "id": "mixed",
            "name": "mixed",
            "baseURL": "https://provider.invalid",
            "protocol": "openai",
            "enabled": true,
            "apiKey": "",
            "catalog": {"models": ["gpt-image-2"]},
            "mappings": [
                {"clientPattern": "gpt-image-2", "capabilities": ["text"]},
                {"clientPattern": "gpt-image-*", "capabilities": ["image"]}
            ]
        }]
    }))
    .expect("catalog config")
    .normalized();
    let all = local_models_json(&config, "/v1/models", None, &[]).expect("catalog");
    let entry = all["data"]
        .as_array()
        .and_then(|models| models.iter().find(|model| model["id"] == "gpt-image-2"))
        .expect("image model");
    let capabilities = entry["capabilities"].as_array().expect("capabilities");
    assert!(capabilities.iter().any(|value| value == "text"));
    assert!(capabilities.iter().any(|value| value == "image"));

    let image_only = local_models_json(&config, "/v1/models", Some("capability=image"), &[])
        .expect("image catalog");
    assert_eq!(image_only["data"][0]["id"], "gpt-image-2");
}

#[test]
fn codex_catalog_stays_within_client_size_limit_for_custom_models() {
    let custom_models: Vec<String> = (0..80)
        .map(|index| format!("custom-model-{index}"))
        .collect();
    let config: AppConfig = serde_json::from_value(json!({
        "schemaVersion": 7,
        "endpoints": [{
            "id": "custom",
            "name": "custom",
            "baseURL": "https://custom.invalid",
            "protocol": "openai",
            "enabled": true,
            "catalog": {"models": custom_models},
            "mappings": [{"clientPattern": "custom-model-*", "upstreamModel": ""}]
        }]
    }))
    .unwrap();
    let body = local_models_json(&config, "/v1/models", Some("client_version=0.156.1"), &[])
        .expect("custom catalog");
    let bytes = serde_json::to_vec(&body).expect("catalog JSON");
    assert!(bytes.len() <= crate::model_catalog::MAX_CODEX_CATALOG_BYTES);
}

#[test]
fn catalog_route_parameters_override_public_defaults_without_changing_request_ids() {
    use crate::engine::catalog::local_models_json_with_capabilities;
    use crate::model_catalog::{
        EndpointCapabilities, endpoint_fingerprint, extract_route_capabilities,
    };
    let mut cfg:AppConfig=serde_json::from_value(json!({"schemaVersion":7,"endpoints":[{"id":"ep","baseURL":"https://test.invalid","enabled":true,"protocol":"openai-responses","mappings":[{"clientPattern":"alias","upstreamModel":"auto/dev"},{"clientPattern":"grok-tts"}]}]})).unwrap();
    let claims = extract_route_capabilities(
        &json!({"data":[{"id":"auto/dev","context_window":1048576,"max_output_tokens":393216,"reasoning":true,"reasoning_levels":["low","high","max"],"modalities":{"input":["text","image"],"output":["text"]}}]}),
    );
    let mut ledger = EndpointCapabilities::new();
    ledger.insert(
        "ep".into(),
        (endpoint_fingerprint(&cfg.endpoints[0]), claims),
    );
    let render = |cfg: &AppConfig| {
        local_models_json_with_capabilities(
            cfg,
            "/v1/models",
            Some("client_version=0.171.0"),
            &[],
            &ledger,
        )
        .unwrap()
    };
    let result = render(&cfg);
    let models = result["models"].as_array().unwrap();
    assert_eq!(
        models.iter().find(|m| m["slug"] == "grok-tts").unwrap()["visibility"],
        "hide"
    );
    let alias = models.iter().find(|m| m["slug"] == "alias").unwrap();
    assert_eq!(alias["max_context_window"], 1048576);
    assert_eq!(alias["max_tokens"], 393216);
    assert_eq!(alias["input_modalities"], json!(["text", "image"]));
    assert_eq!(alias["supported_reasoning_levels"][2]["effort"], "max");
    let mapping = &mut cfg.endpoints[0].mappings[0];
    mapping.metadata_model = Some("gpt-6.1-sol".into());
    mapping.metadata_overrides = Some(
        serde_json::from_value(
            json!({"force":true,"contextWindow":32000,"reasoningLevels":["none"]}),
        )
        .unwrap(),
    );
    assert_eq!(mapping.upstream_model_for("alias"), "auto/dev");
    let result = render(&cfg);
    let alias = result["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["slug"] == "alias")
        .unwrap();
    assert_eq!(alias["max_context_window"], 32000);
    assert_eq!(alias["default_reasoning_level"], "none");
}

#[test]
fn dynamic_catalog_selects_native_routes_before_intersection_and_never_invents_none() {
    let mut cfg:AppConfig=serde_json::from_value(json!({"schemaVersion":7,"endpoints":[
        {"id":"a","baseURL":"https://a.invalid","protocol":"openai-responses","enabled":true,"mappings":[{"clientPattern":"demo","metadataOverrides":{"reasoningLevels":["high","future"],"contextWindow":900000}}]},
        {"id":"b","baseURL":"https://b.invalid","protocol":"anthropic","enabled":true,"mappings":[{"clientPattern":"demo","metadataOverrides":{"reasoningLevels":["low"],"contextWindow":32000}}]}
    ]})).unwrap();
    let show = |cfg: &AppConfig, version: &str| {
        local_models_json(
            cfg,
            "/v1/models",
            Some(&format!("client_version={version}")),
            &[],
        )
        .unwrap()["models"][0]
            .clone()
    };
    let native = show(&cfg, "0.177.1");
    assert_eq!(native["context_window"], 900000);
    assert_eq!(native["supported_reasoning_levels"][1]["effort"], "future");
    for v in ["invalid", "0.143.1"] {
        assert_eq!(
            show(&cfg, v)["supported_reasoning_levels"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
    cfg.endpoints[1].protocol = cfg.endpoints[0].protocol;
    let common = show(&cfg, "0.177.1");
    assert_eq!(common["context_window"], 32000);
    assert_eq!(common["supported_reasoning_levels"], json!([]));
    assert!(common.get("default_reasoning_level").is_none());
}

#[test]
fn dynamic_catalog_retains_tiers_without_granting_unreported_tools_or_overrides() {
    use crate::model_catalog::{
        EndpointCapabilities, endpoint_fingerprint, extract_route_capabilities,
    };
    let mut cfg:AppConfig=serde_json::from_value(json!({"schemaVersion":7,"endpoints":[
       {"id":"a","enabled":true,"baseURL":"https://test.invalid","protocol":"openai-responses","mappings":[{"clientPattern":"demo","metadataModel":"gpt-6.1-sol","metadataOverrides":{"contextWindow":900000,"reasoningLevels":["high"]}}]}
    ]})).unwrap();
    let claims = extract_route_capabilities(
        &json!({"data":[{"id":"demo","context_length":32000,"reasoning":false,"service_tiers":[{"id":"priority","name":"Quick","description":"Extra usage","injected":true},"priority","turbo"],"default_service_tier":"turbo","additional_speed_tiers":["fast","turbo"],"supports_parallel_tool_calls":false,"experimental_supported_tools":[]}]}),
    );
    let ledger = EndpointCapabilities::from([(
        "a".into(),
        (endpoint_fingerprint(&cfg.endpoints[0]), claims),
    )]);
    let show = |cfg: &AppConfig| {
        crate::engine::catalog::local_models_json_with_capabilities(
            cfg,
            "/v1/models",
            Some("client_version=cpa"),
            &[],
            &ledger,
        )
        .unwrap()["models"][0]
            .clone()
    };
    let row = show(&cfg);
    assert_eq!(row["context_window"], 32000);
    assert_eq!(row["default_reasoning_level"], "none");
    assert_eq!(
        row["service_tiers"][0],
        json!({"id":"priority","name":"Quick","description":"Extra usage"})
    );
    assert_eq!(row["service_tiers"].as_array().unwrap().len(), 2);
    assert_eq!(row["additional_speed_tiers"], json!(["fast", "turbo"]));
    assert_eq!(row["default_service_tier"], "turbo");
    assert_eq!(row["supports_parallel_tool_calls"], false);
    assert_eq!(row["experimental_supported_tools"], json!([]));
    cfg.endpoints[0].mappings[0]
        .metadata_overrides
        .as_mut()
        .unwrap()
        .force = true;
    let forced = show(&cfg);
    assert_eq!(forced["context_window"], 900000);
    assert_eq!(forced["default_reasoning_level"], "high");
    assert_eq!(forced["supports_parallel_tool_calls"], false);
    let claims = extract_route_capabilities(
        &json!({"data":[{"id":"a","additional_speed_tiers":["fast","fast","ultrafast","turbo"],"reasoning":true,"supported_reasoning_levels":[],"reasoning_levels":["high","HIGH","future","bad\nvalue"]},{"id":"b","service_tiers":[],"additional_speed_tiers":["fast"]}]}),
    );
    assert_eq!(
        claims["a"].service_tiers.as_deref().unwrap(),
        ["priority", "ultrafast", "turbo"]
    );
    assert_eq!(
        claims["a"].parameters.reasoning_levels.as_deref().unwrap(),
        ["high", "future"]
    );
    assert!(claims["b"].service_tiers.as_ref().unwrap().is_empty());
}
