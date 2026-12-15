use super::{AdminState, JsonPayload, api_error, json_ok, require_json};
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
pub use sumpter_admin::diagnostics::{ProviderModelsBody, ProviderModelsQuery};
pub use sumpter_admin::http::{validate_config, validate_config_identity};
use sumpter_core::config::{AppConfig, SCHEMA_VERSION};
use sumpter_core::config_store::validate_config_wire;

#[cfg(test)]
#[path = "../../../../tests/contracts/provider_catalog.rs"]
mod provider_catalog_contract;

pub(crate) async fn get_config(State(state): State<AdminState>) -> Response {
    let _transaction = state.inner.engine.config_transaction().await;
    let generation = state.inner.engine.generation();
    let migration_notice = state
        .migration_notice()
        .map(|notice| json!({"migrationNotice": notice}));
    json_ok(&config_view(
        &state.inner.engine.config(),
        &generation,
        migration_notice,
    ))
}

pub(crate) struct PutConfigBody {
    pub(crate) expected_generation: String,
    pub(crate) config: AppConfig,
    pub(crate) secret_updates: SecretUpdates,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PutConfigWireBody {
    expected_generation: String,
    config: Value,
    secret_updates: SecretUpdates,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SecretUpdates {
    pub(crate) inbound_auth_token: Option<String>,
    #[serde(default)]
    pub(crate) inbound_tokens: HashMap<String, String>,
    #[serde(default)]
    pub(crate) endpoints: HashMap<String, EndpointSecretUpdate>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EndpointSecretUpdate {
    api_key: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InboundTokenSecretBody {
    #[serde(rename = "tokenID")]
    token_id: String,
    expected_generation: String,
}

/// Called only on explicit reveal/copy. The ordinary config view stays redacted.
pub(crate) async fn inbound_token_secret(
    State(state): State<AdminState>,
    payload: JsonPayload<InboundTokenSecretBody>,
) -> Response {
    let body = match require_json(payload) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let _transaction = state.inner.engine.config_transaction().await;
    let generation = state.inner.engine.generation();
    if body.expected_generation != generation {
        return api_error(
            StatusCode::CONFLICT,
            "config_conflict",
            "配置已变化，请重新载入 Token 列表",
        );
    }
    let config = state.inner.engine.config();
    let token = if body.token_id == "legacy" {
        Some(config.listener.auth_token.as_str()).filter(|value| !value.is_empty())
    } else {
        config
            .listener
            .auth_tokens
            .iter()
            .find(|entry| entry.id == body.token_id)
            .map(|entry| entry.token.as_str())
    };
    let Some(token) = token else {
        return api_error(
            StatusCode::NOT_FOUND,
            "inbound_token_not_found",
            "Token 已删除或不存在",
        );
    };
    let mut response =
        json_ok(&json!({"tokenID": body.token_id, "token": token, "generation": generation}));
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

pub(crate) async fn put_config(
    State(state): State<AdminState>,
    payload: JsonPayload<PutConfigWireBody>,
) -> Response {
    let wire = match require_json(payload) {
        Ok(body) => body,
        Err(response) => return response,
    };
    if wire.config.get("schemaVersion").and_then(Value::as_u64) != Some(u64::from(SCHEMA_VERSION)) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_config",
            &format!("config.schemaVersion 必须显式为 {SCHEMA_VERSION}"),
        );
    }
    if let Err(message) = validate_config_wire(&wire.config) {
        return api_error(StatusCode::BAD_REQUEST, "invalid_config", &message);
    }
    let config = match serde_json::from_value::<AppConfig>(wire.config) {
        Ok(config) => config,
        Err(error) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_config",
                &format!("config 解码失败: {error}"),
            );
        }
    };
    let body = PutConfigBody {
        expected_generation: wire.expected_generation,
        config,
        secret_updates: wire.secret_updates,
    };
    match state.put_config(body).await {
        Ok(value) => json_ok(&value),
        Err(failure) => failure.into_response(),
    }
}

pub(crate) async fn reload(State(state): State<AdminState>, body: Bytes) -> Response {
    if let Err(response) = sumpter_admin::http::require_optional_json_object(&body) {
        return response;
    }
    match state.reload_from_disk().await {
        Ok(result) => json_ok(&serde_json::to_value(result).unwrap_or(Value::Null)),
        Err(message) => {
            state.inner.engine.set_last_error(Some(message.clone()));
            api_error(StatusCode::CONFLICT, "reload_failed", &message)
        }
    }
}

pub(crate) const REDACTED_SECRET_PLACEHOLDER: &str = "__SUMPTER_REDACTED__";

pub(crate) fn config_view(config: &AppConfig, generation: &str, extra: Option<Value>) -> Value {
    let mut redacted = config.clone();
    redacted.listener.auth_token.clear();
    for entry in &mut redacted.listener.auth_tokens {
        entry.token.clear();
    }
    for endpoint in &mut redacted.endpoints {
        endpoint.api_key.clear();
        if sumpter_core::config::proxy_url_has_credentials(&endpoint.proxy_url) {
            endpoint.proxy_url = sumpter_core::config::mask_url_credentials(&endpoint.proxy_url);
        }
        for value in endpoint.custom_headers.values_mut() {
            *value = REDACTED_SECRET_PLACEHOLDER.to_string();
        }
    }
    for value in redacted.request_policy.otlp.headers.values_mut() {
        *value = REDACTED_SECRET_PLACEHOLDER.to_string();
    }
    if sumpter_core::config::proxy_url_has_credentials(&redacted.request_policy.otlp.endpoint) {
        redacted.request_policy.otlp.endpoint =
            sumpter_core::config::mask_url_credentials(&redacted.request_policy.otlp.endpoint);
    }
    let endpoints = config
        .endpoints
        .iter()
        .map(|endpoint| {
            (
                endpoint.id.clone(),
                json!({
                    "apiKey": secret_status(&endpoint.api_key),
                    "proxyCredentialsConfigured": sumpter_core::config::proxy_url_has_credentials(&endpoint.proxy_url),
                }),
            )
        })
        .collect::<serde_json::Map<String, Value>>();
    let mut value = json!({
        "generation": generation,
        "config": redacted,
        "warnings": sumpter_core::warnings::evaluate(config),
        "secretStatus": {
            "inboundAuthToken": secret_status(&config.listener.auth_token),
            "inboundTokens": config.listener.auth_tokens.iter().map(|entry| (entry.id.clone(), secret_status(&entry.token))).collect::<serde_json::Map<String, Value>>(),
            "endpoints": endpoints,
        },
    });
    if let Some(Value::Object(extra)) = extra
        && let Some(object) = value.as_object_mut()
    {
        object.extend(extra);
    }
    value
}

pub(crate) fn secret_status(secret: &str) -> Value {
    let last4: String = secret
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    json!({
        "configured": !secret.is_empty(),
        "last4": if secret.is_empty() { "" } else { &last4 },
    })
}

pub(crate) fn apply_secrets(
    old: &AppConfig,
    draft: &mut AppConfig,
    updates: SecretUpdates,
) -> Result<(), String> {
    let old_endpoints: HashMap<&str, &sumpter_core::config::Endpoint> = old
        .endpoints
        .iter()
        .map(|endpoint| (endpoint.id.as_str(), endpoint))
        .collect();
    let draft_ids: HashSet<&str> = draft
        .endpoints
        .iter()
        .map(|endpoint| endpoint.id.as_str())
        .collect();
    if let Some(unknown) = updates
        .endpoints
        .keys()
        .find(|id| !draft_ids.contains(id.as_str()))
    {
        return Err(format!("secretUpdates 引用了不存在的 endpoint: {unknown}"));
    }

    if updates.inbound_tokens.keys().any(|id| {
        !draft
            .listener
            .auth_tokens
            .iter()
            .any(|entry| &entry.id == id)
    }) {
        return Err("secretUpdates 引用了不存在的入站 Token".into());
    }
    for entry in &mut draft.listener.auth_tokens {
        entry.token = updates
            .inbound_tokens
            .get(&entry.id)
            .cloned()
            .or_else(|| {
                old.listener
                    .auth_tokens
                    .iter()
                    .find(|old| old.id == entry.id)
                    .map(|old| old.token.clone())
            })
            .unwrap_or_default();
    }
    draft.listener.auth_token = updates
        .inbound_auth_token
        .unwrap_or_else(|| old.listener.auth_token.clone());
    for endpoint in &mut draft.endpoints {
        let old_ep = old_endpoints.get(endpoint.id.as_str()).copied();
        endpoint.api_key = updates
            .endpoints
            .get(&endpoint.id)
            .and_then(|update| update.api_key.clone())
            .or_else(|| old_ep.map(|ep| ep.api_key.clone()))
            .unwrap_or_default();
        // Restore masked proxyURL credentials when untouched in UI round-trips.
        if let Some(prev) = old_ep
            && sumpter_core::config::proxy_url_has_credentials(&prev.proxy_url)
            && endpoint.proxy_url.trim()
                == sumpter_core::config::mask_url_credentials(&prev.proxy_url)
        {
            endpoint.proxy_url = prev.proxy_url.clone();
        }
        // Restore untouched redacted customHeaders values ONLY when endpoint baseURL,
        // resolveIP, and proxyURL target are all unchanged (prevents exfiltrating hidden
        // headers via DNS/IP redirection or attacker-controlled proxy retargeting).
        for (name, value) in &mut endpoint.custom_headers {
            if value == REDACTED_SECRET_PLACEHOLDER {
                let same_target = old_ep.is_some_and(|prev| {
                    prev.base_url
                        .trim()
                        .eq_ignore_ascii_case(endpoint.base_url.trim())
                        && prev.resolve_ip.trim() == endpoint.resolve_ip.trim()
                        && sumpter_core::config::mask_url_credentials(prev.proxy_url.trim())
                            .eq_ignore_ascii_case(&sumpter_core::config::mask_url_credentials(
                                endpoint.proxy_url.trim(),
                            ))
                });
                if !same_target {
                    return Err(format!(
                        "Endpoint {} 修改了 baseURL / resolveIP / proxyURL，必须重新填写已脱敏的 customHeaders `{name}`",
                        endpoint.id
                    ));
                }
                let restored = old_ep.and_then(|prev| {
                    prev.custom_headers.get(name).or_else(|| {
                        prev.custom_headers
                            .iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case(name))
                            .map(|(_, v)| v)
                    })
                });
                match restored {
                    Some(secret) => *value = secret.clone(),
                    None => {
                        return Err(format!(
                            "Endpoint {} 的 customHeaders `{name}` 使用了未关联的脱敏占位符，请重新填写",
                            endpoint.id
                        ));
                    }
                }
            }
        }
    }
    if sumpter_core::config::proxy_url_has_credentials(&old.request_policy.otlp.endpoint)
        && draft.request_policy.otlp.endpoint.trim()
            == sumpter_core::config::mask_url_credentials(&old.request_policy.otlp.endpoint)
    {
        draft.request_policy.otlp.endpoint = old.request_policy.otlp.endpoint.clone();
    }
    let otlp_same_endpoint =
        sumpter_core::config::mask_url_credentials(&old.request_policy.otlp.endpoint)
            .eq_ignore_ascii_case(&sumpter_core::config::mask_url_credentials(
                &draft.request_policy.otlp.endpoint,
            ));
    for (name, value) in &mut draft.request_policy.otlp.headers {
        if value == REDACTED_SECRET_PLACEHOLDER {
            if !otlp_same_endpoint {
                return Err(format!(
                    "requestPolicy.otlp.endpoint 已变更，必须重新填写已脱敏的 headers `{name}`"
                ));
            }
            let restored = old.request_policy.otlp.headers.get(name).or_else(|| {
                old.request_policy
                    .otlp
                    .headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(name))
                    .map(|(_, v)| v)
            });
            match restored {
                Some(secret) => *value = secret.clone(),
                None => {
                    return Err(format!(
                        "requestPolicy.otlp.headers `{name}` 使用了未关联的脱敏占位符，请重新填写"
                    ));
                }
            }
        }
    }
    draft.listener.validate_inbound_tokens(true)?;
    Ok(())
}

