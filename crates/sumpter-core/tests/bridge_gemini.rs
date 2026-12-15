//! Gemini 会话桥测试:请求双向转换、能力边界、流式状态机。

use serde_json::{Value, json};
use sumpter_core::bridge::SseBridge;
use sumpter_core::bridge_gemini::{
    GeminiClientBridge, GeminiOperation, GeminiReplay, GeminiStreamBridge,
    check_anthropic_to_gemini, check_gemini_to_anthropic, gemini_operation, gemini_to_anthropic,
    try_make_gemini_body,
};
use sumpter_core::model_name::ReasoningEffort;
use sumpter_core::routing::RoutingRequest;

fn request(value: Value) -> RoutingRequest {
    RoutingRequest::from_value(&value).unwrap()
}

fn data_jsons(text: &str) -> Vec<Value> {
    text.split("\n\n")
        .filter_map(|block| {
            block
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .and_then(|payload| serde_json::from_str(payload).ok())
        })
        .collect()
}

fn sse_events(text: &str) -> Vec<(String, Value)> {
    text.split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .filter_map(|block| {
            let mut event = String::new();
            let mut data = Value::Null;
            for line in block.lines() {
                if let Some(rest) = line.strip_prefix("event: ") {
                    event = rest.to_string();
                } else if let Some(rest) = line.strip_prefix("data: ") {
                    data = serde_json::from_str(rest).unwrap();
                }
            }
            (!event.is_empty()).then_some((event, data))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 操作判定
// ---------------------------------------------------------------------------

#[test]
fn session_operations_are_distinguished_from_auxiliary_ones() {
    assert_eq!(
        gemini_operation("/v1beta/models/gemini-2.5-pro:generateContent"),
        GeminiOperation::Generate
    );
    assert_eq!(
        gemini_operation("/v1beta/models/gemini-2.5-pro:streamGenerateContent"),
        GeminiOperation::StreamGenerate
    );
    // 辅助操作不能进会话转换。
    for path in [
        "/v1beta/models/gemini-2.5-pro:countTokens",
        "/v1beta/models/text-embedding-004:embedContent",
        "/v1beta/models/gemini-2.5-pro:predict",
    ] {
        assert_eq!(gemini_operation(path), GeminiOperation::Auxiliary, "{path}");
    }
}

// ---------------------------------------------------------------------------
// 请求:Gemini → Anthropic
// ---------------------------------------------------------------------------

#[test]
fn gemini_request_maps_text_system_tools_and_images() {
    let body = json!({
        "systemInstruction": {"parts": [{"text": "be brief"}]},
        "contents": [
            {"role": "user", "parts": [
                {"text": "look"},
                {"inlineData": {"mimeType": "image/png", "data": "AAAA"}},
            ]},
            {"role": "model", "parts": [
                {"functionCall": {"name": "read_file", "args": {"path": "a"}}}
            ]},
            {"role": "user", "parts": [
                {"functionResponse": {"name": "read_file", "response": {"output": "内容"}}}
            ]},
        ],
        "tools": [{"functionDeclarations": [{
            "name": "read_file",
            "description": "read",
            "parameters": {"type": "object"},
        }]}],
        "generationConfig": {"maxOutputTokens": 256, "temperature": 0.4, "stopSequences": ["END"]},
    });
    let out = gemini_to_anthropic(&body, "models/gemini-2.5-pro").unwrap();
    assert_eq!(out["model"], "gemini-2.5-pro");
    assert_eq!(out["system"], "be brief");
    assert_eq!(out["max_tokens"], 256);
    assert_eq!(out["temperature"], 0.4);
    assert_eq!(out["stop_sequences"], json!(["END"]));
    assert_eq!(out["tools"][0]["name"], "read_file");
    assert_eq!(out["tools"][0]["input_schema"], json!({"type": "object"}));

    let messages = out["messages"].as_array().unwrap();
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(
        messages[0]["content"][0],
        json!({"type": "text", "text": "look"})
    );
    assert_eq!(
        messages[0]["content"][1],
        json!({"type": "image",
               "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}})
    );
    // model → assistant,functionCall → tool_use。
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"][0]["type"], "tool_use");
    assert_eq!(messages[1]["content"][0]["name"], "read_file");
    assert_eq!(messages[1]["content"][0]["input"], json!({"path": "a"}));
    // functionResponse → tool_result(user 消息),response.output 取出来当正文。
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(messages[2]["content"][0]["type"], "tool_result");
    assert_eq!(messages[2]["content"][0]["content"], "内容");

    assert!(check_gemini_to_anthropic(&body, "gemini-2.5-pro").is_ok());
}

#[test]
fn gemini_thinking_parts_are_not_replayed_as_text() {
    let body = json!({
        "contents": [{"role": "model", "parts": [
            {"text": "mull", "thought": true},
            {"text": "answer"},
        ]}],
    });
    let out = gemini_to_anthropic(&body, "gemini-2.5-pro").unwrap();
    // 思考摘要没有可回放的块类型,不回放;正文保留。
    assert_eq!(out["messages"][0]["content"].as_array().unwrap().len(), 1);
    assert_eq!(out["messages"][0]["content"][0]["text"], "answer");
}

#[test]
fn gemini_checker_rejects_unrepresentable_fields() {
    // 安全设置被悄悄取消是最不该发生的静默降级。
    let safety = json!({
        "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
        "safetySettings": [{"category": "HARM_CATEGORY_HATE_SPEECH", "threshold": "BLOCK_NONE"}],
    });
    assert!(
        check_gemini_to_anthropic(&safety, "gemini-2.5-pro")
            .unwrap_err()
            .to_string()
            .contains("safetySettings")
    );

    let cached = json!({
        "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
        "cachedContent": "cachedContents/demo",
    });
    assert!(
        check_gemini_to_anthropic(&cached, "gemini-2.5-pro")
            .unwrap_err()
            .to_string()
            .contains("cachedContent")
    );

    let remote_file = json!({
        "contents": [{"role": "user", "parts": [
            {"fileData": {"mimeType": "image/png", "fileUri": "https://example.invalid/a"}}
        ]}],
    });
    assert!(
        check_gemini_to_anthropic(&remote_file, "gemini-2.5-pro")
            .unwrap_err()
            .to_string()
            .contains("fileData")
    );

    // 声明了 JSON 契约却没有 schema:客户端会按 schema 解析,不能降级成自由文本。
    let json_without_schema = json!({
        "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
        "generationConfig": {"responseMimeType": "application/json"},
    });
    assert!(
        check_gemini_to_anthropic(&json_without_schema, "gemini-2.5-pro")
            .unwrap_err()
            .to_string()
            .contains("responseMimeType")
    );
}

#[test]
fn gemini_json_schema_maps_to_output_config() {
    let body = json!({
        "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
        "generationConfig": {
            "responseMimeType": "application/json",
            "responseJsonSchema": {"type": "object", "properties": {"a": {"type": "string"}}},
        },
    });
    let out = gemini_to_anthropic(&body, "gemini-2.5-pro").unwrap();
    assert_eq!(out["output_config"]["format"]["type"], "json_schema");
    assert_eq!(
        out["output_config"]["format"]["schema"]["properties"]["a"],
        json!({"type": "string"})
    );
}

// ---------------------------------------------------------------------------
// 请求:Anthropic → Gemini
// ---------------------------------------------------------------------------

#[test]
fn anthropic_request_maps_to_gemini_body() {
    let req = request(json!({
        "model": "gemini-2.5-pro",
        "system": [{"type": "text", "text": "sys"}],
        "max_tokens": 512,
        "messages": [
            {"role": "user", "content": [
                {"type": "text", "text": "look"},
                {"type": "image",
                 "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="}},
            ]},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "call_1", "name": "read_file", "input": {"path": "a"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_1", "content": "内容"}
            ]},
        ],
        "tools": [{"name": "read_file", "description": "read",
                   "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}}],
        "output_config": {"format": {"type": "json_schema", "schema": {"type": "object"}}},
    }));
    let body = try_make_gemini_body(&req, Some(ReasoningEffort::High), None).unwrap();
    assert_eq!(body["systemInstruction"]["parts"][0]["text"], "sys");
    let contents = body["contents"].as_array().unwrap();
    assert_eq!(contents[0]["role"], "user");
    assert_eq!(
        contents[0]["parts"][1]["inlineData"]["mimeType"],
        "image/png"
    );
    assert_eq!(contents[1]["role"], "model");
    assert_eq!(contents[1]["parts"][0]["functionCall"]["name"], "read_file");
    assert_eq!(
        contents[2]["parts"][0]["functionResponse"]["response"]["output"],
        "内容"
    );
    // 完整 JSON Schema 走 parametersJsonSchema,简单 schema 不会丢关键字。
    let schema = &body["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"];
    assert_eq!(schema["properties"]["path"]["type"], "string");
    let config = &body["generationConfig"];
    assert_eq!(config["maxOutputTokens"], 512);
    assert_eq!(config["responseMimeType"], "application/json");
    assert_eq!(config["responseJsonSchema"], json!({"type": "object"}));
    assert_eq!(config["thinkingConfig"]["includeThoughts"], true);
    assert!(config["thinkingConfig"]["thinkingBudget"].as_i64().unwrap() > 0);

    assert!(check_anthropic_to_gemini(&req).is_ok());
}

#[test]
fn anthropic_to_gemini_rejects_url_images() {
    // Gemini 只收内联字节;URL 源要代理先取回内容,转换器不替用户发网络请求。
    let req = request(json!({
        "model": "m",
        "messages": [{"role": "user", "content": [
            {"type": "image", "source": {"type": "url", "url": "https://example.invalid/a.png"}}
        ]}],
    }));
    assert!(
        check_anthropic_to_gemini(&req)
            .unwrap_err()
            .to_string()
            .contains("source.type=url")
    );
}

// ---------------------------------------------------------------------------
// 响应:Gemini SSE → Anthropic SSE
// ---------------------------------------------------------------------------

#[test]
fn gemini_stream_bridge_emits_anthropic_events() {
    let mut bridge = GeminiStreamBridge::new("msg_g".into(), "gemini-2.5-pro".into(), true);
    // Gemini 文本是增量；后一帧即使以前一帧为前缀也必须完整追加。
    let out = String::from_utf8(bridge.feed(
        b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"He\"}]}}]}\n\n",
    ))
    .unwrap();
    let events = sse_events(&out);
    assert_eq!(events[0].0, "message_start");
    assert_eq!(events[1].0, "content_block_start");
    assert_eq!(events[2].1["delta"]["text"], "He");

    let out = String::from_utf8(bridge.feed(
        b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hello\"}]}}]}\n\n",
    ))
    .unwrap();
    let events = sse_events(&out);
    assert_eq!(events[0].1["delta"]["text"], "Hello");

    let out = String::from_utf8(bridge.feed(
        b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"read_file\",\"args\":{\"path\":\"a\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":20,\"cachedContentTokenCount\":5,\"candidatesTokenCount\":8,\"thoughtsTokenCount\":3}}\n\n",
    ))
    .unwrap();
    let events = sse_events(&out);
    // 文本块先关,再开工具块并紧随完整参数后闭合（防止并行工具块交错未关）。
    assert_eq!(events[0].0, "content_block_stop");
    assert_eq!(events[1].1["content_block"]["type"], "tool_use");
    assert_eq!(events[1].1["content_block"]["name"], "read_file");
    assert_eq!(events[2].1["delta"]["type"], "input_json_delta");
    assert_eq!(events[3].0, "content_block_stop");

    let out = String::from_utf8(bridge.finish()).unwrap();
    let events = sse_events(&out);
    assert_eq!(events[0].0, "message_delta");
    // 出过工具块就必须报 tool_use:回 end_turn 客户端会以为轮次结束,不去执行工具。
    // Gemini 的 finishReason 仍是 STOP,但那是它的工具轮次常态。
    assert_eq!(events[0].1["delta"]["stop_reason"], "tool_use");
    // prompt 含缓存命中 → Anthropic 的 input 是新鲜输入(20-5)，同时透传 cache_read_input_tokens(5)。
    assert_eq!(events[0].1["usage"]["input_tokens"], 15);
    assert_eq!(events[0].1["usage"]["cache_read_input_tokens"], 5);
    // Anthropic output_tokens 包含思考 token（8 + 3 = 11）。
    assert_eq!(events[0].1["usage"]["output_tokens"], 11);
    assert_eq!(events[1].0, "message_stop");

    let (input, output, reasoning) = bridge.usage();
    assert_eq!((input, output, reasoning), (15, 8, 3));
    // 真实的 functionCall parts 留给 engine 做签名回放，文本不进回放。
    let replayed = bridge.replay_parts();
    assert_eq!(replayed.len(), 1);
    assert_eq!(replayed[0]["functionCall"]["name"], "read_file");
}

#[test]
fn gemini_stream_bridge_fails_on_block_and_error_envelopes() {
    let mut blocked = GeminiStreamBridge::new("m".into(), "g".into(), true);
    let out = String::from_utf8(
        blocked.feed(b"data: {\"promptFeedback\":{\"blockReason\":\"SAFETY\"}}\n\n"),
    )
    .unwrap();
    assert!(out.contains("event: error"));
    assert!(matches!(
        blocked.terminal(),
        sumpter_core::bridge::BridgeTerminal::Failed(_)
    ));

    let mut errored = GeminiStreamBridge::new("m".into(), "g".into(), true);
    let out = String::from_utf8(
        errored.feed(b"data: {\"error\":{\"code\":400,\"message\":\"bad request\"}}\n\n"),
    )
    .unwrap();
    assert!(out.contains("bad request"));
    assert!(matches!(
        errored.terminal(),
        sumpter_core::bridge::BridgeTerminal::Failed(_)
    ));

    // 畸形 JSON 不能让流「正常结束」。
    let mut malformed = GeminiStreamBridge::new("m".into(), "g".into(), true);
    malformed.feed(b"data: {not json}\n\n");
    assert!(matches!(
        malformed.terminal(),
        sumpter_core::bridge::BridgeTerminal::Failed(_)
    ));
}

// ---------------------------------------------------------------------------
// 响应:Anthropic SSE → 客户端 Gemini
// ---------------------------------------------------------------------------

fn anthropic_sse() -> String {
    [
        r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_1","model":"gemini-2.5-pro","usage":{"input_tokens":0}}}"#,
        r#"event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        r#"event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"He"}}"#,
        r#"event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"llo"}}"#,
        r#"event: content_block_stop
data: {"type":"content_block_stop","index":0}"#,
        r#"event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"call_1","name":"read_file","input":{}}}"#,
        r#"event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a\"}"}}"#,
        r#"event: content_block_stop
data: {"type":"content_block_stop","index":1}"#,
        r#"event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"input_tokens":12,"output_tokens":7}}"#,
        r#"event: message_stop
data: {"type":"message_stop"}"#,
    ]
    .map(|block| format!("{block}\n\n"))
    .join("")
}

#[test]
fn gemini_client_bridge_streams_text_and_tools() {
    let mut bridge = GeminiClientBridge::new("gemini-2.5-pro".into(), true);
    let out = String::from_utf8(bridge.feed(anthropic_sse().as_bytes())).unwrap();
    let frames = data_jsons(&out);
    let texts: Vec<&str> = frames
        .iter()
        .filter_map(|frame| frame.pointer("/candidates/0/content/parts/0/text"))
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(texts, vec!["He", "llo"]);
    let last = frames.last().unwrap();
    assert_eq!(last["candidates"][0]["finishReason"], "STOP");
    assert_eq!(
        last["candidates"][0]["content"]["parts"][0]["functionCall"]["name"],
        "read_file"
    );
    assert_eq!(
        last["candidates"][0]["content"]["parts"][0]["functionCall"]["args"],
        json!({"path": "a"})
    );
    assert_eq!(last["usageMetadata"]["promptTokenCount"], 12);
    assert_eq!(last["usageMetadata"]["candidatesTokenCount"], 7);
    assert!(matches!(
        bridge.terminal(),
        sumpter_core::bridge::BridgeTerminal::Completed
    ));
}

#[test]
fn gemini_client_bridge_aggregates_non_stream() {
    let mut bridge = GeminiClientBridge::new("gemini-2.5-pro".into(), false);
    // 非流式在 message_stop 时一次性渲染,所以 JSON 从 feed 返回。
    let out = String::from_utf8(bridge.feed(anthropic_sse().as_bytes())).unwrap();
    let body: Value = serde_json::from_str(&out).unwrap();
    let parts = body["candidates"][0]["content"]["parts"]
        .as_array()
        .unwrap();
    assert_eq!(parts[0]["text"], "Hello");
    assert_eq!(parts[1]["functionCall"]["name"], "read_file");
    assert_eq!(body["usageMetadata"]["promptTokenCount"], 12);
}

#[test]
fn gemini_client_bridge_reports_missing_terminal_as_failure() {
    // 上游没给 message_stop:不能把截断的流当成功。
    let truncated = anthropic_sse()
        .split("event: message_stop")
        .next()
        .unwrap()
        .to_string();
    let mut bridge = GeminiClientBridge::new("m".into(), true);
    bridge.feed(truncated.as_bytes());
    bridge.finish();
    assert!(matches!(
        bridge.terminal(),
        sumpter_core::bridge::BridgeTerminal::Failed(_)
    ));
}

#[test]
fn anthropic_to_gemini_reuses_real_signatures_only_for_the_matching_turn() {
    let replay = GeminiReplay {
        parts: json!([
            {"text": "先看一下"},
            {"functionCall": {"name": "read_file", "args": {"path": "a"}},
             "thoughtSignature": "sig-abc"},
        ])
        .as_array()
        .unwrap()
        .clone(),
    };
    let turn = |input: Value| {
        request(json!({
            "model": "gemini-2.5-pro",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "gemini_call_1", "name": "read_file",
                     "input": input}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "gemini_call_1", "content": "内容"}
                ]},
            ],
        }))
    };

    // 入参与上一轮逐字相同 → 把上一轮的真实签名贴回重建出的 functionCall。
    // 正文仍走正常重建:整轮替换会把上游分片累积的文本一起覆盖掉。
    let body = try_make_gemini_body(&turn(json!({"path": "a"})), None, Some(&replay)).unwrap();
    let parts = body["contents"][0]["parts"].as_array().unwrap();
    assert_eq!(parts[0]["functionCall"]["name"], "read_file");
    assert_eq!(parts[0]["thoughtSignature"], "sig-abc");

    // functionResponse 的 name 必须是**函数名**:Gemini 的转换面给工具合成的是
    // `gemini_call_1` 这类 id,拿它当名字上游会把结果挂到不存在的函数上。
    let follow_up = body["contents"][1]["parts"][0]["functionResponse"].clone();
    assert_eq!(follow_up["name"], "read_file");
    assert_eq!(follow_up["id"], "gemini_call_1");

    // 入参不同 → 不是同一轮。宁可没有签名,也不能把签名配到别的调用上。
    let drifted = try_make_gemini_body(&turn(json!({"path": "OTHER"})), None, Some(&replay));
    let parts = drifted.unwrap()["contents"][0]["parts"].clone();
    assert!(parts[0].get("thoughtSignature").is_none());

    // 没有回放状态时同样只发重建结果(不伪造签名)。
    let plain = try_make_gemini_body(&turn(json!({"path": "a"})), None, None).unwrap();
    assert!(
        plain["contents"][0]["parts"][0]
            .get("thoughtSignature")
            .is_none()
    );
}

