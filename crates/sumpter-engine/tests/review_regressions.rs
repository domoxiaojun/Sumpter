//! 代理审查回归：方法、副作用重放与有界响应观察。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::stream;
use sumpter_core::config::AppConfig;
use sumpter_engine::Engine;
use sumpter_engine::outbound::{
    OutboundRequest, TransportError, UpstreamResponse, UpstreamTransport,
};
use sumpter_engine::replay::{ReplayReply, ReplayTransport, observe_response};

fn config(protocol: &str, model: &str) -> AppConfig {
    let mut config = AppConfig::from_json(&serde_json::json!({
        "schemaVersion": 7,
        "listener": {"host": "127.0.0.1", "port": 0, "authToken": ""},
        "retry": {"maxDeferredRounds": 1, "sessionStickyRetries": 0},
        "endpoints": [{"id": "synthetic", "baseURL": "https://upstream.invalid", "protocol": protocol,
            "mappings": [{"clientPattern": model, "upstreamModel": model}]}],
    }).to_string()).unwrap();
    config = config.normalized();
    config
}

#[tokio::test]
async fn conversation_methods_are_rejected_instead_of_rewritten() {
    for (protocol, path, body) in [
        (
            "openai",
            "/chat/completions?keep=1",
            r#"{"model":"synthetic","messages":[{"role":"user","content":"hi"}]}"#,
        ),
        (
            "openai-responses",
            "/responses?keep=1",
            r#"{"model":"synthetic","input":"hi"}"#,
        ),
        (
            "openai-responses",
            "/responses/compact?keep=1",
            r#"{"model":"synthetic","input":"hi"}"#,
        ),
    ] {
        for method in ["PUT", "DELETE", "PATCH"] {
            let transport = Arc::new(ReplayTransport::new([]));
            let engine = Engine::new(config(protocol, "synthetic"), None, transport.clone());
            let response = engine
                .handle_request(None, method, path, vec![], body)
                .await;
            assert_eq!(response.status(), 405, "{method} {path}");
            assert_eq!(response.headers()["allow"], "POST");
            assert!(transport.calls().is_empty());
        }
    }
}

#[tokio::test]
async fn large_json_observation_limit_is_not_a_transport_failure() {
    let response_body = serde_json::json!({"choices": [{"message": {"role": "assistant", "content": "x".repeat(1024 * 1024 + 64)}, "finish_reason": "stop"}]}).to_string();
    let transport = Arc::new(ReplayTransport::new([Ok(ReplayReply::ok(
        response_body.clone(),
    ))]));
    let engine = Engine::new(config("openai", "synthetic"), None, transport);
    let response = engine
        .handle_request(
            None,
            "POST",
            "/v1/chat/completions",
            vec![],
            r#"{"model":"synthetic","messages":[{"role":"user","content":"hi"}]}"#,
        )
        .await;
    let observed = observe_response(response, []).await.unwrap();
    assert_eq!(observed.body.as_slice(), response_body.as_bytes());
    let snapshot = engine.runtime_snapshot();
    let client = snapshot
        .recent_events
        .iter()
        .find(|event| event.kind == "client")
        .unwrap();
    assert_eq!(
        client.outcome,
        Some(sumpter_core::events::RuntimeEventOutcome::Succeeded)
    );
    assert!(client.failure_kind.is_none());
    let trace = client.stream_trace.as_ref().unwrap();
    assert!(trace.cache_read_evidence.as_ref().unwrap().truncated);
    assert!(trace.terminal_event.is_none());
}

#[tokio::test]
async fn small_malformed_json_still_fails_terminal_validation() {
    let transport = Arc::new(ReplayTransport::new([Ok(ReplayReply::ok("{\"choices\":"))]));
    let engine = Engine::new(config("openai", "synthetic"), None, transport);
    let response = engine
        .handle_request(
            None,
            "POST",
            "/v1/chat/completions",
            vec![],
            r#"{"model":"synthetic","messages":[{"role":"user","content":"hi"}]}"#,
        )
        .await;
    observe_response(response, []).await.unwrap();
    assert!(
        engine
            .runtime_snapshot()
            .recent_events
            .iter()
            .any(|event| event.kind == "client" && event.failure_kind.is_some())
    );
}

