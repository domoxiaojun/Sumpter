//! 引擎行为测试:FakeTransport 脚本化上游,对照 docs/architecture.md §8 的核心条目。

#[path = "../../../../tests/contracts/client_attribution.rs"]
mod client_attribution;
#[path = "../../../../tests/contracts/compressed_response.rs"]
mod compressed_response;
#[path = "../../../../tests/contracts/conversation.rs"]
mod conversation;
#[path = "../../../../tests/contracts/design_safety.rs"]
mod design_safety;
#[path = "../../../../tests/contracts/disabled_binding_failover.rs"]
mod disabled_binding_failover;
#[path = "../../../../tests/contracts/gemini.rs"]
mod gemini;
#[path = "../../../../tests/contracts/inbound_tokens.rs"]
mod inbound_tokens;
#[path = "../../../../tests/contracts/model_scope.rs"]
mod model_scope;
#[path = "../../../../tests/contracts/pi.rs"]
mod pi;
#[path = "../../../../tests/contracts/request_policy.rs"]
mod request_policy;
#[path = "../../../../tests/contracts/request_size.rs"]
mod request_size;
#[path = "../../../../tests/contracts/response_observation_edges.rs"]
mod response_observation_edges;
#[path = "../../../../tests/contracts/review_fixes.rs"]
mod review_fixes;
#[path = "../../../../tests/contracts/round_robin.rs"]
mod round_robin;
#[path = "../../../../tests/contracts/security_ingress.rs"]
mod security_ingress;
#[path = "../../../../tests/contracts/source_ip.rs"]
mod source_ip;
#[path = "../../../../tests/contracts/stream_error_retry.rs"]
mod stream_error_retry;
#[path = "../../../../tests/contracts/tool_bridge.rs"]
mod tool_bridge;

include!("../../../../tests/contracts/engine_shared.rs");

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};
use sumpter_core::config::*;
use sumpter_core::events::{
    ClientKind, RuntimeEventOutcome, RuntimeEventPhase, RuntimeFailureKind, RuntimeFailurePhase,
};
use sumpter_linux_adapter::engine::Engine;
use sumpter_linux_adapter::outbound::{
    OutboundRequest, TransportError, UpstreamResponse, UpstreamTransport,
};
use sumpter_linux_adapter::server;
use tokio::io::AsyncWriteExt;

// 基建
// ---------------------------------------------------------------------------

fn engine_with_transport(config: AppConfig, transport: Arc<dyn UpstreamTransport>) -> Engine {
    Engine::new(config, None, transport)
}