/// 上游没给 finishReason 就 EOF = 截断,不能当成功。
#[test]
fn gemini_stream_bridge_treats_missing_finish_reason_as_truncation() {
    let mut bridge = GeminiStreamBridge::new("m".into(), "g".into(), true);
    let out =
        String::from_utf8(bridge.feed(
            b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"partial\"}]}}]}\n\n",
        ))
        .unwrap();
    assert!(out.contains("partial"));
    let tail = String::from_utf8(bridge.finish()).unwrap();
    assert!(tail.contains("event: error"), "{tail}");
    assert!(matches!(
        bridge.terminal(),
        sumpter_core::bridge::BridgeTerminal::Failed(_)
    ));
}

/// 非流式客户端收到的是 application/json:错误体不能是 SSE 帧。
#[test]
fn gemini_client_bridge_error_is_json_for_non_stream_clients() {
    let mut bridge = GeminiClientBridge::new("gemini-2.5-pro".into(), false);
    let out = String::from_utf8(
        bridge
            .feed(b"event: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"boom\"}}\n\n"),
    )
    .unwrap();
    assert!(!out.contains("data: "), "非流式不得发 SSE 帧: {out}");
    let body: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(body["error"]["message"], "boom");

    // 流式客户端仍然拿 SSE 帧。
    let mut streaming = GeminiClientBridge::new("gemini-2.5-pro".into(), true);
    let out = String::from_utf8(
        streaming
            .feed(b"event: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"boom\"}}\n\n"),
    )
    .unwrap();
    assert!(out.starts_with("data: "), "{out}");
}