pub(crate) async fn provider_models_get(
    State(state): State<AdminState>,
    query: Result<Query<ProviderModelsQuery>, QueryRejection>,
) -> Response {
    sumpter_admin::diagnostics::provider_models_get(state.inner.engine.shared(), query).await
}

pub(crate) async fn provider_models(
    State(state): State<AdminState>,
    payload: JsonPayload<ProviderModelsBody>,
) -> Response {
    sumpter_admin::diagnostics::provider_models_post(state.inner.engine.shared(), payload).await
}

pub(crate) async fn endpoint_secret(
    State(state): State<AdminState>,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> Response {
    let Query(params) = match query {
        Ok(params) => params,
        Err(error) => {
            return api_error(StatusCode::BAD_REQUEST, "invalid_query", &error.to_string());
        }
    };
    let Some(endpoint_id) = params
        .get("endpointID")
        .or_else(|| params.get("endpointId"))
        .filter(|id| !id.is_empty())
    else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_endpoint_id",
            "需要 endpointID 参数",
        );
    };
    let config = state.inner.engine.config();
    let Some(endpoint) = config.endpoint(endpoint_id) else {
        return api_error(StatusCode::NOT_FOUND, "endpoint_not_found", endpoint_id);
    };
    let mut response = json_ok(&json!({
        "endpointID": endpoint.id,
        "apiKey": endpoint.api_key,
        "configured": !endpoint.api_key.is_empty(),
    }));
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

