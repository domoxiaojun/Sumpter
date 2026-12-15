//! Client-facing JSON responses and shared proxy failure rendering.

use super::failure::FailureInfo;
use axum::body::Body;
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::Value;
use sumpter_core::events::RuntimeFailureKind;

pub fn error_response(status: StatusCode, pairs: &[(&str, &str)]) -> Response {
    let mut map = serde_json::Map::new();
    for (k, v) in pairs {
        map.insert((*k).to_string(), Value::String((*v).to_string()));
    }
    let mut response = json_response(status, &Value::Object(map));
    if status == StatusCode::TOO_MANY_REQUESTS {
        response
            .headers_mut()
            .insert("retry-after", HeaderValue::from_static("1"));
    }
    response
}

pub(super) fn method_not_allowed_response(allow: &str) -> Response {
    let mut response = error_response(
        StatusCode::METHOD_NOT_ALLOWED,
        &[("error", "method_not_allowed")],
    );
    if let Ok(value) = HeaderValue::from_str(allow) {
        response.headers_mut().insert("allow", value);
    }
    response
}

#[allow(clippy::too_many_arguments)]
pub(super) fn proxy_failure_response(
    status: StatusCode,
    error: &str,
    request_id: &str,
    failure: &FailureInfo,
    retry_delay_seconds: Option<f64>,
    pass_through_retry_delay: bool,
    max_client_retry_after_seconds: u32,
    far_reset_no_retry: bool,
) -> Response {
    let mut body = serde_json::Map::new();
    body.insert("error".into(), Value::String(error.into()));
    body.insert("requestID".into(), Value::String(request_id.into()));
    body.insert(
        "failureKind".into(),
        Value::String(failure.kind.as_str().into()),
    );
    body.insert(
        "failurePhase".into(),
        Value::String(failure.phase.as_str().into()),
    );
    if let Some(detail) = &failure.detail {
        body.insert("message".into(), Value::String(detail.clone()));
    }
    if let Some(timeout_ms) = failure.timeout_ms {
        body.insert("timeoutMS".into(), Value::Number(timeout_ms.into()));
    }
    if let Some(upstream_status) = failure.upstream_status_code {
        body.insert(
            "upstreamStatusCode".into(),
            Value::Number(upstream_status.into()),
        );
    }
    if let Some(upstream_request_id) = &failure.upstream_request_id {
        body.insert(
            "upstreamRequestID".into(),
            Value::String(upstream_request_id.clone()),
        );
    }
    let configured_retry_delay =
        retry_delay_seconds.filter(|seconds| seconds.is_finite() && *seconds > 0.0);
    let provider_retry_delay = failure
        .retry_after_seconds
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0);
    let retry_delay_seconds = pass_through_retry_delay
        .then(|| {
            matches!(
                failure.kind,
                RuntimeFailureKind::ResponseTimeout
                    | RuntimeFailureKind::ResponseWaitTimeout
                    | RuntimeFailureKind::ConnectionFailed
                    | RuntimeFailureKind::UpstreamHttpStatus
                    | RuntimeFailureKind::EndpointsExhausted
            )
            .then(|| match (configured_retry_delay, provider_retry_delay) {
                (Some(configured), Some(provider)) => Some(configured.max(provider)),
                (Some(configured), None) => Some(configured),
                (None, Some(provider)) => Some(provider),
                (None, None) => None,
            })
            .flatten()
        })
        .flatten()
        .map(|seconds| {
            let cap = if max_client_retry_after_seconds > 0 {
                (max_client_retry_after_seconds as f64).min(super::dispatch::MAX_RETRY_AFTER_SECS)
            } else {
                super::dispatch::MAX_RETRY_AFTER_SECS
            };
            seconds.min(cap)
        });
    if let Some(seconds) = retry_delay_seconds {
        body.insert(
            "retry_delay".into(),
            serde_json::Number::from_f64(seconds)
                .map(Value::Number)
                .unwrap_or(Value::Null),
        );
    }
    let mut response = json_response(status, &Value::Object(body));
    if let Ok(value) = HeaderValue::from_str(request_id) {
        response.headers_mut().insert("x-sumpter-request-id", value);
    }
    if let Some(seconds) = retry_delay_seconds {
        // 标准 Retry-After 只接受整数 delay-seconds；向上取整避免客户端过早重试。
        let delay = seconds.ceil().min(u64::MAX as f64) as u64;
        if let Ok(value) = HeaderValue::from_str(&delay.to_string()) {
            response.headers_mut().insert("retry-after", value);
        }
    }
    // 仅当本次请求的全部尝试均处于超长 429 冷却（>5 分钟）时，才提示 SDK 立即失败，
    // 避免多入口 failover 中存在短冷却候选时被误杀。
    if status == StatusCode::TOO_MANY_REQUESTS && far_reset_no_retry {
        response
            .headers_mut()
            .insert("x-should-retry", HeaderValue::from_static("false"));
    }
    response
}

/// This is a local request-policy rejection, not an upstream HTTP status.
/// Use a terminal 4xx and an explicit retry veto, rather than another retryable 502.
pub(super) fn no_response_failure_response(
    request_id: &str,
    failure: &FailureInfo,
    cooldown_seconds: u64,
) -> Response {
    let mut response = json_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        &serde_json::json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "code": failure.kind.as_str(),
                "message": failure.detail,
            },
            "requestID": request_id,
            "scope": "local",
            "failureKind": failure.kind.as_str(),
            "failurePhase": failure.phase.as_str(),
            "retryable": false,
            "cooldownSeconds": cooldown_seconds,
        }),
    );
    response
        .headers_mut()
        .insert("x-should-retry", HeaderValue::from_static("false"));
    response
        .headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-store"));
    if let Ok(value) = HeaderValue::from_str(request_id) {
        response.headers_mut().insert("x-sumpter-request-id", value);
    }
    response
}

pub fn json_response(status: StatusCode, body: &Value) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", "application/json; charset=utf-8")
        .body(Body::from(serde_json::to_vec(body).unwrap_or_default()))
        .unwrap_or_default()
}

pub fn json_bytes_response(status: StatusCode, body: Vec<u8>) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", "application/json; charset=utf-8")
        .header("cache-control", "no-store")
        .body(Body::from(body))
        .unwrap_or_default()
}