#[test]
fn gemini_stream_thought_emits_thinking_block_without_polluting_output_tokens() {
    let mut bridge = GeminiStreamBridge::new("msg_t".into(), "gemini-2.5-pro".into(), true);
    let mut bytes = bridge.feed(
        br#"data: {"error":null,"candidates":[{"content":{"role":"model","parts":[{"text":"deep thought","thought":true,"thoughtSignature":"sig-thought"}]}}]}

"#,
    );
    bytes.extend(bridge.feed(
        br#"data: {"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"id":"call_up_99","name":"read_file","args":{"path":"a"}},"thoughtSignature":"sig-call"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":4,"thoughtsTokenCount":25}}

"#,
    ));
    bytes.extend(bridge.finish());
    let events = sse_events(&String::from_utf8(bytes).unwrap());
    assert!(events.iter().any(|(ev, data)| ev == "content_block_delta"
        && data["delta"]["type"] == "thinking_delta"
        && data["delta"]["thinking"] == "deep thought"));
    assert!(events.iter().any(|(ev, data)| ev == "content_block_delta"
        && data["delta"]["type"] == "signature_delta"
        && data["delta"]["signature"] == "sumpter.gemini.v1.sig-thought"));
    // Cross-provider signature must be rejected if replayed to Anthropic.
    assert!(
        !sumpter_core::thinking_compat::is_valid_anthropic_signature(Some(
            "sumpter.gemini.v1.sig-thought"
        ))
    );
    assert!(events.iter().any(|(ev, data)| ev == "content_block_start"
        && data["content_block"]["type"] == "tool_use"
        && data["content_block"]["id"] == "call_up_99"));
    assert_eq!(bridge.usage(), (10, 4, 25));
    // Anthropic message_delta output_tokens includes thoughtsTokenCount (4 + 25 = 29).
    assert!(
        events
            .iter()
            .any(|(ev, data)| ev == "message_delta" && data["usage"]["output_tokens"] == 29)
    );
}