fn temp_config_dir(tag: &str) -> sumpter_core::config_store::ConfigDir {
    let root = std::env::temp_dir().join(format!(
        "sumpter-linux-engine-{tag}-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    let _ = std::fs::remove_dir_all(&root);
    sumpter_core::config_store::ConfigDir::new(root)
}

fn engine_with_dir(
    config: AppConfig,
    dir: sumpter_core::config_store::ConfigDir,
    fake: Arc<FakeTransport>,
) -> Engine {
    Engine::new(config, Some(dir), fake)
}

#[test]
fn explicit_capture_clear_recovers_from_corrupt_snapshot() {
    let dir = temp_config_dir("capture-corrupt-clear");
    dir.ensure_exists().unwrap();
    std::fs::write(dir.root.join("diagnostic_capture.json"), b"{broken").unwrap();
    let engine = Engine::new(
        two_endpoint_config(),
        Some(dir.clone()),
        FakeTransport::new(),
    );
    assert!(engine.diagnostic_capture_export_file().is_err());

    engine.clear_diagnostic_capture().unwrap();

    let snapshot = dir.load_diagnostic_capture().expect("DELETE 应重建空快照");
    assert!(snapshot.records.is_empty());
    assert!(!snapshot.enabled);
    assert!(
        engine
            .diagnostic_capture_index()
            .get("records")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
    );
    let _ = std::fs::remove_dir_all(dir.root);
}

#[cfg(unix)]
#[test]
fn capture_export_rejects_symbolic_link() {
    use std::os::unix::fs::symlink;

    let dir = temp_config_dir("capture-export-symlink");
    dir.ensure_exists().unwrap();
    let target = dir.root.join("unrelated.json");
    std::fs::write(
        &target,
        serde_json::to_vec(&sumpter_core::events::DiagnosticCaptureSnapshot::default()).unwrap(),
    )
    .unwrap();
    symlink(&target, dir.root.join("diagnostic_capture.json")).unwrap();
    let engine = Engine::new(
        two_endpoint_config(),
        Some(dir.clone()),
        FakeTransport::new(),
    );

    assert!(engine.diagnostic_capture_export_file().is_err());

    let _ = std::fs::remove_dir_all(dir.root);
}

/// 事件消息词表前缀清单(docs/architecture.md §5.1)。
/// 与 Swift 侧 `RuntimeEventPresentationTests` 的清单互钉:两边不同步会各自红。
const MESSAGE_TOKEN_PREFIXES: &[&str] = &[
    "bridge ",
    "passthrough ",
    "inbound_convert_failed: ",
    "deferred_rounds ",
    "unmatched_no_tools",
    "timeout",
    "connection failed: ",
    "invalid response: ",
    "stream interrupted: ",
    "client_disconnected",
    "client_connection_closed",
    "upstream_retryable_status",
    "all endpoints failed",
    "inbound_auth_required",
    "openai_tools_unsupported",
    "body is not JSON",
    "body is not an object",
    "anthropic request shape invalid",
    "no Provider accepts model ",
    "pool not found: ",
    "no enabled endpoint in pool ",
    "feature rule not found: ",
    "no compatible protocol endpoint in pool ",
];

/// 断言快照里所有引擎产出的消息段都在词表内。
fn assert_messages_in_vocabulary(runtime: &sumpter_core::events::RuntimeSnapshot) {
    for event in &runtime.recent_events {
        let Some(message) = &event.message else {
            continue;
        };
        for segment in message.split("; ") {
            assert!(
                MESSAGE_TOKEN_PREFIXES
                    .iter()
                    .any(|p| segment.starts_with(p)),
                "消息段不在词表(docs/architecture.md §5.1): {segment}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[tokio::test]
async fn deferred_all_502_retries_next_round_and_recovers() {
    let fake = FakeTransport::new();
    let mut config = two_endpoint_config();
    config.retry.max_deferred_rounds = 2;
    let engine = engine_with(config, fake.clone());
    // 上游真实 HTTP 502 属于统一 retryable 集；整轮失败后经退避进入下一轮。
    fake.push(
        "a.example.com",
        Outcome::Status {
            status: 502,
            headers: vec![],
            chunks: vec![],
        },
    );
    fake.push(
        "b.example.com",
        Outcome::Status {
            status: 502,
            headers: vec![],
            chunks: vec![],
        },
    );
    fake.push("a.example.com", sse_ok(&["data: {\"ok\":1}\n\n"]));

    let (status, response) = call(&engine, loopback(), "/v1/messages", vec![], body()).await;
    assert_eq!(status, 200);
    assert!(String::from_utf8_lossy(&response).contains("ok"));
    assert_eq!(
        fake.requests()
            .iter()
            .map(|request| request.host.as_str())
            .collect::<Vec<_>>(),
        vec!["a.example.com", "b.example.com", "a.example.com"]
    );
}

#[tokio::test]
async fn tcp_client_disconnect_during_retry_backoff_records_499_and_stops() {
    let fake = FakeTransport::new();
    let mut config = two_endpoint_config();
    config.retry.max_deferred_rounds = 0;
    config.retry.max_retry_duration_seconds = 0.0;
    for _ in 0..4 {
        for host in ["a.example.com", "b.example.com"] {
            fake.push(
                host,
                Outcome::Status {
                    status: 503,
                    headers: vec![],
                    chunks: vec![],
                },
            );
        }
    }
    let engine = engine_with(config, fake.clone());
    let (address, server) =
        sumpter_linux_adapter::server::serve(engine.clone(), SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();

    let payload = body();
    let mut request = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
        payload.len()
    )
    .into_bytes();
    request.extend_from_slice(&payload);
    let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
    client.write_all(&request).await.unwrap();
    client.flush().await.unwrap();

    for _ in 0..100 {
        if fake.requests().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fake.requests().len(), 2, "首轮应遍历两个入口并进入退避");
    drop(client);

    let mut cancelled = false;
    for _ in 0..100 {
        let runtime = runtime_of(&engine).await;
        cancelled = runtime.recent_events.iter().any(|event| {
            event.kind == "client"
                && event.status_code == 499
                && event.outcome == Some(RuntimeEventOutcome::Cancelled)
        });
        if cancelled {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(cancelled, "真实 TCP 客户端断开应取消首响应前的重试 future");
    tokio::time::sleep(Duration::from_millis(550)).await;
    assert_eq!(fake.requests().len(), 2, "客户端断开后不得继续下一轮");

    drop(server);
}

#[tokio::test]
async fn all_hard_failures_return_502() {
    let fake = FakeTransport::new();
    let engine = engine_with(two_endpoint_config(), fake.clone());
    fake.push("a.example.com", Outcome::Error("dns fail".into()));
    fake.push("b.example.com", Outcome::Error("reset".into()));
    let (status, resp) = call(&engine, loopback(), "/v1/messages", vec![], body()).await;
    assert_eq!(status, 502);
    let json: Value = serde_json::from_slice(&resp).unwrap();
    assert_eq!(json["error"], "upstream_unavailable");
    assert_eq!(json["failureKind"], "connection_failed");
    assert_eq!(json["failurePhase"], "before_response");
    assert!(json["requestID"].as_str().is_some_and(|id| !id.is_empty()));
    assert!(json.get("upstreamStatusCode").is_none());

    let runtime = runtime_of(&engine).await;
    let client = runtime
        .recent_events
        .iter()
        .find(|event| event.kind == "client")
        .unwrap();
    assert_eq!(client.outcome, Some(RuntimeEventOutcome::Failed));
    assert_eq!(
        client.failure_kind,
        Some(RuntimeFailureKind::ConnectionFailed)
    );
    assert_eq!(
        client.failure_phase,
        Some(RuntimeFailurePhase::BeforeResponse)
    );
    assert_eq!(client.source_format, Some(ProviderProtocol::Anthropic));
    assert_eq!(client.target_format, Some(ProviderProtocol::Anthropic));
    assert_eq!(
        client.route_mode,
        Some(sumpter_core::routing::RouteMode::Native)
    );
    assert_eq!(client.upstream_status_code, None);
    assert_eq!(client.request_id.as_deref(), json["requestID"].as_str());
}

#[tokio::test]
async fn accepted_backfills_client_in_flight_endpoint_attribution() {
    let fake = FakeTransport::new();
    let engine = engine_with(two_endpoint_config(), fake.clone());
    fake.push("a.example.com", Outcome::Gated { status: 200 });

    let response = engine
        .handle_request(loopback(), "POST", "/v1/messages", vec![], body())
        .await;
    assert_eq!(response.status(), 200);

    // 响应头一 accepted,client in-flight 事件就应带上入口归属(此前一直是空,
    // 流式期间只能切「上游」筛选对时间戳)。
    let runtime = runtime_of(&engine).await;
    let client = runtime
        .recent_events
        .iter()
        .find(|e| e.kind == "client")
        .unwrap();
    assert!(client.is_in_flight());
    assert_eq!(client.phase, Some(RuntimeEventPhase::InFlight));
    assert_eq!(client.status_code, 200);
    assert_eq!(client.outcome, None);
    assert_eq!(client.upstream_status_code, Some(200));
    assert!(client.duration_ms >= client.ttfb_ms.unwrap_or_default());
    assert_eq!(client.endpoint_id.as_deref(), Some("a"));
    assert_eq!(client.endpoint_name.as_deref(), Some("a"));
    assert_eq!(client.upstream_host.as_deref(), Some("a.example.com"));
    assert_eq!(client.client_model.as_deref(), Some("claude-opus-5"));
    assert_eq!(client.source_format, Some(ProviderProtocol::Anthropic));
    assert_eq!(client.target_format, Some(ProviderProtocol::Anthropic));
    assert_eq!(
        client.route_mode,
        Some(sumpter_core::routing::RouteMode::Native)
    );
    let upstream = runtime
        .recent_events
        .iter()
        .find(|e| e.kind == "upstream")
        .expect("accepted upstream in-flight event");
    assert_eq!(upstream.source_format, Some(ProviderProtocol::Anthropic));
    assert_eq!(upstream.target_format, Some(ProviderProtocol::Anthropic));
    assert_eq!(
        upstream.route_mode,
        Some(sumpter_core::routing::RouteMode::Native)
    );
    // in-flight upsert 不计数。
    assert_eq!(runtime.client_requests, 0);

    // 流尽后照常完成:归属保留、原地转完成态并计数一次。
    let tx = fake.gate_sender();
    tx.send(Ok(Bytes::from_static(b"data: {\"ok\":1}\n\n")))
        .unwrap();
    drop(tx);
    let mut stream = response.into_body().into_data_stream();
    while let Some(chunk) = stream.next().await {
        chunk.unwrap();
    }
    let runtime = runtime_of(&engine).await;
    let client = runtime
        .recent_events
        .iter()
        .find(|e| e.kind == "client")
        .unwrap();
    assert!(!client.is_in_flight());
    assert_eq!(client.phase, Some(RuntimeEventPhase::Completed));
    assert_eq!(client.status_code, 200);
    assert_eq!(client.endpoint_id.as_deref(), Some("a"));
    assert_eq!(client.source_format, Some(ProviderProtocol::Anthropic));
    assert_eq!(client.target_format, Some(ProviderProtocol::Anthropic));
    assert_eq!(
        client.route_mode,
        Some(sumpter_core::routing::RouteMode::Native)
    );
    let upstream = runtime
        .recent_events
        .iter()
        .find(|e| e.kind == "upstream")
        .expect("completed upstream event");
    assert_eq!(upstream.source_format, Some(ProviderProtocol::Anthropic));
    assert_eq!(upstream.target_format, Some(ProviderProtocol::Anthropic));
    assert_eq!(
        upstream.route_mode,
        Some(sumpter_core::routing::RouteMode::Native)
    );
    assert_eq!(runtime.client_requests, 1);
}

#[tokio::test]
async fn native_endpoint_discards_translated_tool_candidate_before_forwarding() {
    let fake = FakeTransport::new();
    let mut config = two_endpoint_config();
    config.endpoints[0].protocol = EndpointProtocolMode::OpenAI;
    let engine = engine_with(config.normalized(), fake.clone());
    fake.push("b.example.com", sse_ok(&["data: {}\n\n"]));

    let request_body = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-opus-5",
            "messages": [{"role": "user", "content": "x"}],
            "tools": [{"name": "Bash", "input_schema": {}}],
        }))
        .unwrap(),
    );
    let (status, _) = call(&engine, loopback(), "/v1/messages", vec![], request_body).await;
    assert_eq!(status, 200);
    // b 是原生 Anthropic 候选，因此规划阶段完全丢弃桥接候选 a。
    let hosts: Vec<String> = fake.requests().iter().map(|r| r.host.clone()).collect();
    assert_eq!(hosts, vec!["b.example.com"]);
    let runtime = runtime_of(&engine).await;
    assert!(
        !runtime
            .recent_events
            .iter()
            .any(|e| { e.kind == "upstream" && e.endpoint_id.as_deref() == Some("a") })
    );
}

#[tokio::test]
async fn linux_data_plane_has_no_control_or_notify_write_endpoints() {
    let fake = FakeTransport::new();
    let mut config = two_endpoint_config();
    config.listener.auth_token = "secret-inbound".into();
    let engine = engine_with(config, fake.clone());

    // Linux 管理写操作只走固定 loopback Admin listener，数据面无旁路。
    for path in ["/__reset-stats", "/__notify", "/__reload"] {
        let (status, _) = call(&engine, loopback(), path, vec![], Bytes::new()).await;
        assert_eq!(status, 404, "{path} 应在 Linux 数据面不存在");
    }

    // 已配置入站 Token 时，环回也不能免凭据读取状态。
    let (status, denied) = call(&engine, loopback(), "/__status", vec![], Bytes::new()).await;
    assert_eq!(status, 401);
    assert_eq!(
        serde_json::from_slice::<Value>(&denied).unwrap()["error"],
        "inbound_auth_required"
    );
    let (status, resp) = call(
        &engine,
        loopback(),
        "/__status",
        vec![("x-api-key".into(), "secret-inbound".into())],
        Bytes::new(),
    )
    .await;
    assert_eq!(status, 200);
    let json: Value = serde_json::from_slice(&resp).unwrap();
    assert_eq!(json["running"], json!(true));
    assert_eq!(json["endpoints"], json!(2));
    assert_eq!(json["listener"]["authToken"], "***");
    assert!(json["runtime"].get("recentEvents").is_none());

    // 非环回 status 403。
    let (status, _) = call(
        &engine,
        Some("10.0.0.9".parse().unwrap()),
        "/__status",
        vec![],
        Bytes::new(),
    )
    .await;
    assert_eq!(status, 403);
}

#[tokio::test]
async fn ingress_preflight_never_polls_rejected_or_bodyless_request_bodies() {
    let fake = FakeTransport::new();
    let mut config = two_endpoint_config();
    config.listener.auth_token = "secret-inbound".into();
    config.listener.allowed_cidrs = vec!["10.0.0.0/8".into()];
    let engine = engine_with(config, fake);
    let external = Some(IpAddr::from([192, 0, 2, 10]));
    let auth = vec![("x-api-key".to_string(), "secret-inbound".to_string())];

    for (remote, path, headers, expected) in [
        (loopback(), "/v1/messages", vec![], 401),
        (external, "/v1/messages", auth, 403),
        (loopback(), "/unknown", vec![], 404),
        (external, "/__status", vec![], 403),
        (external, "/__notify", vec![], 404),
        (loopback(), "/__status", vec![], 401),
        (
            loopback(),
            "/__status",
            vec![("x-api-key".into(), "secret-inbound".into())],
            200,
        ),
    ] {
        let polled = Arc::new(AtomicBool::new(false));
        let response = engine
            .handle_request(
                remote,
                "POST",
                path,
                headers,
                body_with_poll_flag(polled.clone()),
            )
            .await;
        assert_eq!(response.status().as_u16(), expected, "{path}");
        assert!(!polled.load(Ordering::SeqCst), "{path} 不应读取请求体");
    }
}

#[tokio::test]
async fn rejected_requests_record_client_events() {
    // 【Rust 修正回归】鉴权/解析/规划失败必须在事件表可见(Swift 语义)。
    let fake = FakeTransport::new();
    let mut config = two_endpoint_config();
    config.listener.auth_token = "sk-inbound".into();
    let engine = engine_with(config, fake.clone());

    // 入站鉴权失败 → 401 client 事件。
    let (status, _) = call(&engine, loopback(), "/v1/messages", vec![], body()).await;
    assert_eq!(status, 401);

    // 请求体不是 JSON → 400 client 事件。
    let auth = vec![("x-api-key".to_string(), "sk-inbound".to_string())];
    let (status, _) = call(
        &engine,
        loopback(),
        "/v1/messages",
        auth.clone(),
        Bytes::from_static(b"not json"),
    )
    .await;
    assert_eq!(status, 400);

    // 规划失败(没有池承接该模型)→ 400 client 事件,带 clientModel。
    let bad_model = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "gpt-9",
            "messages": [{"role": "user", "content": "x"}],
        }))
        .unwrap(),
    );
    let (status, _) = call(&engine, loopback(), "/v1/messages", auth, bad_model).await;
    assert_eq!(status, 400);

    let runtime = runtime_of(&engine).await;
    let messages: Vec<String> = runtime
        .recent_events
        .iter()
        .filter(|e| e.kind == "client")
        .filter_map(|e| e.message.clone())
        .collect();
    assert!(messages.iter().any(|m| m == "inbound_auth_required"));
    assert!(messages.iter().any(|m| m == "body is not JSON"));
    assert!(
        messages
            .iter()
            .any(|m| m.starts_with("no Provider accepts model"))
    );
    assert_eq!(runtime.client_requests, 3);
    assert_eq!(runtime.client_failures, 3);
    assert!(
        runtime
            .recent_events
            .iter()
            .filter(|event| event.kind == "client")
            .all(|event| {
                event.phase == Some(RuntimeEventPhase::Completed)
                    && event.failure_kind == Some(RuntimeFailureKind::ClientRequestRejected)
                    && event.failure_phase == Some(RuntimeFailurePhase::BeforeResponse)
                    && event.failure_detail.as_deref() == event.message.as_deref()
                    && event.source_format == Some(ProviderProtocol::Anthropic)
                    && event.target_format.is_none()
                    && event.route_mode.is_none()
            }),
        "Anthropic 入站拒绝事件必须结构化标记拒绝原因、保留原详情且不伪造未选择的 target/route"
    );
    let plan_event = runtime
        .recent_events
        .iter()
        .find(|e| {
            e.message
                .as_deref()
                .is_some_and(|m| m.starts_with("no Provider accepts model"))
        })
        .unwrap();
    assert_eq!(plan_event.client_model.as_deref(), Some("gpt-9"));
    assert_messages_in_vocabulary(&runtime);
}

