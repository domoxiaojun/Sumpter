//! 会话协议转换矩阵:四种客户端方言 × 四种上游协议的**原生**与**转换**路径。
//!
//! 一个用例覆盖一个方向,断言真实出站(host/path/auth)与客户端拿到的方言,
//! 而不是只看 HTTP 200 —— 「200 但内容形状不是客户端协议」正是这里要防的回归。
//!
//! 复杂字段语义(图片顺序、工具关联、用量换算、终态细则)留在 core 测试里,
//! 这里只保证接线正确,避免矩阵乘以所有字段。
use super::*;

/// 一个会话协议方向:客户端方言 + 上游协议。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Wire {
    Anthropic,
    Chat,
    Responses,
    Gemini,
}

impl Wire {
    fn mode(self) -> EndpointProtocolMode {
        match self {
            Self::Anthropic => EndpointProtocolMode::Anthropic,
            Self::Chat => EndpointProtocolMode::OpenAI,
            Self::Responses => EndpointProtocolMode::OpenAIResponses,
            Self::Gemini => EndpointProtocolMode::Gemini,
        }
    }

    /// 该方言的入站路径(带模型)。
    fn inbound_path(self, model: &str) -> String {
        match self {
            Self::Anthropic => "/v1/messages".into(),
            Self::Chat => "/v1/chat/completions".into(),
            Self::Responses => "/v1/responses".into(),
            Self::Gemini => format!("/v1beta/models/{model}:streamGenerateContent?alt=sse"),
        }
    }

    /// 该方言的请求体。
    fn body(self) -> Value {
        match self {
            Self::Anthropic => json!({
                "model": "claude-opus-5",
                "system": "instruction-top",
                "max_tokens": 64,
                "messages": [
                    {"role": "user", "content": "hi"},
                    {"role": "system", "content": "instruction-system"},
                    {"role": "developer", "content": [{"type":"text", "text":"instruction-developer"}]}
                ],
                "stream": true,
            }),
            Self::Chat => json!({
                "model": "claude-opus-5",
                "messages": [
                    {"role": "user", "content": "hi"},
                    {"role": "system", "content": "instruction-system"},
                    {"role": "developer", "content": "instruction-developer"}
                ],
                "stream": true,
            }),
            Self::Responses => json!({
                "model": "claude-opus-5",
                "instructions": "instruction-top",
                "input": [
                    {"role":"user", "content":"hi"},
                    {"role":"system", "content":"instruction-system"},
                    {"role":"developer", "content":"instruction-developer"}
                ],
                "stream": true,
            }),
            // Gemini 的模型在 URL 上,请求体里没有。
            Self::Gemini => json!({
                "systemInstruction": {"parts":[{"text":"instruction-system"}, {"text":"instruction-developer"}]},
                "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
            }),
        }
    }

    /// 上游返回该协议的**成功流**。
    fn upstream_stream(self) -> String {
        match self {
            Self::Anthropic => concat!(
                "event: message_start\n",
                "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"model\":\"up\",\"usage\":{\"input_tokens\":3}}}\n\n",
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}\n\n",
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n\n",
            )
            .to_string(),
            Self::Chat => concat!(
                "data: {\"model\":\"up\",\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1}}\n\n",
                "data: [DONE]\n\n",
            )
            .to_string(),
            Self::Responses => concat!(
                "data: {\"type\":\"response.created\",\"response\":{\"model\":\"up\"}}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\n",
            )
            .to_string(),
            Self::Gemini => "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":3,\"candidatesTokenCount\":1,\"totalTokenCount\":4}}\n\n"
            .to_string(),
        }
    }

    /// 客户端期望看到的回包形状里必须出现的事件/字段。
    fn client_marker(self) -> &'static str {
        match self {
            Self::Anthropic => "event: message_stop",
            Self::Chat => "[DONE]",
            Self::Responses => "response.completed",
            Self::Gemini => "\"candidates\"",
        }
    }
}

/// 单入口、固定协议的配置:只保留被转换的那一个方向。
fn single_wire_config(wire: Wire) -> AppConfig {
    let mut config = two_endpoint_config();
    config.endpoints.truncate(1);
    let endpoint = &mut config.endpoints[0];
    endpoint.protocol = wire.mode();
    endpoint.mappings = vec![ModelMapping {
        metadata_model: None,
        metadata_overrides: None,
        client_pattern: "claude-*".into(),
        context: ContextMode::Standard,
        failover_timeout_seconds: None,
        thinking: ThinkingMode::Adaptive,
        effort: None,
        upstream_model: String::new(),
        capabilities: Vec::new(),
    }];
    // Gemini 的目标模型必须是模型 ID。
    if wire == Wire::Gemini {
        endpoint.mappings[0].client_pattern = "claude-opus-5".into();
        endpoint.mappings[0].upstream_model = "gemini-upstream".into();
    }
    config.normalized()
}