#[test]
fn gemini_zero_arg_replay_cached_tokens_and_unspecified_finish_reason() {
    // Zero-arg functionCall (missing `args`) matches Anthropic `{}` input for thoughtSignature replay.
    let replay = GeminiReplay {
        parts: vec![json!({"functionCall": {"name": "get_time"}, "thoughtSignature": "sig-z"})],
    };
    assert!(replay.matches_tool_use(&json!([
        {"type": "tool_use", "id": "t1", "name": "get_time", "input": {}}
    ])));

    // FINISH_REASON_UNSPECIFIED must not mark stream finished; cachedContentTokenCount must survive.
    let mut bridge = GeminiStreamBridge::new("msg_c".into(), "gemini-2.5-pro".into(), true);
    let _ = bridge.feed(
        br#"data: {"promptFeedback":{"blockReason":"BLOCK_REASON_UNSPECIFIED"},"candidates":[{"content":{"role":"model","parts":[{"text":"hi"}]},"finishReason":"FINISH_REASON_UNSPECIFIED"}],"usageMetadata":{"promptTokenCount":1000,"cachedContentTokenCount":900,"candidatesTokenCount":10,"thoughtsTokenCount":5}}

"#,
    );
    let tail = bridge.finish();
    assert!(matches!(
        bridge.terminal(),
        sumpter_core::bridge::BridgeTerminal::Failed(_)
    ));
    assert!(String::from_utf8_lossy(&tail).contains("without a finish reason"));

    // With STOP and subsequent usage chunk omitting thoughtsTokenCount, cache & reasoning survive.
    let mut ok_bridge = GeminiStreamBridge::new("msg_ok".into(), "gemini-2.5-pro".into(), true);
    let mut out = ok_bridge.feed(
        br#"data: {"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]}}],"usageMetadata":{"promptTokenCount":1000,"cachedContentTokenCount":900,"candidatesTokenCount":10,"thoughtsTokenCount":5}}

"#,
    );
    out.extend(ok_bridge.feed(
        br#"data: {"candidates":[{"content":{"role":"model","parts":[]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":1000,"cachedContentTokenCount":900,"candidatesTokenCount":12}}

"#,
    ));
    out.extend(ok_bridge.finish());
    let events = sse_events(&String::from_utf8(out).unwrap());
    assert!(events.iter().any(|(ev, data)| ev == "message_delta"
        && data["usage"]["input_tokens"] == 100
        && data["usage"]["cache_read_input_tokens"] == 900
        && data["usage"]["output_tokens"] == 17));
    assert_eq!(ok_bridge.usage(), (100, 12, 5));
}

