//! Sumpter shared proxy engine.
//!
//! This crate owns the complete platform-neutral data plane.  Operating-system
//! behavior is supplied by an adapter through [`PlatformBoundary`]; the engine
//! itself has no Linux/macOS feature selection and can therefore be tested with
//! a fake adapter.

pub mod boundary;
mod catalog_reference;
pub mod health;
mod http_headers;
pub mod inbound_tls;
pub(crate) mod ingress;
pub mod model_catalog;
pub mod official_pricing_sync;
pub mod outbound;
pub mod replay;
pub mod request_build;

// Facade users can name the exact shared config/runtime types accepted by
// `Engine` without adding another direct dependency.
pub use sumpter_core as core;
pub use sumpter_runtime as runtime;

// Runtime remains a separate platform-neutral crate. Re-exporting its modules
// keeps the public engine facade compact while retaining one source of truth.
pub use sumpter_runtime::{runtime_query, runtime_store};

pub mod engine;

pub use boundary::{
    AccessDecision, ConfigReplacement, ControlRequestMeta, EngineCapabilities, EngineServices,
    InboundRequest, NoopPlatform, PlatformAction, PlatformBoundary, PlatformNotice,
    PlatformRequest,
};
pub use engine::{Engine, EngineNotice, LiveStreamTelemetry, LiveTelemetryFrame, MAX_BODY_BYTES};
pub use replay::{
    ReplayDifference, ReplayObservation, ReplayReply, ReplayRequest, ReplayTransport,
};

pub mod diagnostic_export;
pub mod diagnostic_redaction;

/// Canonical full-config validation shared by engine hot-reload, daemon startup,
/// and both Linux/macOS Admin `PUT /config` endpoints.
pub fn validate_app_config(config: &sumpter_core::config::AppConfig) -> Result<(), String> {
    use std::collections::HashSet;

    config.request_policy.validate_security_limits()?;
    config.listener.validate_tls()?;
    config.model_catalog.validate()?;
    config.validate_user_agents()?;
    config.validate_resolve_ips()?;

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

    config.validate_model_groups()?;
    if config.listener.host.trim().is_empty() || config.listener.port == 0 {
        return Err("listener 地址或端口无效".into());
    }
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
            if let Some(overrides) = &mapping.metadata_overrides {
                overrides.validate()?;
            }
            if mapping.metadata_model.as_ref().is_some_and(|id| {
                id.trim().is_empty() || id.len() > 256 || id.contains(char::is_control)
            }) {
                return Err("规范型号无效".into());
            }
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
