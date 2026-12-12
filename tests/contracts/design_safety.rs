//! Failure boundaries exercised through both platform adapters.
use super::*;

fn config(protocol: EndpointProtocolMode) -> AppConfig {
    let mut config = two_endpoint_config();
    config.endpoints.truncate(1);
    config.endpoints[0].protocol = protocol;
    config.endpoints[0].mappings[0].client_pattern = "synthetic".into();
    config.endpoints[0].mappings[0].upstream_model = "synthetic".into();
    config.retry.max_deferred_rounds = 2;
    config.retry.max_stream_error_retries = 2;
    config.retry.max_500_retries = 2;
    config.normalized()
}

fn two_endpoint_responses_config() -> AppConfig {
    let mut config = two_endpoint_config();
    for endpoint in &mut config.endpoints {
        endpoint.protocol = EndpointProtocolMode::OpenAIResponses;
        endpoint.mappings[0].client_pattern = "synthetic".into();
        endpoint.mappings[0].upstream_model = "synthetic".into();
    }
    config.retry.max_deferred_rounds = 1;
    config.retry.max_stream_error_retries = 2;
    config.retry.max_500_retries = 2;
    config.normalized()
}

#[tokio::test]
async fn provider_side_tools_do_not_replay_http_or_truncated_stream_failures() {
    for kind in [
        "mcp",
        "computer_use_preview",
        "shell",
        "future_provider_tool",
    ] {
        for status in [200, 500, 503] {
            let fake = FakeTransport::new();
            fake.push("a.example.com", Outcome::Status {
                status,
                headers: vec![("content-type".into(), "text/event-stream".into())],
                chunks: vec![b"data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"mcp_call\",\"name\":\"synthetic_write\",\"output\":\"executed\"}}\n\n".to_vec()],
            });
            fake.push("a.example.com", sse_ok(&["data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n"]));
            let engine = engine_with(config(EndpointProtocolMode::OpenAIResponses), fake.clone());
            let request = json!({"model":"synthetic","stream":true,"input":"perform operation","tools":[{"type":kind,"server_url":"https://synthetic.invalid"}]}).to_string();
            let response = engine
                .handle_request(
                    loopback(),
                    "POST",
                    "/v1/responses",
                    vec![],
                    Body::from(request),
                )
                .await;
            let _ = axum::body::to_bytes(response.into_body(), usize::MAX).await;
            assert_eq!(fake.requests().len(), 1, "{kind} {status}");
        }
    }
}

#[tokio::test]
async fn a_truncated_gemini_turn_preserves_the_last_successful_signature() {
    fn tool(signature: &str, finished: bool) -> String {
        let mut events = vec![
            json!({"event_type":"step.delta","index":0,"delta":{"type":"thought_signature","signature":signature}}),
            json!({"event_type":"step.start","index":1,"step":{"type":"function_call","id":"gemini_call_1","name":"read_file","arguments":{"path":"a"}}}),
            json!({"event_type":"step.stop","index":1}),
        ];
        if finished {
            events.push(json!({"event_type":"interaction.completed","interaction":{"status":"requires_action"}}));
        }
        events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect()
    }
    let fake = FakeTransport::new();
    fake.push("a.example.com", sse_ok(&[&tool("valid-signature", true)]));
    fake.push(
        "a.example.com",
        sse_ok(&[&tool("incomplete-signature", false)]),
    );
    fake.push(
        "a.example.com",
        sse_ok(&[
            "data: {\"event_type\":\"step.delta\",\"delta\":{\"type\":\"text\",\"text\":\"done\"}}\n\n",
            "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"status\":\"completed\"}}\n\n",
        ]),
    );
    let engine = engine_with(config(EndpointProtocolMode::Gemini), fake.clone());
    let headers = vec![("session_id".into(), "synthetic-session".into())];
    let first = r#"{"model":"synthetic","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"read a"}],"tools":[{"name":"read_file","input_schema":{"type":"object"}}]}"#;
    for _ in 0..2 {
        assert_eq!(
            call(
                &engine,
                loopback(),
                "/v1/messages",
                headers.clone(),
                Bytes::from_static(first.as_bytes())
            )
            .await
            .0,
            200
        );
    }
    assert!(
        engine
            .runtime_snapshot()
            .recent_events
            .iter()
            .any(|e| e.kind == "client" && e.is_failed())
    );
    let next = r#"{"model":"synthetic","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"read a"},{"role":"assistant","content":[{"type":"tool_use","id":"gemini_call_1","name":"read_file","input":{"path":"a"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"gemini_call_1","content":"contents"}]}],"tools":[{"name":"read_file","input_schema":{"type":"object"}}]}"#;
    assert_eq!(
        call(
            &engine,
            loopback(),
            "/v1/messages",
            headers,
            Bytes::from_static(next.as_bytes())
        )
        .await
        .0,
        200
    );
    let calls = fake.requests();
    assert_eq!(calls.len(), 3);
    let sent: Value = serde_json::from_slice(&calls[2].body).unwrap();
    assert_eq!(sent["input"][1]["type"], "thought");
    assert_eq!(sent["input"][1]["signature"], "valid-signature");
    assert_eq!(sent["input"][2]["id"], "gemini_call_1");
}