async fn run_direction(client: Wire, upstream: Wire) {
    let fake = FakeTransport::new();
    fake.push(
        "a.example.com",
        sse_ok(&[upstream.upstream_stream().as_str()]),
    );
    let engine = engine_with(single_wire_config(upstream), fake.clone());
    let (status, body) = call(
        &engine,
        loopback(),
        &client.inbound_path("claude-opus-5"),
        vec![("content-type".into(), "application/json".into())],
        Bytes::from(serde_json::to_vec(&client.body()).unwrap()),
    )
    .await;
    let rendered = String::from_utf8_lossy(&body).to_string();
    assert_eq!(status, 200, "{client:?} -> {upstream:?} 应成功: {rendered}");
    assert!(
        rendered.contains(client.client_marker()),
        "{client:?} -> {upstream:?} 回包不是客户端方言: {rendered}"
    );

    let recorded = fake.requests();
    assert_eq!(recorded.len(), 1, "{client:?} -> {upstream:?}");
    let sent = &recorded[0];
    assert_eq!(sent.host, "a.example.com");
    let outbound: Value = serde_json::from_slice(&sent.body).unwrap();
    let instructions = match upstream {
        Wire::Anthropic if client == Wire::Anthropic => outbound.to_string(),
        Wire::Anthropic => outbound["system"].to_string(),
        Wire::Chat => outbound["messages"].to_string(),
        Wire::Responses => format!("{} {}", outbound["instructions"], outbound["input"]),
        Wire::Gemini if client == Wire::Gemini => outbound["systemInstruction"].to_string(),
        Wire::Gemini => outbound["system_instruction"].to_string(),
    };
    for marker in ["instruction-system", "instruction-developer"] {
        assert!(
            instructions.contains(marker),
            "{client:?} -> {upstream:?} lost {marker}: {outbound}"
        );
    }
    if client == upstream {
        let expected = client.body();
        for key in [
            "model",
            "system",
            "messages",
            "instructions",
            "input",
            "contents",
            "systemInstruction",
        ] {
            if expected.get(key).is_some() {
                assert_eq!(
                    outbound.get(key),
                    expected.get(key),
                    "native path changed {key}"
                );
            }
        }
    }
    let expected_path = match upstream {
        Wire::Anthropic => "/v1/messages",
        Wire::Chat => "/v1/chat/completions",
        Wire::Responses => "/v1/responses",
        Wire::Gemini if client != Wire::Gemini => "/v1beta/interactions",
        Wire::Gemini => "/v1beta/models/gemini-upstream:streamGenerateContent?alt=sse",
    };
    assert_eq!(
        sent.path, expected_path,
        "{client:?} -> {upstream:?} 出站路径错误"
    );
    if upstream == Wire::Gemini {
        assert!(
            sent.headers
                .iter()
                .any(|(name, _)| name == "x-goog-api-key"),
            "Gemini 目标必须发 Gemini 凭据"
        );
    }
}

const WIRES: [Wire; 4] = [Wire::Anthropic, Wire::Chat, Wire::Responses, Wire::Gemini];

/// 带供应商前缀的入站名、映射名以及 base URL 前缀覆盖所有原生/转换方向。
#[tokio::test]
async fn gateway_model_names_survive_native_and_translated_directions() {
    let client_model = "gateway/models/client-model";
    for client in WIRES {
        for upstream in WIRES {
            let upstream_model = match upstream {
                Wire::Anthropic => "anthropic/claude-opus-5",
                Wire::Chat | Wire::Responses => "xai/grok-4.7",
                Wire::Gemini => "google-vertex-al-ultra/gemini-4-argon",
            };
            let mut config = single_wire_config(upstream);
            let ep = &mut config.endpoints[0];
            ep.mappings[0].client_pattern = client_model.into();
            ep.mappings[0].upstream_model = upstream_model.into();
            ep.base_url = if upstream == Wire::Gemini {
                "https://a.example.com/gateway/models/route/v1beta/".into()
            } else {
                "https://a.example.com/gateway/v1/".into()
            };
            let fake = FakeTransport::new();
            let stream = upstream.upstream_stream();
            fake.push("a.example.com", sse_ok(&[&stream]));
            let engine = engine_with(config, fake.clone());
            let mut input = client.body();
            if client != Wire::Gemini {
                input["model"] = json!(client_model);
            }
            let raw = serde_json::to_vec(&input).unwrap();
            let (status, response) = call(
                &engine,
                loopback(),
                &client.inbound_path(client_model),
                vec![("content-type".into(), "application/json".into())],
                Bytes::from(raw.clone()),
            )
            .await;
            assert_eq!(
                status,
                200,
                "{client:?} -> {upstream:?}: {}",
                String::from_utf8_lossy(&response)
            );
            assert!(String::from_utf8_lossy(&response).contains(client.client_marker()));
            let sent = fake.requests();
            assert_eq!(sent.len(), 1);
            let body: Value = serde_json::from_slice(&sent[0].body).unwrap();
            let expected_path = match upstream {
                Wire::Anthropic => "/gateway/v1/messages".into(),
                Wire::Chat => "/gateway/v1/chat/completions".into(),
                Wire::Responses => "/gateway/v1/responses".into(),
                Wire::Gemini if client != Wire::Gemini => {
                    "/gateway/models/route/v1beta/interactions".into()
                }
                Wire::Gemini => format!(
                    "/gateway/models/route/v1beta/models/{upstream_model}:streamGenerateContent?alt=sse"
                ),
            };
            assert_eq!(sent[0].path, expected_path, "{client:?} -> {upstream:?}");
            if upstream == Wire::Gemini && client == Wire::Gemini {
                assert!(body.get("model").is_none());
                if client == Wire::Gemini {
                    assert_eq!(sent[0].body, raw);
                    assert_eq!(response, stream.as_bytes());
                }
            } else {
                assert_eq!(body["model"], upstream_model);
            }
            let runtime = engine.runtime_snapshot();
            let event = runtime
                .recent_events
                .iter()
                .find(|event| event.kind == "client")
                .unwrap();
            assert!(
                event.is_succeeded(),
                "{client:?} -> {upstream:?}: {event:?}"
            );
        }
    }
}