#[test]
fn gemini_replay_preserves_parallel_slots_and_multi_turn_history() {
    use sumpter_core::bridge_gemini::try_make_gemini_body_with_history;

    // 第一轮有两个并行 functionCall，只有第二个带 thoughtSignature，不应错位填到第一个上。
    let turn1_replay = GeminiReplay {
        parts: vec![
            json!({"functionCall": {"name": "a_tool", "args": {"x": 1}}}),
            json!({"functionCall": {"name": "b_tool", "args": {"y": 2}}, "thoughtSignature": "sig-b"}),
        ],
    };
    let turn2_replay = GeminiReplay {
        parts: vec![
            json!({"functionCall": {"name": "c_tool", "args": {"z": 3}}, "thoughtSignature": "sig-c"}),
        ],
    };
    let req = request(json!({
        "model": "gemini-2.5-pro",
        "messages": [
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "c1", "name": "a_tool", "input": {"x": 1}},
                {"type": "tool_use", "id": "c2", "name": "b_tool", "input": {"y": 2}},
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "c1", "content": "r1"},
                {"type": "tool_result", "tool_use_id": "c2", "content": "r2"},
            ]},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "c3", "name": "c_tool", "input": {"z": 3}},
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "c3", "content": "r3"},
            ]},
        ],
    }));
    let body =
        try_make_gemini_body_with_history(&req, None, &[turn1_replay, turn2_replay]).unwrap();
    let t1_parts = body["contents"][0]["parts"].as_array().unwrap();
    assert!(t1_parts[0].get("thoughtSignature").is_none());
    assert_eq!(t1_parts[1]["thoughtSignature"], "sig-b");
    let t2_parts = body["contents"][2]["parts"].as_array().unwrap();
    assert_eq!(t2_parts[0]["thoughtSignature"], "sig-c");
}