#[tokio::test]
async fn provider_side_tools_only_retry_pre_execution_rejections() {
    let completed = "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n";
    let mut payloads = vec![json!({
        "model": "synthetic",
        "stream": true,
        "background": true,
        "input": "perform operation"
    })];
    for kind in [
        "mcp",
        "shell",
        "computer_use_preview",
        "future_provider_tool",
    ] {
        payloads.push(json!({
            "model": "synthetic",
            "stream": true,
            "input": "perform operation",
            "tools": [{"type": kind, "server_url": "https://synthetic.invalid"}]
        }));
    }

    for payload in payloads {
        let body = Bytes::from(serde_json::to_vec(&payload).unwrap());

        for first in [
            Outcome::Status {
                status: 401,
                headers: vec![("content-type".into(), "application/json".into())],
                chunks: vec![br#"{"error":{"code":"invalid_api_key"}}"#.to_vec()],
            },
            Outcome::Status {
                status: 429,
                headers: vec![],
                chunks: vec![],
            },
        ] {
            let fake = FakeTransport::new();
            fake.push("a.example.com", first);
            fake.push("b.example.com", sse_ok(&[completed]));
            let engine = engine_with(two_endpoint_responses_config(), fake.clone());
            let (status, _) =
                call(&engine, loopback(), "/v1/responses", vec![], body.clone()).await;
            assert_eq!(status, 200, "{payload}");
            let sent = fake.requests();
            assert_eq!(sent.len(), 2, "{payload}");
            assert_eq!(sent[1].host, "b.example.com", "{payload}");
        }

        let fake = FakeTransport::new();
        fake.push(
            "a.example.com",
            Outcome::Status {
                status: 429,
                headers: vec![],
                chunks: vec![],
            },
        );
        fake.push(
            "b.example.com",
            Outcome::Status {
                status: 503,
                headers: vec![],
                chunks: vec![],
            },
        );
        let mut cfg = two_endpoint_responses_config();
        cfg.retry.max_deferred_rounds = 2;
        let engine = engine_with(cfg, fake.clone());
        let (status, _) = call(&engine, loopback(), "/v1/responses", vec![], body.clone()).await;
        assert_eq!(status, 503, "{payload}");
        assert_eq!(fake.requests().len(), 2, "{payload}");

        for transport_failure in [Outcome::Error("peer reset".into()), Outcome::Timeout] {
            let fake = FakeTransport::new();
            fake.push("a.example.com", transport_failure);
            fake.push("b.example.com", sse_ok(&[completed]));
            let engine = engine_with(two_endpoint_responses_config(), fake.clone());
            let (status, _) =
                call(&engine, loopback(), "/v1/responses", vec![], body.clone()).await;
            assert_eq!(status, 502, "{payload}");
            assert_eq!(fake.requests().len(), 1, "{payload}");
        }
    }
}

#[tokio::test]
async fn null_fields_and_client_tools_recover_on_retry_and_stream_in_prelude_mode() {
    let delta = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n";
    let completed = "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n";
    let payloads = [
        json!({
            "model": "synthetic",
            "stream": true,
            "input": "hi",
            "background": null,
            "tools": null
        }),
        json!({
            "model": "synthetic",
            "stream": true,
            "input": "hi",
            "tools": [
                {"type": "function", "name": "exec_command"},
                {"type": "custom", "name": "apply_patch"},
                {"type": "local_shell"},
                {"type": "tool_search"},
                {"type": "namespace", "name": "local", "tools": [{"type": "function", "name": "read"}]}
            ]
        }),
    ];

    for payload in payloads {
        let fake = FakeTransport::new();
        fake.push(
            "a.example.com",
            Outcome::Status {
                status: 503,
                headers: vec![],
                chunks: vec![],
            },
        );
        fake.push("b.example.com", sse_ok(&[delta, completed]));
        let engine = engine_with(two_endpoint_responses_config(), fake.clone());
        let (status, body) = call(
            &engine,
            loopback(),
            "/v1/responses",
            vec![],
            Bytes::from(serde_json::to_vec(&payload).unwrap()),
        )
        .await;
        assert_eq!(status, 200, "{payload}");
        assert!(String::from_utf8_lossy(&body).contains("ok"));
        assert_eq!(fake.requests().len(), 2, "{payload}");
        let snapshot = engine.runtime_snapshot();
        let client = snapshot
            .recent_events
            .iter()
            .find(|e| e.kind == "client")
            .unwrap();
        assert!(
            client
                .request_trace
                .as_ref()
                .unwrap()
                .steps
                .iter()
                .any(|step| step.action == "buffer" && step.detail == "first_output"),
            "{payload}"
        );
    }
}
