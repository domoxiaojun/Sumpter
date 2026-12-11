//! Optional bounded metadata-only OTLP HTTP/JSON trace span exporter.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use sumpter_core::events::{RuntimeEvent, apple_to_unix_epoch};
use sumpter_core::request_policy::OtlpExportConfig;
use tokio::sync::Notify;

use super::Engine;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OtlpSpanRecord {
    trace_id: String,
    span_id: String,
    name: String,
    start_unix_nanos: u128,
    end_unix_nanos: u128,
    request_id: String,
    status_code: i64,
    duration_ms: i64,
    client_model: Option<String>,
    effective_model: Option<String>,
    endpoint_id: Option<String>,
    client_kind: Option<String>,
    failover: bool,
    succeeded: bool,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
}

impl OtlpSpanRecord {
    fn from_event(event: &RuntimeEvent) -> Self {
        let trace_id = format!(
            "{:016x}{:016x}",
            rand::random::<u64>(),
            rand::random::<u64>()
        );
        let span_id = format!("{:016x}", rand::random::<u64>());
        let method = event.request_method.as_deref().unwrap_or("POST");
        let path = event.request_path.as_deref().unwrap_or("/");
        let name = format!("{method} {path}");
        let end_unix_secs = apple_to_unix_epoch(event.timestamp).max(0.0);
        let end_unix_nanos = (end_unix_secs * 1_000_000_000.0) as u128;
        let duration_nanos = u128::from(event.duration_ms.max(0) as u64).saturating_mul(1_000_000);
        let start_unix_nanos = end_unix_nanos.saturating_sub(duration_nanos);
        let usage = event
            .stream_trace
            .as_ref()
            .and_then(|trace| trace.usage.as_ref());

        Self {
            trace_id,
            span_id,
            name,
            start_unix_nanos,
            end_unix_nanos,
            request_id: event.request_id.clone().unwrap_or_else(|| event.id.clone()),
            status_code: event.status_code,
            duration_ms: event.duration_ms,
            client_model: event.client_model.clone(),
            effective_model: event.effective_model.clone(),
            endpoint_id: event.endpoint_id.clone(),
            client_kind: event.client_kind.map(|kind| kind.as_str().to_string()),
            failover: event.failover,
            succeeded: event.is_succeeded(),
            input_tokens: usage.and_then(|u| u.input_tokens),
            output_tokens: usage.and_then(|u| u.output_tokens),
            cache_read_tokens: usage.and_then(|u| u.cache_read_input_tokens),
        }
    }
}

#[derive(Default)]
pub(super) struct OtlpQueue {
    pending: Mutex<VecDeque<OtlpSpanRecord>>,
    notify: Notify,
}

impl OtlpQueue {
    pub(super) fn enqueue(&self, event: &RuntimeEvent, config: &OtlpExportConfig) {
        if !config.enabled || config.endpoint.trim().is_empty() {
            return;
        }
        let record = OtlpSpanRecord::from_event(event);
        let capacity = (config.queue_capacity as usize).max(1);
        let batch_trigger = (config.max_batch_size as usize).max(1);
        let should_notify = {
            let mut pending = self.pending.lock().unwrap();
            while pending.len() >= capacity {
                pending.pop_front();
            }
            pending.push_back(record);
            pending.len() >= batch_trigger
        };
        if should_notify {
            self.notify.notify_one();
        }
    }

    fn take_batch(&self, max_batch: usize) -> Vec<OtlpSpanRecord> {
        let mut pending = self.pending.lock().unwrap();
        let count = max_batch.max(1).min(pending.len());
        pending.drain(..count).collect()
    }

    fn clear(&self) {
        self.pending.lock().unwrap().clear();
    }

    pub(super) fn wake(&self) {
        self.notify.notify_one();
    }
}

fn otlp_string_attr(key: &str, value: &str) -> Value {
    json!({"key": key, "value": {"stringValue": value}})
}

fn otlp_int_attr(key: &str, value: i64) -> Value {
    json!({"key": key, "value": {"intValue": value.to_string()}})
}

fn otlp_bool_attr(key: &str, value: bool) -> Value {
    json!({"key": key, "value": {"boolValue": value}})
}