#[tokio::test]
async fn persistent_effort_survives_native_responses() {
    let fake = FakeTransport::new();
    fake.push(
        "a.example.com",
        sse_ok(&[&Wire::Responses.upstream_stream()]),
    );
    let mut config = single_wire_config(Wire::Responses);
    let mapping = &mut config.endpoints[0].mappings[0];
    mapping.client_pattern = "gpt-6.3-astra".into();
    mapping.upstream_model = mapping.client_pattern.clone();
    mapping.thinking = ThinkingMode::Passthrough;
    let engine = engine_with(config, fake.clone());
    let body = Bytes::from(json!({
        "model":"gpt-6.3-astra", "input":"hi", "stream":true, "reasoning":{"effort":"persistent"}
    }).to_string());
    let (status, _) = call(&engine, loopback(), "/v1/responses", vec![], body.clone()).await;
    assert_eq!(status, 200);
    assert_eq!(fake.requests()[0].body, body);
}

#[tokio::test]
async fn responses_native_only_controls_are_preserved_or_rejected_before_dispatch() {
    let fields = [
        json!({"client_metadata":{"opaque":"PRIVATE_CONTROL"}}),
        json!({"incremental_tools":{"opaque":"PRIVATE_CONTROL"}}),
        json!({"compaction_trigger":{"opaque":"PRIVATE_CONTROL"}}),
        json!({"context_management":[{"type":"compaction"}]}),
        json!({"include":["output.encrypted_content"]}),
        json!({"input":[{"role":"user","content":"hi"},{"type":"compaction_trigger"}]}),
        json!({"input":[{"type":"compaction_trigger"}]}),
        json!({"input":[{"type":"reasoning","encrypted_content":"PRIVATE_CONTROL"}]}),
        json!({"input":[{"role":"assistant","content":[{"type":"output_text","text":"hi","encrypted_content":"PRIVATE_CONTROL"}]}]}),
        json!({"input":[{"role":"user","content":"hi"},{"type":"reasoning","encrypted_content":"PRIVATE_CONTROL"}]}),
    ];
    for extra in fields {
        let mut input = Wire::Responses.body();
        input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        for wire in WIRES {
            let fake = FakeTransport::new();
            let reply = Wire::Responses.upstream_stream();
            if wire == Wire::Responses {
                fake.push("a.example.com", sse_ok(&[&reply]));
            }
            let engine = engine_with(single_wire_config(wire), fake.clone());
            let body = Bytes::from(serde_json::to_vec(&input).unwrap());
            let (status, bytes) =
                call(&engine, loopback(), "/v1/responses", vec![], body.clone()).await;
            if wire == Wire::Responses {
                assert_eq!(status, 200);
                assert_eq!(fake.requests()[0].body, body);
                assert_eq!(&bytes[..], reply.as_bytes());
            } else {
                assert_eq!(status, 400, "{wire:?}: {}", String::from_utf8_lossy(&bytes));
                let error: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(error["error"], "unsupported_field");
                assert_eq!(error["sourceFormat"], "openai-responses");
                assert!(error["field"].as_str().is_some());
                assert!(fake.requests().is_empty());
                let events =
                    serde_json::to_string(&runtime_of(&engine).await.recent_events).unwrap();
                assert!(!events.contains("PRIVATE_CONTROL"));
                assert!(!error.to_string().contains("PRIVATE_CONTROL"));
            }
        }
    }
}

/// 4 条原生路径:同协议进同协议出,走原生面(字节级保真由各协议的原生契约测试覆盖)。
#[tokio::test]
async fn native_directions_stay_on_the_native_surface() {
    for wire in WIRES {
        run_direction(wire, wire).await;
    }
}

/// 12 条转换路径:异协议入口必须经转换面,不能原样透传。
#[tokio::test]
async fn translated_directions_use_the_conversion_surface() {
    for client in WIRES {
        for upstream in WIRES {
            if client == upstream {
                continue;
            }
            run_direction(client, upstream).await;
        }
    }
}

#[tokio::test]
async fn deepseek_cache_hits_reach_native_and_translated_events() {
    use sumpter_core::cache_read::{CacheReadFinality, CacheReadState};

    for client in [Wire::Chat, Wire::Responses] {
        let fake = FakeTransport::new();
        fake.push(
            "a.example.com",
            sse_ok(&[
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1,\"prompt_cache_hit_tokens\":2,\"prompt_cache_miss_tokens\":1}}\n\n",
                "data: [DONE]\n\n",
            ]),
        );
        let engine = engine_with(single_wire_config(Wire::Chat), fake.clone());
        let (status, body) = call(
            &engine,
            loopback(),
            &client.inbound_path("claude-opus-5"),
            vec![("content-type".into(), "application/json".into())],
            Bytes::from(serde_json::to_vec(&client.body()).unwrap()),
        )
        .await;
        assert_eq!(status, 200, "{client:?}");
        assert!(String::from_utf8_lossy(&body).contains(client.client_marker()));
        assert_eq!(fake.requests().len(), 1);

        let runtime = runtime_of(&engine).await;
        for kind in ["client", "upstream"] {
            let event = runtime
                .recent_events
                .iter()
                .find(|event| event.kind == kind)
                .expect("应记录客户端和上游事件");
            assert!(!event.is_in_flight(), "{client:?} {kind}");
            let usage = event
                .stream_trace
                .as_ref()
                .and_then(|trace| trace.usage.as_ref())
                .expect("事件应保留上游用量");
            assert_eq!(usage.input_tokens, Some(3));
            assert_eq!(usage.output_tokens, Some(1));
            assert_eq!(usage.cache_read_input_tokens, Some(2));
            assert_eq!(usage.cache_creation_input_tokens, None);
            let cache = event.cache_read.as_ref().expect("事件应含缓存读取摘要");
            assert_eq!(cache.state, CacheReadState::Hit);
            assert_eq!(cache.read_tokens, Some(2));
            assert_eq!(cache.finality, CacheReadFinality::Confirmed);
        }
    }
}