#[test]
fn gemini_client_bridge_reads_message_start_usage_preserves_id_and_emits_error_on_truncation() {
    let mut bridge = GeminiClientBridge::new("gemini-2.5-pro".into(), false);
    let sse = [
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"model\":\"gemini-2.5-pro\",\"usage\":{\"input_tokens\":42}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_custom_9\",\"name\":\"read\",\"input\":{}}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":5}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    ]
    .concat();
    let mut out = bridge.feed(sse.as_bytes());
    out.extend(bridge.finish());
    let body: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(body["usageMetadata"]["promptTokenCount"], 42);
    assert_eq!(
        body["candidates"][0]["content"]["parts"][0]["functionCall"]["id"],
        "toolu_custom_9"
    );

    let mut truncated = GeminiClientBridge::new("gemini-2.5-pro".into(), true);
    let err_bytes = truncated.finish();
    assert!(!err_bytes.is_empty());
    let err_text = String::from_utf8(err_bytes).unwrap();
    assert!(err_text.contains("\"error\""), "{err_text}");
}

#[test]
fn interaction_steps_merge_fragmented_arguments_and_keep_real_signature() {
    let events = [
        json!({"event_type":"step.delta","index":0,"delta":{"type":"thought_summary","content":{"type":"text","text":"thinking"}}}),
        json!({"event_type":"step.delta","index":0,"delta":{"type":"thought_signature","signature":"sig-test"}}),
        json!({"event_type":"step.start","index":1,"step":{"type":"function_call","name":"weather","id":"call_1","arguments":{}}}),
        json!({"event_type":"step.delta","index":1,"delta":{"type":"arguments_delta","arguments":"{\"city\":"}}),
        json!({"event_type":"step.delta","index":1,"delta":{"type":"arguments_delta","arguments":"\"广州\"}"}}),
        json!({"event_type":"step.stop","index":1}),
        json!({"event_type":"interaction.completed","interaction":{"status":"requires_action","usage":{"total_input_tokens":10,"total_tool_use_tokens":2,"total_cached_tokens":3,"total_output_tokens":4,"total_thought_tokens":2}}}),
    ];
    let wire: String = events.iter().map(|v| format!("data: {v}\n\n")).collect();
    let mut bridge = GeminiStreamBridge::new("m".into(), "gemini".into(), false);
    for chunk in wire.as_bytes().chunks(7) {
        assert!(bridge.feed(chunk).is_empty());
    }
    let reply: Value = serde_json::from_slice(&bridge.finish()).unwrap();
    assert_eq!(reply["stop_reason"], "tool_use");
    assert_eq!(reply["content"][1]["id"], "call_1");
    assert_eq!(reply["content"][1]["input"]["city"], "广州");
    assert_eq!(reply["usage"]["input_tokens"], 9);
    assert_eq!(reply["usage"]["output_tokens"], 6);
    assert_eq!(bridge.replay_parts()[0]["thoughtSignature"], "sig-test");
}