fn build_otlp_payload(service_name: &str, spans: &[OtlpSpanRecord]) -> Value {
    let encoded_spans: Vec<Value> = spans
        .iter()
        .map(|span| {
            let mut attributes = vec![
                otlp_string_attr("sumpter.request_id", &span.request_id),
                otlp_int_attr("http.response.status_code", span.status_code),
                otlp_int_attr("sumpter.duration_ms", span.duration_ms),
                otlp_bool_attr("sumpter.failover", span.failover),
            ];
            if let Some(model) = span.client_model.as_deref() {
                attributes.push(otlp_string_attr("gen_ai.request.model", model));
            }
            if let Some(model) = span.effective_model.as_deref() {
                attributes.push(otlp_string_attr("gen_ai.response.model", model));
            }
            if let Some(endpoint_id) = span.endpoint_id.as_deref() {
                attributes.push(otlp_string_attr("sumpter.endpoint_id", endpoint_id));
            }
            if let Some(client_kind) = span.client_kind.as_deref() {
                attributes.push(otlp_string_attr("sumpter.client_kind", client_kind));
            }
            if let Some(tokens) = span.input_tokens.and_then(|v| i64::try_from(v).ok()) {
                attributes.push(otlp_int_attr("gen_ai.usage.input_tokens", tokens));
            }
            if let Some(tokens) = span.output_tokens.and_then(|v| i64::try_from(v).ok()) {
                attributes.push(otlp_int_attr("gen_ai.usage.output_tokens", tokens));
            }
            if let Some(tokens) = span.cache_read_tokens.and_then(|v| i64::try_from(v).ok()) {
                attributes.push(otlp_int_attr("gen_ai.usage.cache_read_tokens", tokens));
            }
            json!({
                "traceId": span.trace_id,
                "spanId": span.span_id,
                "name": span.name,
                "kind": 2,
                "startTimeUnixNano": span.start_unix_nanos.to_string(),
                "endTimeUnixNano": span.end_unix_nanos.to_string(),
                "attributes": attributes,
                "status": {
                    "code": if span.succeeded { 1 } else { 2 }
                }
            })
        })
        .collect();
    json!({
        "resourceSpans": [{
            "resource": {
                "attributes": [otlp_string_attr("service.name", service_name)]
            },
            "scopeSpans": [{
                "scope": {"name": "sumpter"},
                "spans": encoded_spans
            }]
        }]
    })
}

async fn send_otlp_batch(
    client: &reqwest::Client,
    config: &OtlpExportConfig,
    batch: Vec<OtlpSpanRecord>,
) {
    if batch.is_empty() || !config.enabled || config.endpoint.trim().is_empty() {
        return;
    }
    let payload = build_otlp_payload(&config.service_name, &batch);
    let Ok(body) = serde_json::to_vec(&payload) else {
        return;
    };
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    for (name, value) in &config.headers {
        if let (Ok(header_name), Ok(header_value)) = (
            HeaderName::from_bytes(name.trim().as_bytes()),
            HeaderValue::from_str(value.trim()),
        ) {
            headers.insert(header_name, header_value);
        }
    }
    match client
        .post(config.endpoint.trim())
        .headers(headers)
        .body(body)
        .send()
        .await
    {
        Ok(resp) if !resp.status().is_success() => {
            tracing::warn!(status = %resp.status(), "OTLP 导出返回非成功 HTTP 状态");
        }
        Err(error) => {
            let sanitized =
                sumpter_core::config::redact_url_userinfo_in_text(&error.without_url().to_string());
            tracing::warn!("OTLP 导出请求失败: {sanitized}");
        }
        Ok(_) => {}
    }
}

async fn flush_otlp_batches(
    client: &reqwest::Client,
    engine: &Engine,
    otlp: &Arc<OtlpQueue>,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) {
    loop {
        if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            break;
        }
        let cfg = engine.config().request_policy.otlp.clone();
        if !cfg.enabled || cfg.endpoint.trim().is_empty() {
            otlp.clear();
            break;
        }
        let batch = otlp.take_batch(cfg.max_batch_size as usize);
        if batch.is_empty() {
            break;
        }
        if let Some(token) = cancel {
            tokio::select! {
                _ = token.cancelled() => break,
                _ = send_otlp_batch(client, &cfg, batch) => {}
            }
        } else {
            send_otlp_batch(client, &cfg, batch).await;
        }
    }
}

impl Engine {
    /// Start background batched OTLP HTTP/JSON trace export when enabled in
    /// `requestPolicy.otlp`; flushes remaining spans up to 2s on shutdown.
    pub fn spawn_otlp_exporter(&self) {
        let client = match reqwest::Client::builder()
            .use_rustls_tls()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .no_proxy()
            .build()
        {
            Ok(client) => client,
            Err(error) => {
                tracing::warn!("初始化 OTLP HTTP 客户端失败，跳过导出: {error}");
                return;
            }
        };
        let engine = self.clone();
        let otlp = Arc::clone(&self.inner.otlp);
        let shutdown = self.inner.shutdown.clone();
        let task_guard = self.track_background_task();
        let handle = tokio::spawn(async move {
            let _task_guard = task_guard;
            loop {
                let otlp_cfg = engine.config().request_policy.otlp.clone();
                if !otlp_cfg.enabled || otlp_cfg.endpoint.trim().is_empty() {
                    otlp.clear();
                    tokio::select! {
                        _ = shutdown.cancelled() => break,
                        _ = otlp.notify.notified() => {}
                    }
                    continue;
                }
                let flush_secs = otlp_cfg.flush_interval_seconds.clamp(1, 60);
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = otlp.notify.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(u64::from(flush_secs))) => {}
                }
                if shutdown.is_cancelled() {
                    break;
                }
                flush_otlp_batches(&client, &engine, &otlp, Some(&shutdown)).await;
            }
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                flush_otlp_batches(&client, &engine, &otlp, None),
            )
            .await;
        });
        self.inner.background_tasks.lock().unwrap().push(handle);
    }
}