#[tokio::test]
async fn codex_discovers_and_calls_configured_gemini_models() {
    for upstream in [Wire::Chat, Wire::Responses, Wire::Gemini] {
        let mut config = single_wire_config(upstream);
        config.model_groups = None;
        config.endpoints[0].mappings[0].client_pattern = "gemini-dynamic-review".into();
        config.endpoints[0].mappings[0].upstream_model = "gemini-dynamic-review".into();
        let fake = FakeTransport::new();
        fake.push(
            "a.example.com",
            sse_ok(&[upstream.upstream_stream().as_str()]),
        );
        let engine = engine_with(config.normalized(), fake.clone());
        let (status, models) = call_get(
            &engine,
            loopback(),
            "/v1/models?client_version=0.149.1",
            vec![],
        )
        .await;
        assert_eq!(status, 200);
        let catalog: Value = serde_json::from_slice(&models).unwrap();
        let entry = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["slug"] == "gemini-dynamic-review")
            .expect("Gemini 应在 Codex 目录可见");
        assert_eq!(entry["visibility"], "list");
        let (status, body) = call(
            &engine,
            loopback(),
            "/v1/responses",
            vec![],
            Bytes::from_static(br#"{"model":"gemini-dynamic-review","input":"hi","stream":true}"#),
        )
        .await;
        assert_eq!(
            status,
            200,
            "{upstream:?}: {}",
            String::from_utf8_lossy(&body)
        );
        assert!(String::from_utf8_lossy(&body).contains("response.completed"));
        assert_eq!(fake.requests().len(), 1);
        let expected = match upstream {
            Wire::Chat => "/v1/chat/completions",
            Wire::Responses => "/v1/responses",
            Wire::Gemini => "/v1beta/interactions",
            Wire::Anthropic => unreachable!(),
        };
        assert_eq!(fake.requests()[0].path, expected);
    }
}

/// Gemini 的辅助操作没有会话语义,不进转换面:即便入口是别的协议也不得改写成
/// 会话请求,而是留在原生路径上(或按能力边界拒绝)。
#[tokio::test]
async fn gemini_auxiliary_operations_never_enter_the_conversion_surface() {
    for path in [
        "/v1beta/models/gemini-test:countTokens",
        "/v1beta/models/text-embedding-004:embedContent",
    ] {
        let fake = FakeTransport::new();
        let engine = engine_with(single_wire_config(Wire::Anthropic), fake.clone());
        let (status, _) = call(
            &engine,
            loopback(),
            path,
            vec![("content-type".into(), "application/json".into())],
            Bytes::from_static(b"{\"contents\":[]}"),
        )
        .await;
        // 没有 Gemini 原生入口 → 拒绝;绝不能把 countTokens 改写成会话请求发出去。
        assert_eq!(status, 400, "{path}");
        assert!(fake.requests().is_empty(), "{path} 不得触达上游");
    }
}