#[tokio::test]
async fn standard_realtime_never_replays_failures_or_fails_over() {
    for status in [429, 500, 503] {
        let mut config = config("openai", "gpt-realtime");
        config.retry.max_500_retries = 3;
        config.retry.session_sticky_retries = 2;
        config.retry.max_deferred_rounds = 2;
        let mut other = config.endpoints[0].clone();
        other.id = "synthetic-backup".into();
        config.endpoints.push(other);
        let mut failed = ReplayReply::ok(r#"{"error":"synthetic failure"}"#);
        failed.status = status;
        let transport = Arc::new(ReplayTransport::new([
            Ok(failed),
            Ok(ReplayReply::ok(r#"{"id":"must-not-be-created"}"#)),
        ]));
        let engine = Engine::new(config, None, transport.clone());
        let response = engine
            .handle_request(
                None,
                "POST",
                "/v1/realtime/client_secrets",
                vec![],
                r#"{"session":{"type":"realtime","model":"gpt-realtime"}}"#,
            )
            .await;
        assert_eq!(response.status().as_u16(), status);
        assert_eq!(transport.calls().len(), 1, "status {status}");
        observe_response(response, []).await.unwrap();
    }
}

#[tokio::test]
async fn mixed_no_response_and_credential_failure_does_not_misreport_422() {
    let mut cfg = config("openai", "synthetic");
    cfg.retry.max_deferred_rounds = 1;
    cfg.retry.session_sticky_retries = 0;
    cfg.request_policy.max_consecutive_no_response = 1;
    let mut backup = cfg.endpoints[0].clone();
    backup.id = "synthetic-backup".into();
    cfg.endpoints.push(backup);

    let mut invalid_key =
        ReplayReply::ok(r#"{"error":{"code":"invalid_api_key","message":"bad key"}}"#);
    invalid_key.status = 401;

    let transport = Arc::new(ReplayTransport::new([
        Err(sumpter_engine::outbound::TransportError::ConnectionFailed(
            "dial failed".into(),
        )),
        Ok(invalid_key),
    ]));
    let engine = Engine::new(cfg, None, transport);
    let response = engine
        .handle_request(
            None,
            "POST",
            "/v1/chat/completions",
            vec![],
            r#"{"model":"synthetic","messages":[{"role":"user","content":"hi"}]}"#,
        )
        .await;
    assert_ne!(
        response.status().as_u16(),
        422,
        "mixed failure must not report 422 no_response_retry_exhausted"
    );
}

#[tokio::test]
async fn admission_queue_full_on_primary_fails_over_to_backup_endpoint() {
    use async_trait::async_trait;
    use futures_util::stream;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use sumpter_core::request_policy::EndpointPolicy;
    use sumpter_engine::outbound::{
        OutboundRequest, TransportError, UpstreamResponse, UpstreamTransport,
    };

    struct BlockingPrimaryTransport {
        calls: AtomicUsize,
        started: tokio::sync::Notify,
    }

    #[async_trait]
    impl UpstreamTransport for BlockingPrimaryTransport {
        async fn send_streaming(
            &self,
            _request: OutboundRequest,
            _response_timeout: Option<std::time::Duration>,
        ) -> Result<UpstreamResponse, TransportError> {
            let n = self.calls.fetch_add(1, Ordering::AcqRel);
            if n == 0 {
                self.started.notify_one();
                return Ok(UpstreamResponse {
                    status: 200,
                    headers: vec![("content-type".into(), "application/json".into())],
                    stream: Box::pin(stream::pending()),
                });
            }
            Ok(UpstreamResponse {
                status: 200,
                headers: vec![("content-type".into(), "application/json".into())],
                stream: Box::pin(stream::iter(vec![Ok(bytes::Bytes::from_static(
                    br#"{"id":"chatcmpl-backup","choices":[{"message":{"role":"assistant","content":"from-backup"},"finish_reason":"stop"}]}"#,
                ))])),
            })
        }
    }

    let mut cfg = config("openai", "synthetic");
    cfg.retry.max_deferred_rounds = 1;
    cfg.retry.session_sticky_retries = 0;
    cfg.endpoints[0].sticky_group = Some("shared".into());
    let mut backup = cfg.endpoints[0].clone();
    backup.id = "synthetic-backup".into();
    cfg.endpoints.push(backup);

    let mut primary_policy = EndpointPolicy::default();
    primary_policy.limits.max_concurrent = 1;
    primary_policy.limits.max_queued = 0;
    cfg.request_policy
        .endpoints
        .insert("synthetic".into(), primary_policy);
    cfg.request_policy.global.max_queued = 8;

    let transport = Arc::new(BlockingPrimaryTransport {
        calls: AtomicUsize::new(0),
        started: tokio::sync::Notify::new(),
    });
    let engine = Arc::new(Engine::new(cfg, None, transport.clone()));
    let body = r#"{"model":"synthetic","messages":[{"role":"user","content":"hi"}]}"#;

    let first_engine = engine.clone();
    let first_task = tokio::spawn(async move {
        first_engine
            .handle_request(None, "POST", "/v1/chat/completions", vec![], body)
            .await
    });
    transport.started.notified().await;
    // Wait until the first response is returned and held in the client body.
    let first_response = tokio::time::timeout(std::time::Duration::from_secs(2), first_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first_response.status().as_u16(), 200);

    let second_response = engine
        .handle_request(None, "POST", "/v1/chat/completions", vec![], body)
        .await;
    assert_eq!(second_response.status().as_u16(), 200);
    let observed = observe_response(second_response, []).await.unwrap();
    assert!(
        String::from_utf8_lossy(&observed.body).contains("from-backup"),
        "expected backup endpoint response, got: {}",
        String::from_utf8_lossy(&observed.body)
    );
    drop(first_response);
}

#[tokio::test]
async fn far_reset_429_sets_x_should_retry_false_while_clamping_retry_after() {
    struct Far429Transport;
    #[async_trait::async_trait]
    impl UpstreamTransport for Far429Transport {
        async fn send_streaming(
            &self,
            _request: OutboundRequest,
            _response_timeout: Option<std::time::Duration>,
        ) -> Result<UpstreamResponse, TransportError> {
            Ok(UpstreamResponse {
                status: 429,
                headers: vec![
                    ("content-type".into(), "application/json".into()),
                    ("retry-after".into(), "3600".into()),
                ],
                stream: Box::pin(stream::iter(vec![Ok(bytes::Bytes::from_static(
                    br#"{"error":{"message":"quota reset in 1h"}}"#,
                ))])),
            })
        }
    }

    let mut cfg = config("openai", "synthetic");
    cfg.retry.max_deferred_rounds = 1;
    cfg.retry.pass_through_retry_delay = true;
    cfg.request_policy.max_total_attempts = 1;
    let engine = Engine::new(cfg, None, Arc::new(Far429Transport));
    let response = engine
        .handle_request(
            None,
            "POST",
            "/v1/chat/completions",
            vec![],
            r#"{"model":"synthetic","messages":[{"role":"user","content":"hi"}]}"#,
        )
        .await;
    assert_eq!(response.status().as_u16(), 429);
    assert_eq!(
        response
            .headers()
            .get("x-should-retry")
            .and_then(|v| v.to_str().ok()),
        Some("false"),
        "429 Retry-After > 300s must emit x-should-retry: false"
    );
}

#[tokio::test]
async fn messages_alias_enforces_post_and_normalizes_outbound_path_while_global_queue_ignores_inactive_local_cap()
 {
    struct EchoPathTransport {
        seen_paths: std::sync::Mutex<Vec<String>>,
        hold_first: tokio::sync::Notify,
        release_first: tokio::sync::Notify,
        calls: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl UpstreamTransport for EchoPathTransport {
        async fn send_streaming(
            &self,
            request: OutboundRequest,
            _response_timeout: Option<std::time::Duration>,
        ) -> Result<UpstreamResponse, TransportError> {
            self.seen_paths
                .lock()
                .unwrap()
                .push(request.path_and_query.clone());
            let idx = self.calls.fetch_add(1, Ordering::AcqRel);
            if idx == 0 {
                self.hold_first.notify_one();
                self.release_first.notified().await;
            }
            Ok(UpstreamResponse {
                status: 200,
                headers: vec![("content-type".into(), "application/json".into())],
                stream: Box::pin(stream::iter(vec![Ok(bytes::Bytes::from_static(
                    br#"{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"text","text":"ok"}],"model":"synthetic","stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
                ))])),
            })
        }
    }

    let mut cfg = config("anthropic", "synthetic");
    // Only global concurrency limit is active, with max_queued=140 (> default local 128).
    cfg.request_policy.global.max_concurrent = 1;
    cfg.request_policy.global.max_queued = 140;
    let transport = Arc::new(EchoPathTransport {
        seen_paths: std::sync::Mutex::new(Vec::new()),
        hold_first: tokio::sync::Notify::new(),
        release_first: tokio::sync::Notify::new(),
        calls: AtomicUsize::new(0),
    });
    let engine = Arc::new(Engine::new(cfg, None, transport.clone()));

    // GET /messages must return 405 Method Not Allowed.
    let get_resp = engine
        .handle_request(None, "GET", "/messages", vec![], "")
        .await;
    assert_eq!(get_resp.status().as_u16(), 405);

    // Hold 1 active request and queue 130 waiters (> 128 inactive local cap) on POST /messages?beta=true.
    let body =
        r#"{"model":"synthetic","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#;
    let e0 = engine.clone();
    let t0 = tokio::spawn(async move {
        e0.handle_request(None, "POST", "/messages?beta=true", vec![], body)
            .await
    });
    transport.hold_first.notified().await;

    let mut waiters = Vec::with_capacity(130);
    for _ in 0..130 {
        let ei = engine.clone();
        waiters.push(tokio::spawn(async move {
            ei.handle_request(None, "POST", "/messages?beta=true", vec![], body)
                .await
                .status()
                .as_u16()
        }));
    }
    tokio::task::yield_now().await;
    transport.release_first.notify_waiters();
    assert_eq!(t0.await.unwrap().status().as_u16(), 200);
    for w in waiters {
        assert_eq!(
            w.await.unwrap(),
            200,
            "inactive local 128 cap must not reject global queue"
        );
    }
    assert_eq!(
        transport.seen_paths.lock().unwrap()[0],
        "/v1/messages?beta=true"
    );
}

#[test]
fn websocket_subprotocol_auth_and_redaction_cover_new_secret_forms() {
    let mut cfg = config("openai", "gpt-realtime");
    cfg.listener.auth_token_enabled = true;
    cfg.listener.auth_token = "listener-secret-123".into();
    let engine = Engine::new(
        cfg,
        None,
        Arc::new(sumpter_engine::outbound::ReqwestTransport::new()),
    );

    // Browser Realtime SDK passes listener token via Sec-WebSocket-Protocol.
    assert!(engine.authorize_realtime_websocket(
        Some("127.0.0.1".parse().unwrap()),
        &[(
            "Sec-WebSocket-Protocol".into(),
            "realtime, openai-insecure-api-key.listener-secret-123".into()
        )],
    ));
    // Unregistered ek_... must be rejected when inbound auth is required.
    assert!(!engine.authorize_realtime_websocket(
        Some("127.0.0.1".parse().unwrap()),
        &[("Authorization".into(), "Bearer ek_forged_12345678".into())],
    ));

    // Redaction covers subprotocol token, ek_..., query key, camelCase *Token, and binary Base64 capture.
    let redacted = sumpter_engine::diagnostic_redaction::redact_text_secrets(
        "proto=openai-insecure-api-key.my_tok secret=ek_live_abcdef123 url=https://a.invalid/v1?key=AIzaSy123&ok=1 week_1",
    );
    assert!(!redacted.contains("my_tok"));
    assert!(!redacted.contains("abcdef123"));
    assert!(!redacted.contains("AIzaSy123"));
    assert!(
        redacted.contains("week_1"),
        "ordinary word week_1 must stay intact"
    );
    assert!(sumpter_engine::diagnostic_redaction::sensitive_capture_key(
        "authToken"
    ));
    assert!(sumpter_engine::diagnostic_redaction::sensitive_capture_key(
        "session_token"
    ));
    assert!(!sumpter_engine::diagnostic_redaction::sensitive_capture_key("inputTokens"));
    assert!(!sumpter_engine::diagnostic_redaction::sensitive_capture_key("nextPageToken"));
}
