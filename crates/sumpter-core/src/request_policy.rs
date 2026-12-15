//! Request governance, including bounded recovery from repeated transport failures.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamProtection {
    Complete,
    #[default]
    Prelude,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RequestLimits {
    pub max_concurrent: u32,
    pub max_queued: u32,
    pub queue_timeout_seconds: u32,
    pub requests_per_minute: u32,
}

impl Default for RequestLimits {
    fn default() -> Self {
        Self {
            max_concurrent: 0,
            max_queued: 128,
            queue_timeout_seconds: 30,
            requests_per_minute: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CompatibilityProfile {
    pub strict_tools: Option<bool>,
    pub grammar_tools: Option<bool>,
    pub developer_role: Option<bool>,
    pub structured_output: Option<bool>,
}

impl CompatibilityProfile {
    pub fn intersect(&mut self, other: &Self) {
        fn claim(a: Option<bool>, b: Option<bool>) -> Option<bool> {
            match (a, b) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            }
        }
        self.strict_tools = claim(self.strict_tools, other.strict_tools);
        self.grammar_tools = claim(self.grammar_tools, other.grammar_tools);
        self.developer_role = claim(self.developer_role, other.developer_role);
        self.structured_output = claim(self.structured_output, other.structured_output);
    }
    pub fn has_any_denial(&self) -> bool {
        self.strict_tools == Some(false)
            || self.grammar_tools == Some(false)
            || self.developer_role == Some(false)
            || self.structured_output == Some(false)
    }

    /// Explicit denials reject before sending; never silently rewrite native content.
    pub fn unsupported_field(&self, body: &Value) -> Option<&'static str> {
        if !self.has_any_denial() {
            return None;
        }
        let tools = body.get("tools").and_then(Value::as_array);
        if self.strict_tools == Some(false)
            && tools.is_some_and(|tools| {
                tools.iter().any(|tool| {
                    tool.get("strict")
                        .or_else(|| tool.pointer("/function/strict"))
                        == Some(&Value::Bool(true))
                })
            })
        {
            return Some("tools.strict");
        }
        if self.grammar_tools == Some(false)
            && tools.is_some_and(|tools| {
                tools.iter().any(|tool| {
                    tool.get("type").and_then(Value::as_str) == Some("custom")
                        && (tool
                            .pointer("/format/type")
                            .or_else(|| tool.pointer("/custom/format/type")))
                        .and_then(Value::as_str)
                            == Some("grammar")
                })
            })
        {
            return Some("tools.grammar");
        }
        if self.developer_role == Some(false)
            && ["messages", "input"].iter().any(|key| {
                body.get(key)
                    .and_then(Value::as_array)
                    .is_some_and(|items| {
                        items.iter().any(|item| {
                            item.get("role").and_then(Value::as_str) == Some("developer")
                        })
                    })
            })
        {
            return Some("developer");
        }
        if self.structured_output == Some(false)
            && ([
                body.pointer("/response_format/type"),
                body.pointer("/text/format/type"),
                body.pointer("/output_config/format/type"),
            ]
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|kind| matches!(kind, "json_object" | "json_schema"))
                || body
                    .pointer("/output_config/format")
                    .is_some_and(|v| !v.is_null())
                || body
                    .pointer("/response_format/schema")
                    .is_some_and(|v| !v.is_null())
                || body
                    .pointer("/response_format/mime_type")
                    .and_then(Value::as_str)
                    == Some("application/json")
                || body
                    .pointer("/generationConfig/responseSchema")
                    .is_some_and(|v| !v.is_null())
                || body
                    .pointer("/generationConfig/responseJsonSchema")
                    .is_some_and(|v| !v.is_null())
                || body
                    .pointer("/generationConfig/responseMimeType")
                    .and_then(Value::as_str)
                    == Some("application/json")
                || body
                    .pointer("/generation_config/response_schema")
                    .is_some_and(|v| !v.is_null())
                || body
                    .pointer("/generation_config/response_json_schema")
                    .is_some_and(|v| !v.is_null())
                || body
                    .pointer("/generation_config/response_mime_type")
                    .and_then(Value::as_str)
                    == Some("application/json"))
        {
            return Some("structured_output");
        }
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ToolLoopPolicy {
    pub max_consecutive_identical_calls: u32,
    pub max_consecutive_same_tool: u32,
}

impl ToolLoopPolicy {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }

    pub fn normalize(&mut self) {
        self.max_consecutive_identical_calls = match self.max_consecutive_identical_calls {
            0 => 0,
            1 => 2,
            n => n.min(100),
        };
        self.max_consecutive_same_tool = match self.max_consecutive_same_tool {
            0 => 0,
            1 => 2,
            n => n.min(100),
        };
    }
}

fn wildcard_match_ci(pattern: &str, text: &str) -> bool {
    let p: Vec<u8> = pattern
        .trim()
        .as_bytes()
        .iter()
        .map(u8::to_ascii_lowercase)
        .collect();
    let t: Vec<u8> = text
        .trim()
        .as_bytes()
        .iter()
        .map(u8::to_ascii_lowercase)
        .collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut match_ti) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            pi += 1;
            match_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct QuotaLimits {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_models: Vec<String>,
    pub requests_per_minute: u32,
    pub requests_per_day: u32,
    pub tokens_per_day: u64,
}

impl QuotaLimits {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }

    pub fn normalize(&mut self) {
        self.allowed_models = self
            .allowed_models
            .iter()
            .map(|item| item.trim().to_string())
            .filter(|item| !item.is_empty())
            .collect();
        self.requests_per_minute = self.requests_per_minute.min(1_000_000);
        self.requests_per_day = self.requests_per_day.min(100_000_000);
        self.tokens_per_day = self.tokens_per_day.min(100_000_000_000);
    }

    pub fn allows_model(&self, model: &str) -> bool {
        let mut has_pattern = false;
        for pattern in &self.allowed_models {
            let trimmed = pattern.trim();
            if !trimmed.is_empty() {
                has_pattern = true;
                if wildcard_match_ci(trimmed, model) {
                    return true;
                }
            }
        }
        !has_pattern
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OtlpExportConfig {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub endpoint: String,
    #[serde(default = "OtlpExportConfig::default_service_name")]
    pub service_name: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    pub flush_interval_seconds: u32,
    pub max_batch_size: u32,
    pub queue_capacity: u32,
}

impl OtlpExportConfig {
    fn default_service_name() -> String {
        "sumpter".into()
    }

    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }

    pub fn normalize(&mut self) {
        self.endpoint = self.endpoint.trim().to_string();
        let trimmed_service = self.service_name.trim();
        self.service_name = if trimmed_service.is_empty() {
            Self::default_service_name()
        } else {
            trimmed_service.to_string()
        };
        self.flush_interval_seconds = self.flush_interval_seconds.clamp(1, 60);
        self.max_batch_size = self.max_batch_size.clamp(1, 512);
        self.queue_capacity = self.queue_capacity.clamp(16, 8192);
    }

    pub fn validate(&self) -> Result<(), String> {
        let endpoint = self.endpoint.trim();
        if self.enabled || !endpoint.is_empty() {
            crate::config::validate_http_endpoint_url(endpoint, "requestPolicy.otlp.endpoint")?;
        }
        if self.headers.len() > 64 {
            return Err("requestPolicy.otlp.headers 数量不得超过 64 条".into());
        }
        let mut seen = std::collections::HashSet::with_capacity(self.headers.len());
        for (name, value) in &self.headers {
            if !crate::config::is_valid_http_header_name(name) {
                return Err(format!(
                    "requestPolicy.otlp.headers 包含非法请求头名称 `{name}`"
                ));
            }
            if matches!(
                name.trim().to_ascii_lowercase().as_str(),
                "host"
                    | "content-length"
                    | "transfer-encoding"
                    | "content-type"
                    | "connection"
                    | "keep-alive"
                    | "te"
                    | "trailer"
                    | "upgrade"
                    | "proxy-connection"
                    | "proxy-authorization"
            ) {
                return Err(format!(
                    "requestPolicy.otlp.headers 不允许覆盖传输或内容类型头 `{name}`"
                ));
            }
            if !seen.insert(name.to_ascii_lowercase()) {
                return Err(format!(
                    "requestPolicy.otlp.headers 包含重复请求头名称 `{name}`"
                ));
            }
            if !crate::config::is_valid_http_header_value(value) {
                return Err(format!(
                    "requestPolicy.otlp.headers `{name}` 的值长度超限或包含非法控制/非 ASCII 字符"
                ));
            }
        }
        Ok(())
    }
}

impl Default for OtlpExportConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: String::new(),
            service_name: Self::default_service_name(),
            headers: BTreeMap::new(),
            flush_interval_seconds: 5,
            max_batch_size: 64,
            queue_capacity: 1024,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct EndpointPolicy {
    pub limits: RequestLimits,
    #[serde(default, skip_serializing_if = "QuotaLimits::is_default")]
    pub quota: QuotaLimits,
    /// Exact upstream model ids, or an explicitly configured '*' fallback.
    pub models: BTreeMap<String, CompatibilityProfile>,
    pub protocol_models: BTreeMap<String, BTreeMap<String, CompatibilityProfile>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct IngressPolicy {
    pub max_body_mib: u32,
    pub max_decoded_body_mib: u32,
    pub max_buffered_mib: u32,
    pub max_preprocessing: u32,
    pub max_decompressions: u32,
    pub body_idle_timeout_seconds: u32,
    pub body_read_timeout_seconds: u32,
}

impl Default for IngressPolicy {
    fn default() -> Self {
        Self {
            max_body_mib: 256,
            max_decoded_body_mib: 256,
            max_buffered_mib: 1024,
            max_preprocessing: 4,
            max_decompressions: 2,
            body_idle_timeout_seconds: 30,
            body_read_timeout_seconds: 300,
        }
    }
}

impl IngressPolicy {
    pub fn validate(&self) -> Result<(), String> {
        for (name, value, max) in [
            ("maxBodyMib", self.max_body_mib, 1024),
            ("maxDecodedBodyMib", self.max_decoded_body_mib, 1024),
            ("maxBufferedMib", self.max_buffered_mib, 16384),
            ("maxPreprocessing", self.max_preprocessing, 64),
            ("maxDecompressions", self.max_decompressions, 64),
            (
                "bodyIdleTimeoutSeconds",
                self.body_idle_timeout_seconds,
                3600,
            ),
            (
                "bodyReadTimeoutSeconds",
                self.body_read_timeout_seconds,
                86400,
            ),
        ] {
            if value == 0 || value > max {
                return Err(format!("requestPolicy.ingress.{name} 必须为 1–{max}"));
            }
        }
        if self.max_buffered_mib < self.max_body_mib + self.max_decoded_body_mib {
            return Err("入站总缓冲必须容纳原始体上限与解压输出上限之和".into());
        }
        if self.body_read_timeout_seconds < self.body_idle_timeout_seconds {
            return Err("读体总时限不得小于空闲时限".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WebSocketPolicy {
    pub max_frame_mib: u32,
    pub max_message_mib: u32,
    pub max_connections: u32,
    pub first_message_timeout_seconds: u32,
}

impl Default for WebSocketPolicy {
    fn default() -> Self {
        Self {
            max_frame_mib: 256,
            max_message_mib: 256,
            max_connections: 4,
            first_message_timeout_seconds: 30,
        }
    }
}

impl WebSocketPolicy {
    pub fn validate(&self) -> Result<(), String> {
        for (name, value, max) in [
            ("maxFrameMib", self.max_frame_mib, 1024),
            ("maxMessageMib", self.max_message_mib, 1024),
            ("maxConnections", self.max_connections, 1024),
            (
                "firstMessageTimeoutSeconds",
                self.first_message_timeout_seconds,
                3600,
            ),
        ] {
            if value == 0 || value > max {
                return Err(format!("requestPolicy.websocket.{name} 必须为 1–{max}"));
            }
        }
        if self.max_frame_mib > self.max_message_mib {
            return Err("WebSocket 帧上限不得超过消息上限".into());
        }
        Ok(())
    }
}

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RequestPolicy {
    pub ingress: IngressPolicy,
    pub websocket: WebSocketPolicy,
    pub max_total_attempts: u32,
    /// Forwarding through client response commit, including retries; 0 disables it.
    pub response_wait_timeout_seconds: u32,
    /// Consecutive failures before headers for the same request and endpoint; 0 disables it.
    pub max_consecutive_no_response: u32,
    pub no_response_cooldown_seconds: u32,
    pub stream_protection: StreamProtection,
    pub stream_buffer_mib: u32,
    pub stream_buffer_chunks: u32,
    pub stream_buffer_seconds: u32,
    pub max_buffered_mib: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub max_client_retry_after_seconds: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub upload_stall_timeout_seconds: u32,
    #[serde(default, skip_serializing_if = "ToolLoopPolicy::is_default")]
    pub tool_loop: ToolLoopPolicy,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inbound_tokens: BTreeMap<String, QuotaLimits>,
    #[serde(default, skip_serializing_if = "OtlpExportConfig::is_default")]
    pub otlp: OtlpExportConfig,
    pub global: RequestLimits,
    pub endpoints: BTreeMap<String, EndpointPolicy>,
}

impl Default for RequestPolicy {
    fn default() -> Self {
        Self {
            ingress: IngressPolicy::default(),
            websocket: WebSocketPolicy::default(),
            max_total_attempts: 0,
            response_wait_timeout_seconds: 0,
            max_consecutive_no_response: 3,
            no_response_cooldown_seconds: 300,
            stream_protection: StreamProtection::Prelude,
            stream_buffer_mib: 16,
            stream_buffer_chunks: 8192,
            stream_buffer_seconds: 0,
            max_buffered_mib: 128,
            max_client_retry_after_seconds: 0,
            upload_stall_timeout_seconds: 0,
            tool_loop: ToolLoopPolicy::default(),
            inbound_tokens: BTreeMap::new(),
            otlp: OtlpExportConfig::default(),
            global: RequestLimits::default(),
            endpoints: BTreeMap::new(),
        }
    }
}

impl RequestPolicy {
    pub fn validate_security_limits(&self) -> Result<(), String> {
        self.ingress.validate()?;
        self.websocket.validate()?;
        self.otlp.validate()
    }

    pub fn effective_client_retry_after_cap(&self, default_cap: f64) -> f64 {
        if self.max_client_retry_after_seconds > 0 {
            (self.max_client_retry_after_seconds as f64).min(default_cap)
        } else {
            default_cap
        }
    }

    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }

    pub fn normalize(&mut self) {
        self.max_total_attempts = self.max_total_attempts.min(10_000);
        self.response_wait_timeout_seconds = self.response_wait_timeout_seconds.min(86_400);
        self.max_consecutive_no_response = self.max_consecutive_no_response.min(100);
        self.no_response_cooldown_seconds = self.no_response_cooldown_seconds.clamp(1, 3600);
        self.stream_buffer_mib = self.stream_buffer_mib.clamp(1, 256);
        self.stream_buffer_chunks = self.stream_buffer_chunks.clamp(16, 65_536);
        self.stream_buffer_seconds = self.stream_buffer_seconds.min(3600);
        self.max_buffered_mib = self.max_buffered_mib.clamp(1, 4096);
        self.max_client_retry_after_seconds = self.max_client_retry_after_seconds.min(300);
        self.upload_stall_timeout_seconds = self.upload_stall_timeout_seconds.min(3600);
        self.tool_loop.normalize();
        self.otlp.normalize();
        for quota in self
            .inbound_tokens
            .values_mut()
            .chain(self.endpoints.values_mut().map(|p| &mut p.quota))
        {
            quota.normalize();
        }
        for limits in std::iter::once(&mut self.global)
            .chain(self.endpoints.values_mut().map(|p| &mut p.limits))
        {
            limits.max_concurrent = limits.max_concurrent.min(10_000);
            limits.max_queued = limits.max_queued.min(10_000);
            limits.queue_timeout_seconds = limits.queue_timeout_seconds.clamp(1, 300);
            limits.requests_per_minute = limits.requests_per_minute.min(1_000_000);
        }
    }

    pub fn profile(
        &self,
        endpoint: &str,
        model: &str,
        protocol: crate::config::ProviderProtocol,
    ) -> Option<&CompatibilityProfile> {
        let policy = self.endpoints.get(endpoint)?;
        let scoped = policy.protocol_models.get(protocol.token());
        scoped
            .and_then(|models| models.get(model).or_else(|| models.get("*")))
            .or_else(|| policy.models.get(model))
            .or_else(|| policy.models.get("*"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    RateLimit,
    QuotaExhausted,
    Credential,
    ModelUnsupported,
    Upstream,
    Request,
    Unknown,
}

#[derive(Debug, Clone, Copy)]
pub struct FailureDecision {
    pub class: FailureClass,
    pub retry_same: bool,
    pub retry_after_seconds: Option<f64>,
    pub raw_retry_after_seconds: Option<f64>,
}

/// Bounded JSON supplied by the transport inspector. Unknown shapes keep status policy.
pub fn classify_failure(status: u16, body: &[u8]) -> FailureDecision {
    let value: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let error = value.get("error").unwrap_or(&value);
    let codes = [error.get("code"), error.get("type"), error.get("status")];
    let terminal_credentials = codes
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|code| {
            matches!(
                code.to_ascii_lowercase().as_str(),
                "invalid_api_key" | "authentication_error" | "invalid_grant"
            )
        });
    let mut hard_quota = codes
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|code| {
            matches!(
                code.to_ascii_lowercase().as_str(),
                "insufficient_quota" | "quota_exhausted" | "billing_hard_limit_reached"
            )
        });
    let mut retry_after_seconds: Option<f64> = None;
    let mut raw_retry_after_seconds: Option<f64> = None;
    if let Some(details) = error.get("details").and_then(Value::as_array) {
        for detail in details.iter().take(32) {
            if let Some(reason) = detail.get("reason").and_then(Value::as_str) {
                hard_quota |= matches!(
                    reason,
                    "QUOTA_EXHAUSTED" | "INSUFFICIENT_G1_CREDITS_BALANCE"
                );
            }
            if let Some(violations) = detail.get("violations").and_then(Value::as_array) {
                hard_quota |= violations
                    .iter()
                    .take(32)
                    .filter_map(|v| v.get("quotaId").and_then(Value::as_str))
                    .any(|id| id.contains("PerDay") || id.contains("Daily"));
            }
            if let Some(delay) = detail.get("retryDelay").and_then(Value::as_str) {
                let parsed = delay
                    .strip_suffix("ms")
                    .and_then(|s| s.parse::<f64>().ok())
                    .map(|n| n / 1000.0)
                    .or_else(|| delay.strip_suffix('s').and_then(|s| s.parse::<f64>().ok()));
                if let Some(seconds) = parsed.filter(|s| s.is_finite() && *s >= 0.0) {
                    raw_retry_after_seconds =
                        Some(raw_retry_after_seconds.unwrap_or(0.0).max(seconds));
                    retry_after_seconds =
                        Some(retry_after_seconds.unwrap_or(0.0).max(seconds.min(300.0)));
                }
            }
        }
    }
    let class = if hard_quota && matches!(status, 402 | 403 | 429 | 499 | 503) {
        FailureClass::QuotaExhausted
    } else {
        match status {
            401 | 403 => FailureClass::Credential,
            402 => FailureClass::QuotaExhausted,
            404 => FailureClass::ModelUnsupported,
            429 => FailureClass::RateLimit,
            500..=599 => FailureClass::Upstream,
            400..=499 => FailureClass::Request,
            _ => FailureClass::Unknown,
        }
    };
    FailureDecision {
        class,
        // 首响应前的 429/503 必须由代理继续消化；正文里的额度字段不能
        // 把限流/暂时不可用错误提前透传给客户端。
        retry_same: if matches!(status, 429 | 503) {
            true
        } else {
            !(matches!(
                class,
                FailureClass::QuotaExhausted | FailureClass::ModelUnsupported
            ) || (terminal_credentials && class == FailureClass::Credential))
        },
        retry_after_seconds,
        raw_retry_after_seconds,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RequestTrace {
    pub steps: Vec<RequestTraceStep>,
    pub omitted: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RequestTraceStep {
    pub at_ms: u64,
    pub action: String,
    pub endpoint_id: Option<String>,
    pub detail: String,
    pub duration_ms: Option<u64>,
}

impl RequestTrace {
    pub fn push(&mut self, mut step: RequestTraceStep) {
        if self.steps.len() < 64 {
            fn bounded(value: &mut String, max: usize) {
                if let Some((end, _)) = value.char_indices().nth(max) {
                    value.truncate(end);
                }
            }
            bounded(&mut step.action, 48);
            bounded(&mut step.detail, 256);
            if let Some(endpoint) = &mut step.endpoint_id {
                bounded(endpoint, 160);
            }
            self.steps.push(step);
        } else {
            self.omitted = self.omitted.saturating_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn old_configs_use_safe_defaults_and_new_fields_round_trip() {
        let policy: RequestPolicy = serde_json::from_str("{}").unwrap();
        assert_eq!(policy.stream_protection, StreamProtection::Prelude);
        assert_eq!(policy.ingress.max_body_mib, 256);
        assert_eq!(policy.ingress.max_decoded_body_mib, 256);
        assert_eq!(policy.ingress.max_buffered_mib, 1024);
        assert_eq!(policy.websocket.max_message_mib, 256);
        assert_eq!(policy.websocket.max_connections, 4);
        assert_eq!(
            serde_json::from_str::<RequestPolicy>(&serde_json::to_string(&policy).unwrap())
                .unwrap(),
            policy
        );
        let complete: RequestPolicy =
            serde_json::from_str(r#"{"streamProtection":"complete"}"#).unwrap();
        assert_eq!(complete.stream_protection, StreamProtection::Complete);
        assert_eq!(
            serde_json::from_str::<RequestPolicy>(&serde_json::to_string(&complete).unwrap())
                .unwrap(),
            complete
        );
        assert!(policy.validate_security_limits().is_ok());
        for json in [
            r#"{"ingress":{"maxBodyMib":0}}"#,
            r#"{"ingress":{"maxBufferedMib":511}}"#,
            r#"{"ingress":{"bodyReadTimeoutSeconds":29}}"#,
            r#"{"websocket":{"maxFrameMib":257}}"#,
            r#"{"websocket":{"maxConnections":0}}"#,
        ] {
            let policy: RequestPolicy = serde_json::from_str(json).unwrap();
            assert!(policy.validate_security_limits().is_err(), "{json}");
        }
    }

    #[test]
    fn no_response_defaults_explicit_disable_and_bounds_round_trip() {
        let defaults: RequestPolicy = serde_json::from_str("{}").unwrap();
        assert_eq!(defaults.max_consecutive_no_response, 3);
        assert_eq!(defaults.no_response_cooldown_seconds, 300);
        let mut disabled: RequestPolicy = serde_json::from_str(
            r#"{"maxConsecutiveNoResponse":0,"noResponseCooldownSeconds":60}"#,
        )
        .unwrap();
        disabled.normalize();
        assert_eq!(disabled.max_consecutive_no_response, 0);
        assert_eq!(
            serde_json::to_value(&disabled).unwrap()["noResponseCooldownSeconds"],
            60
        );
        assert_eq!(
            serde_json::from_value::<RequestPolicy>(serde_json::to_value(&disabled).unwrap())
                .unwrap(),
            disabled
        );
        disabled.max_consecutive_no_response = u32::MAX;
        disabled.no_response_cooldown_seconds = 0;
        disabled.normalize();
        assert_eq!(disabled.max_consecutive_no_response, 100);
        assert_eq!(disabled.no_response_cooldown_seconds, 1);
    }
    #[test]
    fn distinguishes_daily_quota_from_temporary_throttle() {
        let hard = br#"{"error":{"details":[{"violations":[{"quotaId":"RequestsPerDay"}]}]}}"#;
        assert!(classify_failure(429, hard).retry_same);
        let temporary =
            br#"{"error":{"details":[{"retryDelay":"250ms","reason":"RATE_LIMIT_EXCEEDED"}]}}"#;
        let decision = classify_failure(429, temporary);
        assert!(decision.retry_same);
        assert_eq!(decision.retry_after_seconds, Some(0.25));
        assert_eq!(
            classify_failure(429, b"unknown").class,
            FailureClass::RateLimit
        );
        assert_eq!(classify_failure(400, hard).class, FailureClass::Request);
    }
    #[test]
    fn explicit_denials_preserve_unknown_and_supported_native_requests() {
        let body = serde_json::json!({"tools":[{"type":"function","function":{"strict":true}}]});
        assert_eq!(
            CompatibilityProfile::default().unsupported_field(&body),
            None
        );
        let profile = CompatibilityProfile {
            strict_tools: Some(false),
            ..Default::default()
        };
        assert_eq!(profile.unsupported_field(&body), Some("tools.strict"));
    }

    #[test]
    fn capability_denials_only_match_the_actual_feature() {
        let profile = CompatibilityProfile {
            grammar_tools: Some(false),
            structured_output: Some(false),
            ..Default::default()
        };
        assert_eq!(profile.unsupported_field(&serde_json::json!({"tools":[{"type":"custom","format":{"type":"text"}}],"response_format":{"type":"text"}})), None);
        for body in [
            serde_json::json!({"tools":[{"type":"custom","format":{"type":"grammar"}}]}),
            serde_json::json!({"tools":[{"type":"custom","custom":{"format":{"type":"grammar"}}}]}),
        ] {
            assert_eq!(profile.unsupported_field(&body), Some("tools.grammar"));
        }
        for body in [
            serde_json::json!({"text":{"format":{"type":"json_schema"}}}),
            serde_json::json!({"generationConfig":{"responseMimeType":"application/json"}}),
        ] {
            assert_eq!(profile.unsupported_field(&body), Some("structured_output"));
        }
    }

    #[test]
    fn profiles_are_scoped_and_intersections_never_invent_support() {
        let mut policy = RequestPolicy::default();
        let endpoint = policy.endpoints.entry("a".into()).or_default();
        let yes = CompatibilityProfile {
            strict_tools: Some(true),
            ..Default::default()
        };
        let no = CompatibilityProfile {
            strict_tools: Some(false),
            ..Default::default()
        };
        endpoint.models.insert("*".into(), yes.clone());
        endpoint
            .protocol_models
            .entry("openai-responses".into())
            .or_default()
            .insert("m".into(), no.clone());
        assert_eq!(
            policy.profile("a", "m", crate::config::ProviderProtocol::OpenAIResponses),
            Some(&no)
        );
        assert_eq!(
            policy.profile("a", "m", crate::config::ProviderProtocol::OpenAI),
            Some(&yes)
        );
        assert!(
            policy
                .profile("b", "m", crate::config::ProviderProtocol::OpenAI)
                .is_none()
        );
        let mut combined = yes;
        combined.intersect(&CompatibilityProfile::default());
        assert_eq!(combined.strict_tools, None);
        combined.intersect(&no);
        assert_eq!(combined.strict_tools, Some(false));
    }

    #[test]
    fn unknown_credentials_keep_status_policy_and_trace_is_bounded() {
        assert!(classify_failure(401, b"unknown").retry_same);
        assert!(!classify_failure(401, br#"{"error":{"code":"invalid_api_key"}}"#).retry_same);
        let mut trace = RequestTrace::default();
        for _ in 0..100 {
            trace.push(RequestTraceStep::default());
        }
        assert_eq!(trace.steps.len(), 64);
        assert_eq!(trace.omitted, 36);
    }

    #[test]
    fn governance_defaults_omit_new_fields_and_validate_quotas_and_otlp() {
        let default_json = serde_json::to_value(RequestPolicy::default()).unwrap();
        assert!(default_json.get("toolLoop").is_none());
        assert!(default_json.get("inboundTokens").is_none());
        assert!(default_json.get("otlp").is_none());
        assert_eq!(
            serde_json::from_value::<RequestPolicy>(serde_json::json!({})).unwrap(),
            RequestPolicy::default()
        );

        let quota = QuotaLimits {
            allowed_models: vec!["claude-*".into(), "gpt-5.4".into()],
            ..Default::default()
        };
        assert!(quota.allows_model("Claude-Sonnet-4-6"));
        assert!(quota.allows_model("gpt-5.4"));
        assert!(!quota.allows_model("gemini-2.5-pro"));
        assert!(QuotaLimits::default().allows_model("anything"));

        let mut bad_otlp = OtlpExportConfig {
            enabled: true,
            endpoint: "ftp://invalid.invalid".into(),
            ..Default::default()
        };
        assert!(bad_otlp.validate().is_err());
        bad_otlp.endpoint = "https://collector.invalid/v1/traces".into();
        assert!(bad_otlp.validate().is_ok());
        bad_otlp
            .headers
            .insert("Authorization".into(), "Bearer secret".into());
        assert!(bad_otlp.validate().is_ok());
        bad_otlp
            .headers
            .insert("Content-Type".into(), "text/plain".into());
        assert!(bad_otlp.validate().is_err());
        bad_otlp.headers.remove("Content-Type");
        bad_otlp.headers.insert("X-Bad".into(), "非ASCII".into());
        assert!(bad_otlp.validate().is_err());
        bad_otlp.headers.remove("X-Bad");
        bad_otlp.headers.insert("bad\nkey".into(), "ok".into());
        assert!(bad_otlp.validate().is_err());

        let mut loop_policy = ToolLoopPolicy {
            max_consecutive_identical_calls: 1,
            max_consecutive_same_tool: 1,
        };
        loop_policy.normalize();
        assert_eq!(loop_policy.max_consecutive_identical_calls, 2);
        assert_eq!(loop_policy.max_consecutive_same_tool, 2);

        let mut policy = RequestPolicy {
            max_client_retry_after_seconds: 999,
            ..Default::default()
        };
        policy.normalize();
        assert_eq!(policy.max_client_retry_after_seconds, 300);
        policy.max_client_retry_after_seconds = 15;
        assert_eq!(policy.effective_client_retry_after_cap(300.0), 15.0);
        assert_eq!(
            RequestPolicy::default().effective_client_retry_after_cap(300.0),
            300.0
        );
    }
}