#[tokio::test]
async fn unsupported_instruction_blocks_are_rejected_before_dispatch() {
    for target in [Wire::Chat, Wire::Responses, Wire::Gemini] {
        let fake = FakeTransport::new();
        let engine = engine_with(single_wire_config(target), fake.clone());
        let mut body = Wire::Anthropic.body();
        body["messages"][1]["content"] = json!([{"type":"image", "text":"not text"}]);
        let (status, response) = call(
            &engine,
            loopback(),
            "/v1/messages",
            vec![],
            Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await;
        assert_eq!(status, 400, "{target:?}");
        assert!(String::from_utf8_lossy(&response).contains("image"));
        assert!(fake.requests().is_empty());
    }
}

#[tokio::test]
async fn instruction_messages_survive_failover_between_translated_protocols() {
    for first in [Wire::Chat, Wire::Responses, Wire::Gemini] {
        for fallback in [Wire::Chat, Wire::Responses, Wire::Gemini] {
            if first == fallback {
                continue;
            }
            let mut config = single_wire_config(first);
            let mut backup = single_wire_config(fallback).endpoints.remove(0);
            backup.id = "b".into();
            backup.base_url = "https://b.example.com".into();
            backup.priority = 10;
            config.endpoints.push(backup);
            config.retry.session_sticky_retries = 0;
            let fake = FakeTransport::new();
            fake.push(
                "a.example.com",
                Outcome::Status {
                    status: 503,
                    headers: vec![],
                    chunks: vec![],
                },
            );
            fake.push(
                "b.example.com",
                sse_ok(&[fallback.upstream_stream().as_str()]),
            );
            let engine = engine_with(config, fake.clone());
            let (status, body) = call(
                &engine,
                loopback(),
                "/v1/messages",
                vec![],
                Bytes::from(serde_json::to_vec(&Wire::Anthropic.body()).unwrap()),
            )
            .await;
            assert_eq!(status, 200, "{first:?} -> {fallback:?}");
            assert!(String::from_utf8_lossy(&body).contains(Wire::Anthropic.client_marker()));
            let sent = fake.requests();
            assert_eq!(sent.len(), 2);
            assert_eq!(sent[1].host, "b.example.com");
            for request in sent {
                let body = String::from_utf8_lossy(&request.body);
                for marker in [
                    "instruction-top",
                    "instruction-system",
                    "instruction-developer",
                ] {
                    assert!(
                        body.contains(marker),
                        "{first:?} -> {fallback:?} lost {marker}"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn output_speed_keeps_provider_duration_for_batched_tool_arguments() {
    let fake = FakeTransport::new();
    let chunk = concat!(
        "data: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"{\"}\n\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"}\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",",
        "\"created_at\":1700000000,\"completed_at\":1700000009,\"usage\":{\"output_tokens\":434}}}\n\n"
    );
    fake.push(
        "a.example.com",
        Outcome::Status {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            chunks: vec![chunk.as_bytes().to_vec()],
        },
    );
    let engine = engine_with(single_wire_config(Wire::Responses), fake);
    let response = engine
        .handle_request(
            loopback(),
            "POST",
            "/v1/responses",
            vec![("content-type".into(), "application/json".into())],
            Bytes::from(serde_json::to_vec(&Wire::Responses.body()).unwrap()),
        )
        .await;
    assert_eq!(response.status(), 200);
    let mut stream = response.into_body().into_data_stream();
    while let Some(chunk) = stream.next().await {
        chunk.unwrap();
    }
    let runtime = runtime_of(&engine).await;
    let event = runtime
        .recent_events
        .iter()
        .find(|event| event.kind == "client")
        .unwrap();
    assert!(event.is_succeeded());
    let trace = event.stream_trace.as_ref().unwrap();
    assert_eq!(trace.usage.as_ref().unwrap().output_tokens, Some(434));
    assert_eq!(trace.provider_response_duration_ms, Some(9000));
    assert_eq!(trace.output_span_ms, None);
}

#[tokio::test]
async fn output_speed_observes_upstream_deltas_and_rejects_a_single_burst() {
    for burst in [false, true] {
        let fake = FakeTransport::new();
        fake.push("a.example.com", Outcome::GatedSse);
        let engine = engine_with(single_wire_config(Wire::Chat), fake.clone());
        let response = engine
            .handle_request(
                loopback(),
                "POST",
                "/v1/chat/completions",
                vec![("content-type".into(), "application/json".into())],
                Bytes::from(serde_json::to_vec(&Wire::Chat.body()).unwrap()),
            )
            .await;
        assert_eq!(response.status(), 200);
        let tx = fake.gate_sender();
        let mut stream = response.into_body().into_data_stream();
        let delta = "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n";
        let terminal = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":10}}\n\ndata: [DONE]\n\n";
        if burst {
            tx.send(Ok(Bytes::from(format!("{delta}{delta}{terminal}"))))
                .unwrap();
        } else {
            tx.send(Ok(Bytes::from(delta))).unwrap();
            stream.next().await.unwrap().unwrap();
            tokio::time::sleep(Duration::from_millis(150)).await;
            tx.send(Ok(Bytes::from(format!("{delta}{terminal}"))))
                .unwrap();
        }
        drop(tx);
        while let Some(chunk) = stream.next().await {
            chunk.unwrap();
        }
        let runtime = runtime_of(&engine).await;
        let event = runtime
            .recent_events
            .iter()
            .find(|event| event.kind == "client")
            .unwrap();
        assert!(event.is_succeeded());
        let span = event.stream_trace.as_ref().unwrap().output_span_ms;
        if burst {
            assert_eq!(span, None);
        } else {
            assert!(span.unwrap() >= 100);
        }
        let listed =
            sumpter_engine::runtime_store::RuntimeEventListItem::from_change(1, 1, event.clone());
        assert_eq!(listed.output_tokens_per_second.is_some(), !burst);
    }
}

#[tokio::test]
async fn output_speed_deducts_implicit_reasoning_and_retains_streamed_reasoning() {
    for streamed_reasoning in [false, true] {
        let fake = FakeTransport::new();
        fake.push("a.example.com", Outcome::GatedSse);
        let engine = engine_with(single_wire_config(Wire::Responses), fake.clone());
        let response = engine
            .handle_request(
                loopback(),
                "POST",
                "/v1/responses",
                vec![("content-type".into(), "application/json".into())],
                Bytes::from(
                    serde_json::to_vec(&json!({
                        "model": "claude-opus-5",
                        "input": "hi",
                        "stream": true,
                    }))
                    .unwrap(),
                ),
            )
            .await;
        assert_eq!(response.status(), 200);
        let tx = fake.gate_sender();
        let mut stream = response.into_body().into_data_stream();

        let send_and_drain =
            |tx: &tokio::sync::mpsc::UnboundedSender<Result<Bytes, TransportError>>,
             frame: &str| {
                tx.send(Ok(Bytes::from(frame.to_owned()))).unwrap();
            };

        if !streamed_reasoning {
            for text in ["hello ", "world ", "!"] {
                send_and_drain(
                    &tx,
                    &format!(
                        "event: response.output_text.delta\ndata: {}\n\n",
                        json!({"type":"response.output_text.delta","delta":text})
                    ),
                );
                let _ = tokio::time::timeout(Duration::from_secs(2), stream.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                if text != "!" {
                    tokio::time::sleep(Duration::from_millis(65)).await;
                }
            }
        } else {
            for step in ["thinking one ", "thinking two "] {
                send_and_drain(
                    &tx,
                    &format!(
                        "event: response.reasoning_summary_text.delta\ndata: {}\n\n",
                        json!({"type":"response.reasoning_summary_text.delta","delta":step})
                    ),
                );
                let _ = tokio::time::timeout(Duration::from_secs(2), stream.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(65)).await;
            }
            for text in ["answer ", "done"] {
                send_and_drain(
                    &tx,
                    &format!(
                        "event: response.output_text.delta\ndata: {}\n\n",
                        json!({"type":"response.output_text.delta","delta":text})
                    ),
                );
                let _ = tokio::time::timeout(Duration::from_secs(2), stream.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                if text != "done" {
                    tokio::time::sleep(Duration::from_millis(65)).await;
                }
            }
        }

        send_and_drain(
            &tx,
            &format!(
                "event: response.completed\ndata: {}\n\n",
                json!({
                    "type":"response.completed",
                    "response":{
                        "id":"resp_reasoning",
                        "status":"completed",
                        "usage":{
                            "input_tokens":10,
                            "output_tokens":120,
                            "output_tokens_details":{"reasoning_tokens":80}
                        }
                    }
                })
            ),
        );
        drop(tx);
        while let Some(chunk) = stream.next().await {
            chunk.unwrap();
        }

        let runtime = runtime_of(&engine).await;
        let event = runtime
            .recent_events
            .iter()
            .find(|event| event.kind == "client")
            .unwrap();
        assert!(event.is_succeeded());
        let trace = event.stream_trace.as_ref().unwrap();
        let span = trace.output_span_ms.expect("measurable span");
        assert!(span >= 100);
        assert_eq!(trace.reasoning_output_observed, Some(streamed_reasoning));
        let listed =
            sumpter_engine::runtime_store::RuntimeEventListItem::from_change(1, 1, event.clone());
        let observed_rate = listed.output_tokens_per_second.expect("speed calculated");
        let expected_tokens = if streamed_reasoning { 120.0 } else { 40.0 };
        let expected_rate = expected_tokens / (span as f64 / 1000.0);
        assert!(
            (observed_rate - expected_rate).abs() <= 0.5,
            "streamed_reasoning={streamed_reasoning}: observed={observed_rate} expected={expected_rate} span={span}"
        );
    }
}

#[tokio::test]
async fn output_speed_deducts_server_tool_pause() {
    let fake = FakeTransport::new();
    fake.push("a.example.com", Outcome::GatedSse);
    let engine = engine_with(single_wire_config(Wire::Responses), fake.clone());
    let response = engine
        .handle_request(
            loopback(),
            "POST",
            "/v1/responses",
            vec![("content-type".into(), "application/json".into())],
            Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "claude-opus-5",
                    "input": "hi",
                    "stream": true,
                }))
                .unwrap(),
            ),
        )
        .await;
    assert_eq!(response.status(), 200);
    let tx = fake.gate_sender();
    let mut stream = response.into_body().into_data_stream();

    let steps: Vec<(u64, &str)> = vec![
        (
            0,
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hello \"}\n\n",
        ),
        (
            70,
            "event: response.web_search_call.in_progress\ndata: {\"type\":\"response.web_search_call.in_progress\",\"item_id\":\"ws_1\"}\n\n",
        ),
        (
            220,
            "event: response.web_search_call.completed\ndata: {\"type\":\"response.web_search_call.completed\",\"item_id\":\"ws_1\"}\n\n",
        ),
        (
            0,
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"world \"}\n\n",
        ),
        (
            80,
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"done\"}\n\n",
        ),
    ];
    for (delay_ms, frame) in steps {
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        tx.send(Ok(Bytes::from(frame))).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    tx.send(Ok(Bytes::from(
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_tool\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":40}}}\n\n",
    )))
    .unwrap();
    drop(tx);
    while let Some(chunk) = stream.next().await {
        chunk.unwrap();
    }

    let runtime = runtime_of(&engine).await;
    let event = runtime
        .recent_events
        .iter()
        .find(|event| event.kind == "client")
        .unwrap();
    assert!(event.is_succeeded());
    let trace = event.stream_trace.as_ref().unwrap();
    let pause = trace.server_tool_pause_ms.expect("server tool pause");
    let span = trace.output_span_ms.expect("active output span");
    assert!(pause >= 180, "pause={pause}");
    assert!((100..320).contains(&span), "span={span} pause={pause}");
    let listed =
        sumpter_engine::runtime_store::RuntimeEventListItem::from_change(1, 1, event.clone());
    assert!(listed.output_tokens_per_second.is_some());
}

#[tokio::test]
async fn output_speed_observes_passthrough_openai_responses_stream() {
    let fake = FakeTransport::new();
    fake.push("a.example.com", Outcome::GatedSse);
    let mut cfg = two_endpoint_config();
    cfg.endpoints.truncate(1);
    cfg.endpoints[0].protocol = EndpointProtocolMode::Auto;
    cfg.endpoints[0].mappings = vec![ModelMapping {
        metadata_model: None,
        metadata_overrides: None,
        client_pattern: "*".into(),
        context: ContextMode::Standard,
        failover_timeout_seconds: None,
        thinking: ThinkingMode::Adaptive,
        effort: None,
        upstream_model: String::new(),
        capabilities: Vec::new(),
    }];
    let engine = engine_with(cfg.normalized(), fake.clone());
    let response = engine
        .handle_request(
            loopback(),
            "POST",
            "/v1/responses",
            vec![("content-type".into(), "application/json".into())],
            Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "gpt-5",
                    "input": "hi",
                    "stream": true,
                }))
                .unwrap(),
            ),
        )
        .await;
    assert_eq!(response.status(), 200);
    let tx = fake.gate_sender();
    let mut stream = response.into_body().into_data_stream();

    for (idx, text) in ["hello ", "from ", "passthrough"].iter().enumerate() {
        if idx > 0 {
            tokio::time::sleep(Duration::from_millis(65)).await;
        }
        tx.send(Ok(Bytes::from(format!(
            "event: response.output_text.delta\ndata: {}\n\n",
            json!({"type":"response.output_text.delta","delta":text})
        ))))
        .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    tx.send(Ok(Bytes::from(
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_pass\",\"status\":\"completed\",\"usage\":{\"input_tokens\":5,\"output_tokens\":60}}}\n\n",
    )))
    .unwrap();
    drop(tx);
    while let Some(chunk) = stream.next().await {
        chunk.unwrap();
    }

    let runtime = runtime_of(&engine).await;
    let event = runtime
        .recent_events
        .iter()
        .find(|event| event.kind == "client")
        .unwrap();
    assert!(event.is_succeeded());
    let span = event.stream_trace.as_ref().unwrap().output_span_ms.unwrap();
    assert!(span >= 100, "span={span}");
    let listed =
        sumpter_engine::runtime_store::RuntimeEventListItem::from_change(1, 1, event.clone());
    assert!(listed.output_tokens_per_second.is_some());
}

#[tokio::test]
async fn live_telemetry_snapshot_tracks_active_stream_and_clears_after_completion() {
    let fake = FakeTransport::new();
    fake.push("a.example.com", Outcome::GatedSse);
    let engine = engine_with(single_wire_config(Wire::Responses), fake.clone());
    let response = engine
        .handle_request(
            loopback(),
            "POST",
            "/v1/responses",
            vec![("content-type".into(), "application/json".into())],
            Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "claude-opus-5",
                    "input": "hi",
                    "stream": true,
                }))
                .unwrap(),
            ),
        )
        .await;
    assert_eq!(response.status(), 200);
    let tx = fake.gate_sender();
    let mut stream = response.into_body().into_data_stream();

    tx.send(Ok(Bytes::from(
        "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_live\",\"status\":\"in_progress\"}}\n\n",
    )))
    .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let waiting = engine.live_telemetry_snapshot();
    assert_eq!(waiting.active_streams, 1);
    assert_eq!(waiting.streams.len(), 1);
    assert_eq!(waiting.streams[0].stage, "waiting_first_output");

    let chunk_text = "word ".repeat(10);
    for idx in 0..2 {
        if idx > 0 {
            tokio::time::sleep(Duration::from_millis(220)).await;
        }
        tx.send(Ok(Bytes::from(format!(
            "event: response.output_text.delta\ndata: {}\n\n",
            json!({"type":"response.output_text.delta","delta":chunk_text})
        ))))
        .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    let live = engine.live_telemetry_snapshot();
    assert_eq!(live.active_streams, 1);
    assert_eq!(live.streams[0].stage, "streaming");
    assert!(live.streams[0].output_tokens > 0);
    assert!(live.streams[0].output_tokens_per_second.unwrap() > 0.0);
    assert!(live.total_output_tokens_per_second > 0.0);

    tx.send(Ok(Bytes::from(
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_live\",\"status\":\"completed\",\"usage\":{\"input_tokens\":5,\"output_tokens\":25}}}\n\n",
    )))
    .unwrap();
    drop(tx);
    while let Some(chunk) = stream.next().await {
        chunk.unwrap();
    }
    let cleared = engine.live_telemetry_snapshot();
    assert_eq!(cleared.active_streams, 0);
    assert!(cleared.streams.is_empty());
}