#[cfg(test)]
mod tests {
    use sumpter_core::events::{
        ClientKind, KIND_CLIENT, ResponseUsage, StreamTrace, unix_to_apple_epoch,
    };

    use super::*;

    fn synthetic_client_event(id: &str) -> RuntimeEvent {
        RuntimeEvent {
            inbound_token: None,
            request_kind: None,
            client_attribution: None,
            request_trace: None,
            source_ip: None,
            session_source: None,
            hook_event: None,
            cache_read: None,
            client_kind: Some(ClientKind::ClaudeCode),
            client_variant: None,
            agent_role: None,
            agent_name: None,
            parent_thread_id: None,
            parent_turn_id: None,
            root_turn_id: None,
            codex_metadata: None,
            client_declared: None,
            grok_metadata: None,
            client_model: Some("claude-sonnet-4-6".into()),
            source_format: None,
            target_format: None,
            route_mode: None,
            transport: None,
            duration_ms: 250,
            effective_model: Some("claude-sonnet-4-6".into()),
            endpoint_id: Some("ep-a".into()),
            endpoint_name: None,
            model_group_id: None,
            model_group_name: None,
            failover: false,
            feature_rule_id: None,
            failure_detail: None,
            failure_kind: None,
            failure_phase: None,
            id: id.into(),
            kind: KIND_CLIENT.into(),
            message: None,
            tool_calls: None,
            outcome: Some(sumpter_core::events::RuntimeEventOutcome::Succeeded),
            phase: Some(sumpter_core::events::RuntimeEventPhase::Completed),
            request_purpose: None,
            request_id: Some(format!("req_{id}")),
            request_method: Some("POST".into()),
            request_path: Some("/v1/messages".into()),
            route_intent: None,
            session_id: None,
            sticky_key: None,
            status_code: 200,
            timestamp: unix_to_apple_epoch(1_750_000_000.0),
            ttfb_ms: None,
            upstream_duration_ms: None,
            upstream_ttfb_ms: None,
            stream_trace: Some(StreamTrace {
                output_span_ms: None,
                output_batch_count: None,
                reasoning_output_observed: None,
                server_tool_pause_ms: None,
                provider_response_duration_ms: None,
                tool_calls_truncated: false,
                cache_read_evidence: None,
                chunk_count: Some(2),
                bytes_received: Some(128),
                max_chunk_gap_ms: None,
                last_chunk_at_ms: None,
                terminal_event: None,
                usage: Some(ResponseUsage {
                    input_tokens: Some(120),
                    output_tokens: Some(40),
                    cache_read_input_tokens: Some(30),
                    cache_creation_input_tokens: None,
                    reasoning_tokens: None,
                }),
                stop_reason: None,
                websocket_trace: None,
            }),
            timeout_ms: None,
            upstream_host: None,
            upstream_model: None,
            upstream_request_id: None,
            upstream_status_code: None,
        }
    }

    #[test]
    fn otlp_queue_respects_enabled_flag_capacity_and_unix_nanos_payload() {
        let queue = OtlpQueue::default();
        let disabled = OtlpExportConfig::default();
        queue.enqueue(&synthetic_client_event("1"), &disabled);
        assert!(queue.take_batch(10).is_empty());

        let enabled = OtlpExportConfig {
            enabled: true,
            endpoint: "https://collector.invalid/v1/traces".into(),
            service_name: "sumpter-test".into(),
            queue_capacity: 2,
            ..Default::default()
        };
        queue.enqueue(&synthetic_client_event("a"), &enabled);
        queue.enqueue(&synthetic_client_event("b"), &enabled);
        queue.enqueue(&synthetic_client_event("c"), &enabled);
        let batch = queue.take_batch(10);
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0].request_id, "req_b");
        assert_eq!(batch[1].request_id, "req_c");
        assert_eq!(batch[0].start_unix_nanos, 1_749_999_999_750_000_000_u128);
        assert_eq!(batch[0].end_unix_nanos, 1_750_000_000_000_000_000_u128);

        let payload = build_otlp_payload(&enabled.service_name, &batch);
        assert_eq!(
            payload["resourceSpans"][0]["resource"]["attributes"][0]["value"]["stringValue"],
            json!("sumpter-test")
        );
        let span0 = &payload["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(span0["traceId"].as_str().unwrap().len(), 32);
        assert_eq!(span0["spanId"].as_str().unwrap().len(), 16);
        assert_eq!(span0["status"]["code"], json!(1));
    }
}