#[tokio::test]
async fn rejected_requests_preserve_codex_metadata() {
    let fake = FakeTransport::new();
    let mut config = two_endpoint_config();
    config.listener.auth_token = "sk-inbound".into();
    let engine = engine_with(config, fake);
    let headers = vec![(
        "x-codex-turn-metadata".to_string(),
        r#"{"thread_id":"thread-rejected","turn_id":"turn-rejected","subagent_kind":"thread_spawn"}"#.to_string(),
    )];

    // 请求体故意无效：鉴权先拒绝时仍须把 header-only 元数据写入 client 事件。
    let (status, _) = call(
        &engine,
        loopback(),
        "/v1/responses",
        headers,
        Bytes::from_static(b"not json"),
    )
    .await;
    assert_eq!(status, 401);

    let runtime = runtime_of(&engine).await;
    let event = runtime
        .recent_events
        .iter()
        .find(|event| event.kind == "client" && event.status_code == 401)
        .expect("rejected client event");
    let metadata = event.codex_metadata.as_ref().expect("Codex metadata");
    assert_eq!(metadata.thread_id.as_deref(), Some("thread-rejected"));
    assert_eq!(metadata.turn_id.as_deref(), Some("turn-rejected"));
    assert_eq!(metadata.subagent_kind.as_deref(), Some("thread_spawn"));
    assert_eq!(event.source_format, Some(ProviderProtocol::OpenAIResponses));
    assert_eq!(event.target_format, None);
    assert_eq!(event.route_mode, None);
}