#[test]
fn interaction_incomplete_or_truncated_is_not_success() {
    for tail in [
        "",
        "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"status\":\"incomplete\"}}\n\n",
        "data: {\"event_type\":\"error\",\"error\":{\"message\":\"failed\"}}\n\n",
    ] {
        let mut bridge = GeminiStreamBridge::new("m".into(), "gemini".into(), true);
        let mut bytes=bridge.feed(b"data: {\"event_type\":\"step.delta\",\"delta\":{\"type\":\"text\",\"text\":\"partial\"}}\n\n");
        bytes.extend(bridge.feed(tail.as_bytes()));
        bytes.extend(bridge.finish());
        let wire = String::from_utf8(bytes).unwrap();
        assert!(
            wire.contains("event: error") && !wire.contains("event: message_stop"),
            "{wire}"
        );
    }
}

#[test]
fn gemini_idless_function_call_and_response_pair_fifo() {
    let body = json!({
        "contents": [
            {"role": "user", "parts": [{"text": "check two cities"}]},
            {
                "role": "model",
                "parts": [
                    {"functionCall": {"name": "weather", "args": {"city": "tokyo"}}},
                    {"functionCall": {"name": "weather", "args": {"city": "osaka"}}}
                ]
            },
            {
                "role": "user",
                "parts": [
                    {"functionResponse": {"name": "weather", "response": {"output": "sunny"}}},
                    {"functionResponse": {"name": "weather", "response": {"output": "rainy"}}}
                ]
            }
        ]
    });
    let converted = gemini_to_anthropic(&body, "gemini-2.5-pro").unwrap();
    let assistant_blocks = converted["messages"][1]["content"].as_array().unwrap();
    let user_blocks = converted["messages"][2]["content"].as_array().unwrap();
    assert_eq!(assistant_blocks[0]["id"], user_blocks[0]["tool_use_id"]);
    assert_eq!(assistant_blocks[1]["id"], user_blocks[1]["tool_use_id"]);
    assert_ne!(assistant_blocks[0]["id"], assistant_blocks[1]["id"]);
}

#[test]
fn gemini_inline_data_rejects_non_image_mime() {
    let body = json!({
        "contents": [{
            "role": "user",
            "parts": [{"inlineData": {"mimeType": "application/pdf", "data": "JVBERi0x"}}]
        }]
    });
    let err = gemini_to_anthropic(&body, "gemini-2.5-pro").unwrap_err();
    assert!(err.to_string().contains("inlineData:application/pdf"));
}

#[test]
fn gemini_to_anthropic_merges_consecutive_same_role_contents() {
    let body = json!({
        "contents": [
            {"role": "user", "parts": [{"text": "first"}]},
            {"role": "user", "parts": [{"text": "second"}]},
            {"role": "model", "parts": [{"text": "reply"}]}
        ]
    });
    let converted = gemini_to_anthropic(&body, "gemini-2.5-pro").unwrap();
    let messages = converted["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"].as_array().unwrap().len(), 2);
}

#[test]
fn gemini_snake_case_keys_normalize_without_mutating_caller_args() {
    let body = json!({
        "system_instruction": {"parts": [{"text": "be brief"}]},
        "contents": [
            {
                "role": "user",
                "parts": [
                    {"text": "hi"},
                    {"inline_data": {"mime_type": "image/png", "data": "iVBORw0KGgo="}}
                ]
            },
            {
                "role": "model",
                "parts": [{
                    "function_call": {
                        "name": "lookup",
                        "args": {"mime_type": "keep_me", "inline_data": 1}
                    }
                }]
            }
        ],
        "generation_config": {
            "max_output_tokens": 512,
            "top_p": 0.9,
            "stop_sequences": ["END"]
        }
    });
    check_gemini_to_anthropic(&body, "gemini-2.5-pro").unwrap();
    let converted = gemini_to_anthropic(&body, "gemini-2.5-pro").unwrap();
    assert_eq!(converted["system"], "be brief");
    assert_eq!(converted["max_tokens"], 512);
    assert_eq!(converted["top_p"], 0.9);
    assert_eq!(converted["stop_sequences"], json!(["END"]));
    assert_eq!(
        converted["messages"][1]["content"][0]["input"],
        json!({"mime_type": "keep_me", "inline_data": 1})
    );
}