#[tokio::test]
async fn interactions_stateless_clients_receive_steps_in_the_requested_format() {
    for upstream in [Wire::Anthropic, Wire::Chat, Wire::Responses] {
        for stream in [true, false] {
            let fake = FakeTransport::new();
            fake.push("a.example.com", sse_ok(&[&upstream.upstream_stream()]));
            let engine = engine_with(single_wire_config(upstream), fake.clone());
            let body = json!({"model":"claude-opus-5","store":false,"stream":stream,"input":"hi","system_instruction":"be brief","generation_config":{"max_output_tokens":50}});
            let (status, bytes) = call(
                &engine,
                loopback(),
                "/v1beta/interactions",
                vec![],
                Bytes::from(body.to_string()),
            )
            .await;
            let text = String::from_utf8_lossy(&bytes);
            assert_eq!(status, 200, "{upstream:?}: {text}");
            assert!(String::from_utf8_lossy(&fake.requests()[0].body).contains("be brief"));
            if stream {
                assert!(
                    text.contains("event: step.delta")
                        && text.contains("event: interaction.completed"),
                    "{text}"
                );
            } else {
                let response: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(response["steps"][0]["content"][0]["text"], "ok", "{text}");
                assert_eq!(response["status"], "completed");
            }
        }
    }
}