// ---------------------------------------------------------------------------
// 分类器 / WebFetch / WebSearch 指纹 × 协议覆盖(feature rule target.protocol)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn webfetch_rule_bridges_on_openai() {
    // WebFetch 指纹无 tools → openai 桥可用。
    let fake = FakeTransport::new();
    let mut config = two_endpoint_config();
    config.endpoints[0].protocol = EndpointProtocolMode::Auto;
    config.endpoints[1].enabled = false;
    config.feature_rules = vec![rule(
        "webfetch",
        RequestKind::WebFetch,
        "qwen-wf",
        Some(ProviderProtocol::OpenAI),
    )];
    let engine = engine_with(config.normalized(), fake.clone());
    fake.push(
        "a.example.com",
        sse_ok(&[
            "data: {\"choices\":[{\"delta\":{\"content\":\"summary\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ]),
    );
    let (status, _) = call(
        &engine,
        loopback(),
        "/v1/messages",
        vec![],
        webfetch_body("claude-opus-5"),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(fake.requests()[0].path, "/v1/chat/completions");
    let runtime = runtime_of(&engine).await;
    let client = runtime
        .recent_events
        .iter()
        .find(|e| e.kind == "client")
        .unwrap();
    assert_eq!(
        client.request_purpose,
        Some(sumpter_core::routing::RequestPurpose::WebFetch)
    );
    assert_eq!(client.feature_rule_id.as_deref(), Some("webfetch"));
}

#[tokio::test]
async fn unknown_path_404_shape() {
    let fake = FakeTransport::new();
    let engine = engine_with(two_endpoint_config(), fake);
    let (status, resp) = call(&engine, loopback(), "/v1/unknown", vec![], Bytes::new()).await;
    assert_eq!(status, 404);
    let json: Value = serde_json::from_slice(&resp).unwrap();
    assert_eq!(json["error"], "not_found");
    assert_eq!(json["path"], "/v1/unknown");
}

#[tokio::test]
async fn sticky_prefers_last_successful_group() {
    let fake = FakeTransport::new();
    let mut config = two_endpoint_config();
    config.endpoints[0].sticky_group = Some("ga".into());
    config.endpoints[1].sticky_group = Some("gb".into());
    // 0 表示原粘性组首次失败后立即访问备用组。
    config.retry.session_sticky_retries = 0;
    let engine = engine_with(config.normalized(), fake.clone());

    // 第一次:两个组都可能先被试;让两边都备好——首选组 503、另一组 200。
    fake.push(
        "a.example.com",
        Outcome::Status {
            status: 503,
            headers: vec![],
            chunks: vec![],
        },
    );
    fake.push("b.example.com", sse_ok(&["data: {}\n\n"]));
    // 若哈希起点是 b:b 直接 200,a 剧本不消耗。
    let (status, _) = call(&engine, loopback(), "/v1/messages", vec![], body()).await;
    assert_eq!(status, 200);
    let succeeded_host = fake.requests().last().unwrap().host.clone();

    // 第二次同会话:应直接粘住上次成功的组(首个出站就是它)。
    fake.push(&succeeded_host, sse_ok(&["data: {}\n\n"]));
    let before = fake.requests().len();
    let (status, _) = call(&engine, loopback(), "/v1/messages", vec![], body()).await;
    assert_eq!(status, 200);
    let requests = fake.requests();
    assert_eq!(requests.len(), before + 1, "粘住后应一次命中,不再遍历");
    assert_eq!(requests.last().unwrap().host, succeeded_host);
}

#[tokio::test]
async fn priority_failover_does_not_create_account_cooldown_for_next_session() {
    let fake = FakeTransport::new();
    let mut config = two_endpoint_config();
    config.endpoints[0].sticky_group = Some("agent-1".into());
    config.endpoints[0].priority = 0;
    config.endpoints[1].sticky_group = Some("agent-2".into());
    config.endpoints[1].priority = 10;
    let engine = engine_with(config.normalized(), fake.clone());

    fake.push(
        "a.example.com",
        Outcome::Status {
            status: 503,
            headers: vec![],
            chunks: vec![],
        },
    );
    fake.push("b.example.com", sse_ok(&["data: {}\n\n"]));
    assert_eq!(
        call(
            &engine,
            loopback(),
            "/v1/messages",
            session_header("priority-failover"),
            body()
        )
        .await
        .0,
        200
    );
    assert_eq!(
        fake.requests()
            .iter()
            .map(|request| request.host.as_str())
            .collect::<Vec<_>>(),
        vec!["a.example.com", "b.example.com"]
    );

    // A 503 cools the endpoint+model pair. The next session therefore starts
    // at the healthy B entry instead of immediately hammering A again.
    fake.push("b.example.com", sse_ok(&["data: {}\n\n"]));
    assert_eq!(
        call(
            &engine,
            loopback(),
            "/v1/messages",
            session_header("priority-next"),
            body()
        )
        .await
        .0,
        200
    );
    assert_eq!(fake.requests().last().unwrap().host, "b.example.com");
}

#[tokio::test]
async fn claude_session_assignment_survives_request_error_context_change_and_restart() {
    let fake = FakeTransport::new();
    let mut config = two_endpoint_config();
    config.endpoints[0].sticky_group = Some("ga".into());
    config.endpoints[1].sticky_group = Some("gb".into());
    let config = config.normalized();
    let dir = temp_config_dir("sticky-restart");
    let header = vec![("X-Claude-Code-Session-Id".into(), "s0".into())];
    let first_body = body();
    let compacted_body = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-opus-5",
            "system": "compacted system changed",
            "messages": [{"role": "user", "content": "summary replaced the first message"}],
            "stream": true
        }))
        .unwrap(),
    );

    let engine = Engine::new(config.clone(), Some(dir.clone()), fake.clone());
    // 新会话按主池优先级/配置顺序从 a 开始；400 属于请求错误，不得迁移。
    fake.push(
        "a.example.com",
        Outcome::Status {
            status: 400,
            headers: vec![],
            chunks: vec![],
        },
    );
    assert_eq!(
        call(
            &engine,
            loopback(),
            "/v1/messages",
            header.clone(),
            first_body.clone()
        )
        .await
        .0,
        400
    );
    engine.flush_session_affinity().unwrap();
    let persisted = std::fs::read_to_string(dir.session_affinity_path()).unwrap();
    assert!(!persisted.contains("s0"), "原始 session ID 不得落盘");

    // 即使首次没有成功，重启 Engine 并改变上下文仍应直接命中 a，不尝试 b。
    let restarted = Engine::new(config, Some(dir.clone()), fake.clone());
    fake.push("a.example.com", sse_ok(&["data: {}\n\n"]));
    let before = fake.requests().len();
    assert_eq!(
        call(
            &restarted,
            loopback(),
            "/v1/messages",
            header,
            compacted_body
        )
        .await
        .0,
        200
    );
    let requests = fake.requests();
    assert_eq!(requests.len(), before + 1);
    assert_eq!(requests.last().unwrap().host, "a.example.com");
    let _ = std::fs::remove_dir_all(dir.root);
}