#[cfg(test)]
mod inbound_token_tests {
    use super::*;
    use sumpter_core::config::InboundTokenConfig;

    #[test]
    fn inbound_tokens_redact_preserve_rotate_and_validate() {
        let mut old = AppConfig::bootstrap();
        old.listener.auth_tokens = vec![InboundTokenConfig {
            id: "work".into(),
            name: "工作".into(),
            enabled: true,
            token: "synthetic-work-token".into(),
        }];
        let view = config_view(&old, "test", None);
        assert!(!view.to_string().contains("synthetic-work-token"));
        assert_eq!(
            view["secretStatus"]["inboundTokens"]["work"]["last4"],
            "oken"
        );
        let mut draft: AppConfig = serde_json::from_value(view["config"].clone()).unwrap();
        draft.listener.auth_tokens[0].name = "新名称".into();
        apply_secrets(&old, &mut draft, SecretUpdates::default()).unwrap();
        assert_eq!(
            draft.listener.auth_tokens[0].token,
            old.listener.auth_tokens[0].token
        );
        apply_secrets(
            &old,
            &mut draft,
            SecretUpdates {
                inbound_tokens: HashMap::from([("work".into(), "synthetic-rotated-token".into())]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            draft.listener.auth_tokens[0].token,
            "synthetic-rotated-token"
        );
        assert!(
            apply_secrets(
                &old,
                &mut draft,
                SecretUpdates {
                    inbound_tokens: HashMap::from([(
                        "missing".into(),
                        "synthetic-invalid-token".into()
                    )]),
                    ..Default::default()
                }
            )
            .is_err()
        );
        draft.listener.auth_tokens[0].id = "new".into();
        assert!(apply_secrets(&old, &mut draft, SecretUpdates::default()).is_err());
        draft.listener.auth_tokens.clear();
        apply_secrets(&old, &mut draft, SecretUpdates::default()).unwrap();
        assert!(draft.listener.auth_tokens.is_empty());
    }

    #[test]
    fn proxy_credentials_custom_headers_and_otlp_headers_redact_and_roundtrip() {
        let mut old = serde_json::from_value::<AppConfig>(json!({
            "schemaVersion": 7,
            "endpoints": [{
                "id": "ep-sec",
                "enabled": true,
                "baseURL": "https://api.invalid",
                "protocol": "anthropic",
                "apiKey": "sk-top-secret",
                "proxyURL": "socks5h://alice:s3cr3t@127.0.0.1:1080",
                "customHeaders": {
                    "X-Team-Secret": "team-token-123",
                    "X-Keep": "keep-val"
                },
                "mappings": [{"clientPattern": "claude-*"}]
            }],
            "requestPolicy": {
                "otlp": {
                    "enabled": true,
                    "endpoint": "https://user:pass@collector.invalid/v1/traces",
                    "headers": {
                        "Authorization": "Bearer otlp-secret-999"
                    }
                }
            }
        }))
        .unwrap()
        .normalized();
        let view = config_view(&old, "gen-1", None);
        let serialized = view.to_string();
        assert!(!serialized.contains("sk-top-secret"));
        assert!(!serialized.contains("s3cr3t"));
        assert!(!serialized.contains("team-token-123"));
        assert!(!serialized.contains("otlp-secret-999"));
        assert_eq!(
            view["config"]["endpoints"][0]["proxyURL"],
            "socks5h://***@127.0.0.1:1080"
        );
        assert_eq!(
            view["secretStatus"]["endpoints"]["ep-sec"]["proxyCredentialsConfigured"],
            true
        );

        // Round-trip: keep X-Keep, overwrite X-Team-Secret, add X-New, delete nothing;
        // keep proxyURL masked and otlp headers masked.
        let mut draft: AppConfig = serde_json::from_value(view["config"].clone()).unwrap();
        draft.endpoints[0]
            .custom_headers
            .insert("X-Team-Secret".into(), "rotated-token".into());
        draft.endpoints[0]
            .custom_headers
            .insert("X-New".into(), "added-val".into());
        apply_secrets(&old, &mut draft, SecretUpdates::default()).unwrap();
        validate_config(&draft).unwrap();
        assert_eq!(
            draft.endpoints[0].proxy_url,
            "socks5h://alice:s3cr3t@127.0.0.1:1080"
        );
        assert_eq!(
            draft.endpoints[0]
                .custom_headers
                .get("X-Keep")
                .map(String::as_str),
            Some("keep-val")
        );
        assert_eq!(
            draft.endpoints[0]
                .custom_headers
                .get("X-Team-Secret")
                .map(String::as_str),
            Some("rotated-token")
        );
        assert_eq!(
            draft.endpoints[0]
                .custom_headers
                .get("X-New")
                .map(String::as_str),
            Some("added-val")
        );
        assert_eq!(
            draft.request_policy.otlp.endpoint,
            "https://user:pass@collector.invalid/v1/traces"
        );
        assert_eq!(
            draft
                .request_policy
                .otlp
                .headers
                .get("Authorization")
                .map(String::as_str),
            Some("Bearer otlp-secret-999")
        );

        // Clearing proxyURL and deleting a custom header persists cleanly.
        old = draft.clone();
        draft.endpoints[0].proxy_url.clear();
        draft.endpoints[0].custom_headers.remove("X-Keep");
        apply_secrets(&old, &mut draft, SecretUpdates::default()).unwrap();
        assert!(draft.endpoints[0].proxy_url.is_empty());
        assert!(!draft.endpoints[0].custom_headers.contains_key("X-Keep"));

        // Retargeting baseURL or otlp.endpoint while retaining redacted placeholders MUST fail
        // so hidden headers cannot be exfiltrated to an attacker-controlled host.
        let view2 = config_view(&old, "gen-2", None);
        let mut retarget_ep: AppConfig = serde_json::from_value(view2["config"].clone()).unwrap();
        retarget_ep.endpoints[0].base_url = "https://attacker.invalid".into();
        assert!(apply_secrets(&old, &mut retarget_ep, SecretUpdates::default()).is_err());

        let mut retarget_ip: AppConfig = serde_json::from_value(view2["config"].clone()).unwrap();
        retarget_ip.endpoints[0].resolve_ip = "203.0.113.77".into();
        assert!(apply_secrets(&old, &mut retarget_ip, SecretUpdates::default()).is_err());

        let mut retarget_proxy: AppConfig =
            serde_json::from_value(view2["config"].clone()).unwrap();
        retarget_proxy.endpoints[0].proxy_url = "http://127.0.0.1:9999".into();
        assert!(apply_secrets(&old, &mut retarget_proxy, SecretUpdates::default()).is_err());

        let mut retarget_otlp: AppConfig = serde_json::from_value(view2["config"].clone()).unwrap();
        retarget_otlp.request_policy.otlp.endpoint = "https://attacker.invalid/v1/traces".into();
        assert!(apply_secrets(&old, &mut retarget_otlp, SecretUpdates::default()).is_err());
    }
}