#[test]
fn interaction_to_anthropic_skips_thought_accepts_summaries_and_defaults_max_tokens() {
    let body = json!({
        "model": "gemini-2.5-pro",
        "store": false,
        "input": [
            {"type": "user_input", "content": [{"type": "text", "text": "hello"}]},
            {"type": "thought", "summary": [{"type": "text", "text": "internal"}]},
            {"type": "model_output", "content": [{"type": "text", "text": "world"}]}
        ],
        "generation_config": {
            "thinking_level": "medium",
            "thinking_summaries": "auto"
        }
    });
    let converted =
        sumpter_core::bridge_gemini::interaction_to_anthropic(&body, "gemini-2.5-pro").unwrap();
    assert_eq!(converted["max_tokens"], 32000);
    assert_eq!(converted["output_config"]["effort"], "medium");
    assert_eq!(converted["messages"].as_array().unwrap().len(), 2);
}

#[test]
fn anthropic_thinking_budget_maps_to_gemini_thinking_config() {
    let request = RoutingRequest::from_value(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 8192,
        "thinking": {"type": "enabled", "budget_tokens": 6000},
        "messages": [{"role": "user", "content": "hi"}]
    }))
    .unwrap();
    let body = try_make_gemini_body(&request, None, None).unwrap();
    assert_eq!(
        body["generationConfig"]["thinkingConfig"],
        json!({"thinkingBudget": 6000, "includeThoughts": true})
    );
    let interaction =
        sumpter_core::bridge_gemini::make_interaction(&body, "gemini-2.5-pro", None).unwrap();
    assert_eq!(
        interaction["generation_config"]["thinking_level"],
        json!("medium")
    );
    assert_eq!(
        interaction["generation_config"]["thinking_summaries"],
        json!("auto")
    );
}

#[test]
fn gemini_split_usage_frames_and_nested_cache_creation_do_not_double_or_under_count() {
    use sumpter_core::bridge::SseBridge;
    // 1. GeminiStreamBridge: frame 1 reports promptTokenCount=1000, frame 2 reports cachedContentTokenCount=900 only.
    let mut stream_bridge =
        GeminiStreamBridge::new("msg_g1".into(), "gemini-2.5-pro".into(), false);
    let mut out = Vec::new();
    out.extend(stream_bridge.feed(
        br#"data: {"candidates":[{"content":{"parts":[{"text":"hi"}]}}],"usageMetadata":{"promptTokenCount":1000,"toolUsePromptTokenCount":50}}"#,
    ));
    out.extend(stream_bridge.feed(b"\n\n"));
    out.extend(stream_bridge.feed(
        br#"data: {"candidates":[{"content":{"parts":[]},"finishReason":"STOP"}],"usageMetadata":{"cachedContentTokenCount":900,"candidatesTokenCount":20}}"#,
    ));
    out.extend(stream_bridge.feed(b"\n\n"));
    out.extend(stream_bridge.finish());
    let rendered: Value = serde_json::from_slice(&out).unwrap();
    // Fresh input = (1000 + 50) - 900 = 150 (NOT 1050 + 900!).
    assert_eq!(rendered["usage"]["input_tokens"], 150);
    assert_eq!(rendered["usage"]["cache_read_input_tokens"], 900);
    assert_eq!(rendered["usage"]["output_tokens"], 20);

    // 2. GeminiClientBridge: nested usage.cache_creation + initial content_block_start text.
    let mut client_bridge = GeminiClientBridge::new("gemini-2.5-pro".into(), false);
    let mut client_out = Vec::new();
    for ev in [
        json!({"type": "message_start", "message": {"model": "claude-sonnet-4-6", "usage": {"input_tokens": 100, "cache_read_input_tokens": 200, "cache_creation": {"ephemeral_5m_input_tokens": 300}}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": "hello"}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": ""}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
    ] {
        client_out.extend(client_bridge.feed(format!("data: {ev}\n\n").as_bytes()));
    }
    let gem_resp: Value = serde_json::from_slice(&client_out).unwrap();
    assert_eq!(
        gem_resp["candidates"][0]["content"]["parts"][0]["text"],
        "hello"
    );
    assert_eq!(gem_resp["usageMetadata"]["promptTokenCount"], 600);
    assert_eq!(gem_resp["usageMetadata"]["cachedContentTokenCount"], 200);
    assert_eq!(gem_resp["usageMetadata"]["candidatesTokenCount"], 5);

    // 3. interaction_to_anthropic ignores null optional fields and rejects non-image MIME.
    let null_cfg = json!({
        "model": "gemini-2.5-pro",
        "store": false,
        "input": "hi",
        "system_instruction": null,
        "tools": [{"type": "function", "name": "ping", "parameters": null}],
        "generation_config": {"max_output_tokens": null, "temperature": null}
    });
    let converted =
        sumpter_core::bridge_gemini::interaction_to_anthropic(&null_cfg, "gemini-2.5-pro").unwrap();
    assert_eq!(converted["max_tokens"], 32000);
    assert!(converted.get("system").is_none());
    assert_eq!(converted["tools"][0]["input_schema"]["type"], "object");

    let bad_mime = json!({
        "model": "gemini-2.5-pro",
        "store": false,
        "input": [{"type": "image", "mime_type": "application/pdf", "data": "AAAA"}]
    });
    assert!(
        sumpter_core::bridge_gemini::interaction_to_anthropic(&bad_mime, "gemini-2.5-pro").is_err()
    );
}