#[tokio::test]
async fn explicit_402_moves_session_once_then_sticks_to_replacement() {
    let fake = FakeTransport::new();
    let mut config = two_endpoint_config();
    config.endpoints[0].sticky_group = Some("ga".into());
    config.endpoints[1].sticky_group = Some("gb".into());
    // 0 表示首次失败后切换；验证 CAS 本身:兜底成功立即迁移并粘住替代者。
    config.retry.session_sticky_retries = 0;
    let engine = engine_with(config.normalized(), fake.clone());
    let session_id = stable_session("moves");
    let header = session_header(&session_id);

    fake.push(
        "a.example.com",
        Outcome::Status {
            status: 402,
            headers: vec![],
            chunks: vec![],
        },
    );
    fake.push("b.example.com", sse_ok(&["data: {}\n\n"]));
    assert_eq!(
        call(&engine, loopback(), "/v1/messages", header.clone(), body())
            .await
            .0,
        200
    );
    assert_eq!(
        fake.requests()
            .iter()
            .map(|request| request.host.as_str())
            .collect::<Vec<_>>(),
        vec!["a.example.com", "b.example.com"]
    );

    fake.push("b.example.com", sse_ok(&["data: {}\n\n"]));
    let before = fake.requests().len();
    assert_eq!(
        call(&engine, loopback(), "/v1/messages", header, body())
            .await
            .0,
        200
    );
    let requests = fake.requests();
    assert_eq!(requests.len(), before + 1);
    assert_eq!(requests.last().unwrap().host, "b.example.com");
}

