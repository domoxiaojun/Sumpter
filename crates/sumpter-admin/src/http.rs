//! Shared HTTP payload helpers, wire query deserializers, and full
//! `AppConfig` validation shared across admin adapters.

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};

use axum::extract::Json;
use axum::extract::rejection::JsonRejection;
use axum::http::StatusCode;
use axum::response::Response;
use bytes::Bytes;
use serde::Deserialize;
use serde::de::{self, Deserializer};
use serde_json::{Value, json};
use sumpter_core::config::{AppConfig, SCHEMA_VERSION};
use sumpter_engine::engine::json_response;

pub type JsonPayload<T> = Result<Json<T>, JsonRejection>;

pub fn json_ok(body: &Value) -> Response {
    json_response(StatusCode::OK, body)
}

pub fn api_error(status: StatusCode, code: &str, message: &str) -> Response {
    json_response(status, &json!({"error": code, "message": message}))
}

#[allow(clippy::result_large_err)]
pub fn require_json<T>(payload: JsonPayload<T>) -> Result<T, Response> {
    payload.map(|Json(value)| value).map_err(|rejection| {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_json",
            &rejection.to_string(),
        )
    })
}

/// Accept an empty body (used by desktop/daemon reload callers) or a valid JSON
/// object; reject malformed JSON or non-object payloads consistently.
#[allow(clippy::result_large_err)]
pub fn require_optional_json_object(body: &Bytes) -> Result<(), Response> {
    let trimmed = trim_ascii_bytes(body);
    if trimmed.is_empty() {
        return Ok(());
    }
    match serde_json::from_slice::<Value>(trimmed) {
        Ok(Value::Object(_)) => Ok(()),
        Ok(_) => Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_json",
            "请求体必须为空或 JSON 对象",
        )),
        Err(error) => Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_json",
            &error.to_string(),
        )),
    }
}

fn trim_ascii_bytes(mut bytes: &[u8]) -> &[u8] {
    while let Some((first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

/// Query parameters arrive from `serde_urlencoded` as strings even when the
/// target type is numeric. Accept decimal representations emitted by older
/// macOS clients (e.g. `809539200.0`).
pub fn deserialize_optional_f64<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    raw.map(|value| {
        let parsed = value.parse::<f64>().map_err(de::Error::custom)?;
        if parsed.is_finite() {
            Ok(parsed)
        } else {
            Err(de::Error::custom("必须是有限数字"))
        }
    })
    .transpose()
}

pub fn listener_address(config: &AppConfig) -> Result<SocketAddr, String> {
    let port = u16::try_from(config.listener.port)
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| "代理端口必须在 1...65535".to_string())?;
    let host = config.listener.host.trim();
    let ip = match host {
        "" | "0.0.0.0" => IpAddr::from([0, 0, 0, 0]),
        value if value.eq_ignore_ascii_case("localhost") => IpAddr::from([127, 0, 0, 1]),
        "::" => IpAddr::from([0u16; 8]),
        value => value
            .parse::<IpAddr>()
            .map_err(|_| format!("监听地址必须是 IP 地址: {value}"))?,
    };
    Ok(SocketAddr::new(ip, port))
}

pub fn validate_config_identity(config: &AppConfig) -> Result<(), String> {
    if config.schema_version != SCHEMA_VERSION {
        return Err(format!("schemaVersion 必须为 {SCHEMA_VERSION}"));
    }
    let mut endpoint_ids = HashSet::new();
    for endpoint in &config.endpoints {
        if endpoint.id.trim().is_empty() || !endpoint_ids.insert(endpoint.id.as_str()) {
            return Err(format!("Endpoint ID 为空或重复: {}", endpoint.id));
        }
    }
    let mut rule_ids = HashSet::new();
    for rule in &config.feature_rules {
        if rule.id.trim().is_empty() || !rule_ids.insert(rule.id.as_str()) {
            return Err(format!("分流规则 ID 为空或重复: {}", rule.id));
        }
    }
    Ok(())
}

pub fn validate_config(config: &AppConfig) -> Result<(), String> {
    config.request_policy.validate_security_limits()?;
    config.listener.validate_tls()?;
    config.validate_user_agents()?;
    config.validate_resolve_ips()?;
    validate_config_identity(config)?;
    config.validate_model_groups()?;
    let _ = listener_address(config)?;
    config.listener.validate_cidr_lists()?;
    config.listener.validate_inbound_tokens(true)?;
    if config.retry.max_deferred_rounds < 0
        || config.retry.max_retry_duration_seconds < 0.0
        || config.retry.max_500_retries < 0
        || config.retry.max_stream_error_retries < 0
        || config.retry.session_sticky_retries < 0
        || config
            .retry
            .response_timeout_seconds
            .is_some_and(|value| !value.is_finite() || value <= 0.0)
        || config
            .retry
            .stream_idle_timeout_seconds
            .is_some_and(|value| !value.is_finite() || value <= 0.0)
        || config
            .retry
            .retry_delay_seconds
            .is_some_and(|value| !value.is_finite() || value <= 0.0)
    {
        return Err("全局重试/超时参数无效".into());
    }
    for endpoint in &config.endpoints {
        let url = reqwest::Url::parse(&endpoint.base_url)
            .map_err(|_| format!("Endpoint {} 的 baseURL 无效", endpoint.id))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(format!(
                "Endpoint {} 的 baseURL 必须是 HTTP(S)",
                endpoint.id
            ));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(format!(
                "Endpoint {} 的 baseURL 不得内嵌用户名或密码",
                endpoint.id
            ));
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(format!(
                "Endpoint {} 的 baseURL 不得包含 query 或 fragment",
                endpoint.id
            ));
        }
        sumpter_core::config::validate_proxy_url(&endpoint.proxy_url)
            .map_err(|err| format!("Endpoint {} 的 {err}", endpoint.id))?;
        sumpter_core::config::validate_custom_headers(&endpoint.custom_headers)
            .map_err(|err| format!("Endpoint {} 的 {err}", endpoint.id))?;
        let mut mapping_patterns = HashSet::new();
        for mapping in &endpoint.mappings {
            let pattern = mapping.client_pattern.trim();
            if pattern.is_empty() {
                return Err(format!("Endpoint {} 存在空模型映射", endpoint.id));
            }
            if !mapping_patterns.insert(pattern) {
                return Err(format!(
                    "Endpoint {} 存在重复模型映射: {pattern}",
                    endpoint.id
                ));
            }
            if mapping
                .failover_timeout_seconds
                .is_some_and(|value| !value.is_finite() || value <= 0.0)
            {
                return Err(format!(
                    "Endpoint {} 的 failoverTimeoutSeconds 无效",
                    endpoint.id
                ));
            }
        }
    }
    for rule in &config.feature_rules {
        if let Some(endpoint_id) = rule.target.endpoint_id.as_deref()
            && !config
                .endpoints
                .iter()
                .any(|endpoint| endpoint.id == endpoint_id)
        {
            return Err(format!(
                "分流规则 {} 指向不存在的 Endpoint {endpoint_id}",
                rule.id
            ));
        }
    }
    Ok(())
}