#[tokio::test]
async fn gemini_interactions_default_and_unsupported_operation_fallback() {
    for status in [200, 404, 405, 501, 400] {
        let fake = FakeTransport::new();
        if status == 200 {
            fake.push("a.example.com",sse_ok(&[
                "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"text\",\"text\":\"ok\"}}\n\n",
                "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"status\":\"completed\",\"usage\":{\"total_input_tokens\":20,\"total_cached_tokens\":5,\"total_output_tokens\":3,\"total_thought_tokens\":2}}}\n\n",
            ]));
        } else {
            fake.push(
                "a.example.com",
                Outcome::Status {
                    status,
                    headers: vec![],
                    chunks: vec![],
                },
            );
            fake.push("a.example.com", sse_ok(&[&Wire::Gemini.upstream_stream()]));
        }
        let engine = engine_with(single_wire_config(Wire::Gemini), fake.clone());
        let mut request = Wire::Anthropic.body();
        request["stream"] = json!(false);
        let (code, bytes) = call(
            &engine,
            loopback(),
            "/v1/messages",
            vec![],
            Bytes::from(request.to_string()),
        )
        .await;
        let sent = fake.requests();
        assert_eq!(sent[0].path, "/v1beta/interactions");
        let body: Value = serde_json::from_slice(&sent[0].body).unwrap();
        assert_eq!(body["model"], "gemini-upstream");
        assert_eq!(body["store"], false);
        assert_eq!(body["input"][0]["type"], "user_input");
        if status == 400 {
            assert_eq!(sent.len(), 1);
            assert_eq!(code, 400);
            continue;
        }
        assert_eq!(code, 200, "{status}: {}", String::from_utf8_lossy(&bytes));
        let reply: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(reply["content"][0]["text"], "ok", "{reply}");
        if status == 200 {
            assert_eq!(reply["usage"]["cache_read_input_tokens"], 5);
            assert_eq!(reply["usage"]["output_tokens"], 5);
        } else {
            assert_eq!(sent.len(), 2);
            assert_eq!(
                sent[1].path,
                "/v1beta/models/gemini-upstream:streamGenerateContent?alt=sse"
            );
        }
    }
}