#[tokio::test]
async fn sticky_group_retries_within_request_then_rebinds_immediately() {
    let fake = FakeTransport::new();
    let mut config = two_endpoint_config();
    config.endpoints[0].sticky_group = Some("ga".into());
    config.endpoints[1].sticky_group = Some("gb".into());
    config.retry.session_sticky_retries = 2;
    let engine = engine_with(config.normalized(), fake.clone());
    let session_id = stable_session("same-request-retries");
    let header = session_header(&session_id);

    // 同一个请求内:ga 首次尝试 + 2 次重试全部失败,之后才访问 gb。
    for _ in 0..3 {
        fake.push(
            "a.example.com",
            Outcome::Status {
                status: 503,
                headers: vec![],
                chunks: vec![],
            },
        );
    }
    fake.push("b.example.com", sse_ok(&["data: {}\n\n"]));
    assert_eq!(
        call(&engine, loopback(), "/v1/messages", header.clone(), body())
            .await
            .0,
        200
    );
    assert_eq!(
        fake.requests()
            .iter()
            .map(|request| request.host.as_str())
            .collect::<Vec<_>>(),
        vec![
            "a.example.com",
            "a.example.com",
            "a.example.com",
            "b.example.com"
        ]
    );

    // 备用入口成功后立即成为该会话的粘性归属。
    fake.push("b.example.com", sse_ok(&["data: {}\n\n"]));
    let before = fake.requests().len();
    assert_eq!(
        call(&engine, loopback(), "/v1/messages", header.clone(), body())
            .await
            .0,
        200
    );
    let requests = fake.requests();
    assert_eq!(requests.len(), before + 1);
    assert_eq!(requests.last().unwrap().host, "b.example.com");
}

#[tokio::test]
async fn responses_inbound_bridges_tools_and_passes_client_ua() {
    let fake = FakeTransport::new();
    let chunks = anthropic_tool_sse();
    fake.push(
        "a.example.com",
        sse_ok(&chunks.iter().map(String::as_str).collect::<Vec<_>>()),
    );
    let engine = engine_with(two_endpoint_config(), fake.clone());
    let body = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-opus-5",
            "instructions": "you are codex",
            "input": [{"type": "message", "role": "user",
                       "content": [{"type": "input_text", "text": "ls"}]}],
            "tools": [{"type": "function", "name": "shell",
                       "parameters": {"type": "object"}}],
            "stream": true,
        }))
        .unwrap(),
    );
    let headers = vec![
        ("User-Agent".to_string(), "codex_cli_rs/0.5.0".to_string()),
        ("session_id".to_string(), "codex-session-1".to_string()),
        (
            "x-codex-turn-metadata".to_string(),
            r#"{"thread_id":"thread-accepted","turn_id":"turn-accepted","subagent_kind":"thread_spawn"}"#.to_string(),
        ),
    ];
    let response = engine
        .handle_request(loopback(), "POST", "/v1/responses", headers, body)
        .await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "text/event-stream; charset=utf-8"
    );
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("event: response.created\n"));
    assert!(text.contains("event: response.output_text.delta\n"));
    assert!(text.contains("event: response.function_call_arguments.delta\n"));
    assert!(text.contains("event: response.completed\n"));
    assert!(text.contains(r#"\"cmd\":[\"ls\"]"#) || text.contains(r#"{\"cmd\":"#));

    // 出站:Anthropic 形状、路径覆写 /v1/messages、tools 保留、UA 透传 codex。
    let recorded = fake.requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].path, "/v1/messages");
    let sent: Value = serde_json::from_slice(&recorded[0].body).unwrap();
    assert_eq!(sent["system"], "you are codex");
    assert_eq!(sent["messages"][0]["content"][0]["text"], "ls");
    assert_eq!(sent["tools"][0]["name"], "shell");
    assert_eq!(sent["stream"], true);
    let ua = recorded[0]
        .headers
        .iter()
        .find(|(n, _)| n == "user-agent")
        .map(|(_, v)| v.clone())
        .unwrap();
    assert_eq!(ua, "codex_cli_rs/0.5.0");
    let runtime = runtime_of(&engine).await;
    for kind in ["client", "upstream"] {
        let event = runtime
            .recent_events
            .iter()
            .find(|event| event.kind == kind)
            .expect("accepted Codex event");
        let metadata = event
            .codex_metadata
            .as_ref()
            .expect("accepted event should retain Codex metadata");
        assert_eq!(metadata.thread_id.as_deref(), Some("thread-accepted"));
        assert_eq!(metadata.turn_id.as_deref(), Some("turn-accepted"));
        assert_eq!(metadata.subagent_kind.as_deref(), Some("thread_spawn"));
        assert_eq!(event.source_format, Some(ProviderProtocol::OpenAIResponses));
        assert_eq!(event.target_format, Some(ProviderProtocol::Anthropic));
        assert_eq!(
            event.route_mode,
            Some(sumpter_core::routing::RouteMode::Translated)
        );
    }
    assert_messages_in_vocabulary(&runtime);
}

/// Grok Build 的客户端产品名仍是 grok-shell；经 Responses 入站时应保留具体来源，
/// 不能被 OpenAI 方言兜底吞成 openai_compat。
#[tokio::test]
async fn client_kind_marks_grok_build_from_shell_user_agent() {
    let fake = FakeTransport::new();
    fake.push(
        "a.example.com",
        sse_ok(&[
            "event: message_start\ndata: {}\n\n",
            "event: message_stop\ndata: {}\n\n",
        ]),
    );
    let engine = engine_with(two_endpoint_config(), fake);
    let response = engine
        .handle_request(
            loopback(),
            "POST",
            "/v1/responses",
            vec![(
                "User-Agent".into(),
                "grok-pager/0.2.119 grok-shell/0.2.119 (macos; aarch64)".into(),
            )],
            Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "claude-opus-5",
                    "input": "hello",
                    "stream": true,
                }))
                .unwrap(),
            ),
        )
        .await;
    assert_eq!(response.status(), 200);
    let _ = axum::body::to_bytes(response.into_body(), usize::MAX).await;

    let runtime = runtime_of(&engine).await;
    for kind in ["client", "upstream"] {
        let event = runtime
            .recent_events
            .iter()
            .find(|event| event.kind == kind)
            .expect("事件");
        assert_eq!(
            event.client_kind,
            Some(ClientKind::GrokBuild),
            "{kind} 事件应记 grok_build"
        );
    }
}

// ---------------------------------------------------------------------------
// 与 macOS 侧对称的共享行为用例(2026-08-22 补齐)。
// 这些行为不含平台差异,两侧必须同时钉死;缺一侧等于该侧无保护。
// ---------------------------------------------------------------------------

#[tokio::test]
async fn client_kind_marks_claude_code_from_user_agent() {
    let fake = FakeTransport::new();
    fake.push("a.example.com", sse_ok(&["data: {}\n\n"]));
    let engine = engine_with(two_endpoint_config(), fake.clone());
    let headers = vec![(
        "user-agent".to_string(),
        "claude-cli/2.1.220 (external, cli)".to_string(),
    )];
    let (status, _) = call(&engine, loopback(), "/v1/messages", headers, body()).await;
    assert_eq!(status, 200);

    let runtime = runtime_of(&engine).await;
    for kind in ["client", "upstream"] {
        let event = runtime
            .recent_events
            .iter()
            .find(|e| e.kind == kind)
            .expect("事件");
        assert_eq!(
            event.client_kind,
            Some(ClientKind::ClaudeCode),
            "{kind} 事件应记 claude_code"
        );
    }
}

#[tokio::test]
async fn client_kind_falls_back_to_inbound_dialect() {
    let fake = FakeTransport::new();
    fake.push("a.example.com", sse_ok(&["data: {}\n\n"]));
    let engine = engine_with(two_endpoint_config(), fake.clone());
    let (status, _) = call(
        &engine,
        loopback(),
        "/v1/messages",
        vec![("user-agent".to_string(), "curl/8.7.1".to_string())],
        body(),
    )
    .await;
    assert_eq!(status, 200);
    let runtime = runtime_of(&engine).await;
    assert_eq!(
        runtime
            .recent_events
            .iter()
            .find(|e| e.kind == "client")
            .unwrap()
            .client_kind,
        Some(ClientKind::Unknown),
        "Anthropic 入站 + 未知 UA = unknown"
    );

    let fake = FakeTransport::new();
    fake.push(
        "a.example.com",
        sse_ok(
            &anthropic_tool_sse()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        ),
    );
    let engine = engine_with(two_endpoint_config(), fake.clone());
    let response = engine
        .handle_request(
            loopback(),
            "POST",
            "/v1/chat/completions",
            vec![("user-agent".to_string(), "curl/8.7.1".to_string())],
            Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "claude-opus-5",
                    "messages": [{"role": "user", "content": "x"}],
                }))
                .unwrap(),
            ),
        )
        .await;
    assert_eq!(response.status(), 200);
    let _ = axum::body::to_bytes(response.into_body(), usize::MAX).await;
    let runtime = runtime_of(&engine).await;
    assert_eq!(
        runtime
            .recent_events
            .iter()
            .find(|e| e.kind == "client")
            .unwrap()
            .client_kind,
        Some(ClientKind::OpenaiCompat),
        "兼容层入站 + 未知 UA = openai_compat"
    );
}