#[tokio::test]
async fn auto_gemini_uses_interactions_and_agy_identity_for_each_client() {
    for client in [Wire::Chat, Wire::Responses, Wire::Anthropic] {
        let mut config = single_wire_config(Wire::Gemini);
        let ep = &mut config.endpoints[0];
        ep.protocol = EndpointProtocolMode::Auto;
        ep.mappings[0].upstream_model = "gateway/Gemini-4-hydrogen".into();
        let mut same_wire = ep.clone();
        same_wire.id = "compat".into();
        same_wire.protocol = client.mode();
        same_wire.base_url = "https://compat.invalid".into();
        config.endpoints.push(same_wire);
        let fake = FakeTransport::new();
        fake.push("a.example.com", sse_ok(&[
            "data: {\"event_type\":\"step.delta\",\"delta\":{\"type\":\"text\",\"text\":\"ok\"}}\n\n",
            "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"status\":\"completed\"}}\n\n",
        ]));
        let engine = engine_with(config, fake.clone());
        let (status, bytes) = call(
            &engine,
            loopback(),
            &client.inbound_path("claude-opus-5"),
            vec![("user-agent".into(), "codex_cli_rs/1".into())],
            Bytes::from(client.body().to_string()),
        )
        .await;
        let text = String::from_utf8_lossy(&bytes);
        assert_eq!(status, 200, "{client:?}: {text}");
        assert!(text.contains(client.client_marker()), "{text}");
        let sent = fake.requests();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].path, "/v1beta/interactions");
        assert_eq!(
            serde_json::from_slice::<Value>(&sent[0].body).unwrap()["model"],
            "gateway/Gemini-4-hydrogen"
        );
        let ua: Vec<_> = sent[0]
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(
            ua,
            [
                "google-genai-sdk/1.82.0 gl-go/go1.28-20261207-RC00 cl/1038649476 +747bcf6f41 X:fieldtrack,boringcrypto,nogolistexportnewformat,noruntimecgopurego"
            ]
        );
    }
}

#[tokio::test]
async fn dynamic_catalog_controls_are_preserved_or_rejected_before_dispatch() {
    for (target, tier, effort, allowed) in [
        (Wire::Responses, Some("new-speed"), Some("future"), true),
        (Wire::Chat, Some("priority"), None, true),
        (Wire::Chat, Some("ultrafast"), None, false),
        (Wire::Anthropic, Some("priority"), None, false),
        (Wire::Gemini, Some("ultrafast"), None, false),
        (Wire::Gemini, None, Some("persistent"), false),
        (Wire::Anthropic, None, Some("persistent"), false),
        (Wire::Chat, None, Some("future"), false),
    ] {
        let mut input = Wire::Responses.body();
        if let Some(t) = tier {
            input["service_tier"] = json!(t);
        }
        if let Some(v) = effort {
            input["reasoning"] = json!({"effort":v});
        }
        let fake = FakeTransport::new();
        if allowed {
            fake.push("a.example.com", sse_ok(&[&target.upstream_stream()]));
        }
        let engine = engine_with(single_wire_config(target), fake.clone());
        let (status, body) = call(
            &engine,
            loopback(),
            "/v1/responses",
            vec![("content-type".into(), "application/json".into())],
            Bytes::from(input.to_string()),
        )
        .await;
        assert_eq!(
            status,
            if allowed { 200 } else { 400 },
            "{target:?} {tier:?} {effort:?}: {}",
            String::from_utf8_lossy(&body)
        );
        if !allowed {
            assert!(fake.requests().is_empty());
            continue;
        }
        let sent: Value = serde_json::from_slice(&fake.requests()[0].body).unwrap();
        assert_eq!(sent["service_tier"], input["service_tier"]);
        if target == Wire::Responses {
            assert_eq!(sent, input);
        }
    }
}

#[tokio::test]
async fn dynamic_catalog_declared_extension_suffix_reaches_native_wire() {
    let mut cfg = single_wire_config(Wire::Responses);
    let mapping = &mut cfg.endpoints[0].mappings[0];
    mapping.client_pattern = "demo".into();
    mapping.metadata_overrides =
        Some(serde_json::from_value(json!({"reasoningLevels":["high","future"]})).unwrap());
    let fake = FakeTransport::new();
    fake.push(
        "a.example.com",
        sse_ok(&[&Wire::Responses.upstream_stream()]),
    );
    let engine = engine_with(cfg, fake.clone());
    let mut body = Wire::Responses.body();
    body["model"] = json!("demo(future)");
    let (status, result) = call(
        &engine,
        loopback(),
        "/v1/responses",
        vec![("content-type".into(), "application/json".into())],
        Bytes::from(body.to_string()),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&result));
    let sent: Value = serde_json::from_slice(&fake.requests()[0].body).unwrap();
    assert_eq!(sent["model"], "demo");
    assert_eq!(sent["reasoning"]["effort"], "future");
}