#[tokio::test]
async fn events_separate_logical_model_from_upstream_alias() {
    // 分类器经分流规则打到别名上游:effectiveModel 记逻辑模型,
    // upstreamModel 只记实际出站的中转站别名 —— 两者不再互相顶掉。
    let fake = FakeTransport::new();
    let mut config = two_endpoint_config();
    config.endpoints.push({
        let mut ep = endpoint("relay", "relay.example.com", "sk-relay");
        ep.mappings = vec![ModelMapping {
            metadata_model: None,
            metadata_overrides: None,
            client_pattern: "gpt-5.6-luna".into(),
            context: ContextMode::Standard,
            failover_timeout_seconds: None,
            thinking: ThinkingMode::Passthrough,
            effort: None,
            upstream_model: "provider-luna".into(),
            capabilities: Vec::new(),
        }];
        ep
    });
    config.feature_rules = vec![FeatureRule {
        enabled: true,
        id: "classifier".into(),
        match_: FeatureRuleMatch {
            system_contains: Some(
                "You are a security monitor for autonomous AI coding agents.".into(),
            ),
            ..Default::default()
        },
        name: "Classifier".into(),
        target: FeatureRuleTarget {
            endpoint_id: Some("relay".into()),
            effort: None,
            model: "gpt-5.6-luna".into(),
            protocol_override: None,
        },
    }];
    fake.push(
        "relay.example.com",
        sse_ok(&["data: {\"type\":\"message_stop\"}\n\n"]),
    );
    let engine = engine_with(config.normalized(), fake.clone());
    let request_body = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "claude-haiku-4-5-20251001",
            "system": "You are a security monitor for autonomous AI coding agents.",
            // classifier 指纹:最后一条 user 消息须由 <transcript> 包裹(无 tools 分支)。
            "messages": [{"role": "user", "content": "<transcript>\nls -la\n</transcript>"}],
            "stream": true,
        }))
        .unwrap(),
    );
    let (status, _) = call(&engine, loopback(), "/v1/messages", vec![], request_body).await;
    assert_eq!(status, 200);
    // 出站确实使用了入口映射后的模型名。
    assert_eq!(
        serde_json::from_slice::<Value>(&fake.requests()[0].body).unwrap()["model"],
        "provider-luna"
    );

    let runtime = runtime_of(&engine).await;
    let client = runtime
        .recent_events
        .iter()
        .find(|e| e.kind == "client")
        .expect("client 事件");
    assert_eq!(client.feature_rule_id.as_deref(), Some("classifier"));
    // 逻辑模型 = 规则 target.model;客户端模型 = CC 原始请求模型。
    assert_eq!(
        client.client_model.as_deref(),
        Some("claude-haiku-4-5-20251001")
    );
    assert_eq!(client.effective_model.as_deref(), Some("gpt-5.6-luna"));
    // 上游模型只出现在 upstreamModel,不再顶掉逻辑模型。
    assert_eq!(client.upstream_model.as_deref(), Some("provider-luna"));

    let upstream = runtime
        .recent_events
        .iter()
        .find(|e| e.kind == "upstream")
        .expect("upstream 事件");
    assert_eq!(
        upstream.client_model.as_deref(),
        Some("claude-haiku-4-5-20251001")
    );
    assert_eq!(upstream.feature_rule_id.as_deref(), Some("classifier"));
    assert_eq!(upstream.effective_model.as_deref(), Some("gpt-5.6-luna"));
    assert_eq!(upstream.upstream_model.as_deref(), Some("provider-luna"));
}

#[tokio::test]
async fn legacy_stats_is_ignored_and_preserved_across_requests_and_reset() {
    // admin-api.md 承诺旧 stats.json「不读取、不导入、不写入、不删除」。
    let fake = FakeTransport::new();
    let mut config = two_endpoint_config();
    config.endpoints.truncate(1);
    let dir = temp_config_dir("stats-invalid-protection");
    dir.ensure_exists().unwrap();
    let original = "{broken-stats";
    let archived_stats = dir.config_path().with_file_name("stats.json");
    std::fs::write(&archived_stats, original).unwrap();
    let before = std::fs::metadata(&archived_stats)
        .unwrap()
        .modified()
        .unwrap();
    let engine = engine_with_dir(config.normalized(), dir.clone(), fake.clone());
    assert!(engine.stats_writable());
    assert_eq!(
        engine.runtime_snapshot(),
        sumpter_core::events::RuntimeSnapshot::default()
    );

    fake.push("a.example.com", sse_ok(&["data: {}\n\n"]));
    assert_eq!(
        call(&engine, loopback(), "/v1/messages", vec![], body())
            .await
            .0,
        200
    );
    engine.flush_stats().unwrap();
    engine.reset_runtime().unwrap();
    assert_eq!(std::fs::read_to_string(&archived_stats).unwrap(), original);
    assert_eq!(
        std::fs::metadata(&archived_stats)
            .unwrap()
            .modified()
            .unwrap(),
        before
    );
    let _ = std::fs::remove_dir_all(dir.root);
}

// Model groups extend candidate selection without replacing any retry policy.
