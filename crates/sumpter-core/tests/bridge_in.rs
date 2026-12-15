//! 入站 OpenAI 兼容层测试:请求转换器(chat/Responses → Anthropic)与
//! 反向流桥(Anthropic SSE → chat chunks / Responses SSE),含分片投喂。

use serde_json::{Value, json};
use sumpter_core::bridge::SseBridge;
use sumpter_core::bridge_in::{
    ChatClientBridge, ResponsesClientBridge, chat_to_anthropic, check_chat_to_anthropic,
    check_responses_to_anthropic, client_wants_stream, responses_to_anthropic,
    try_chat_to_anthropic, try_responses_to_anthropic,
};

// ---------------------------------------------------------------------------
// 请求侧:chat → anthropic
// ---------------------------------------------------------------------------

#[test]
fn chat_parallel_tool_calls_maps_to_anthropic_flag() {
    // 显式 false → Anthropic 的 disable_parallel_tool_use;没给 tool_choice 时补 auto,
    // 否则这个约束没有挂载点。
    let body = json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"type": "function", "function": {"name": "Read",
                   "parameters": {"type": "object"}}}],
        "parallel_tool_calls": false,
    });
    assert!(check_chat_to_anthropic(&body).is_ok());
    assert_eq!(
        chat_to_anthropic(&body).unwrap()["tool_choice"],
        json!({"type": "auto", "disable_parallel_tool_use": true})
    );

    // 已有的 tool_choice 保留,只叠加开关。
    let with_choice = json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"type": "function", "function": {"name": "Read",
                   "parameters": {"type": "object"}}}],
        "tool_choice": "required",
        "parallel_tool_calls": false,
    });
    assert_eq!(
        chat_to_anthropic(&with_choice).unwrap()["tool_choice"],
        json!({"type": "any", "disable_parallel_tool_use": true})
    );

    // 缺省与 true 都不改写目标协议默认行为。
    let defaulted = json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"type": "function", "function": {"name": "Read",
                   "parameters": {"type": "object"}}}],
        "tool_choice": "auto",
    });
    assert_eq!(
        chat_to_anthropic(&defaulted).unwrap()["tool_choice"],
        json!({"type": "auto"})
    );

    let bad = json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hi"}],
        "parallel_tool_calls": "no",
    });
    assert!(
        check_chat_to_anthropic(&bad)
            .unwrap_err()
            .to_string()
            .contains("parallel_tool_calls")
    );
}

#[test]
fn chat_preserves_explicit_strict_tools() {
    let body = json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"type": "function", "function": {"name": "Read", "strict": true,
                   "parameters": {"type": "object"}}}],
    });
    assert!(check_chat_to_anthropic(&body).is_ok());
    // schema 和采样约束都照原样前送。
    let tools = chat_to_anthropic(&body).unwrap()["tools"].clone();
    assert_eq!(tools[0]["input_schema"], json!({"type": "object"}));
    assert_eq!(tools[0]["strict"], true);
}

#[test]
fn chat_basic_conversion() {
    let body = json!({
        "model": "claude-sonnet-5",
        "messages": [
            {"role": "system", "content": "be brief"},
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "hello"},
            {"role": "user", "content": [{"type": "text", "text": "again"}]},
        ],
        "max_tokens": 128,
        "temperature": 0.5,
        "stop": ["</x>"],
        "stream": false,
    });
    let out = chat_to_anthropic(&body).unwrap();
    assert_eq!(out["model"], "claude-sonnet-5");
    assert_eq!(out["system"], "be brief");
    assert_eq!(out["max_tokens"], 128);
    assert_eq!(out["temperature"], 0.5);
    assert_eq!(out["stop_sequences"], json!(["</x>"]));
    // 内部恒流式,客户端非流式由响应桥聚合。
    assert_eq!(out["stream"], true);
    assert!(!client_wants_stream(&body));
    let messages = out["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"][0]["text"], "hi");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[2]["content"][0]["text"], "again");
}
#[test]
fn chat_tools_and_tool_history_roundtrip() {
    let body = json!({
        "model": "claude-sonnet-5",
        "messages": [
            {"role": "user", "content": "run ls"},
            {"role": "assistant", "content": null, "tool_calls": [{
                "id": "call_1", "type": "function",
                "function": {"name": "shell", "arguments": "{\"cmd\":[\"ls\"]}"},
            }]},
            {"role": "tool", "tool_call_id": "call_1", "content": "a.txt"},
        ],
        "tools": [{"type": "function", "function": {
            "name": "shell", "description": "run", "parameters": {"type": "object", "properties": {}},
        }}],
        "tool_choice": "auto",
    });
    let out = chat_to_anthropic(&body).unwrap();
    let messages = out["messages"].as_array().unwrap();
    assert_eq!(messages[1]["content"][0]["type"], "tool_use");
    assert_eq!(messages[1]["content"][0]["id"], "call_1");
    assert_eq!(messages[1]["content"][0]["input"]["cmd"], json!(["ls"]));
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(messages[2]["content"][0]["type"], "tool_result");
    assert_eq!(messages[2]["content"][0]["tool_use_id"], "call_1");
    assert_eq!(messages[2]["content"][0]["content"], "a.txt");
    let tools = out["tools"].as_array().unwrap();
    assert_eq!(tools[0]["name"], "shell");
    assert!(tools[0]["input_schema"].is_object());
    assert_eq!(out["tool_choice"], json!({"type": "auto"}));
}

#[test]
fn chat_effort_and_defaults() {
    let body = json!({
        "model": "claude-opus-5",
        "messages": [{"role": "user", "content": "hi"}],
        "reasoning_effort": "high",
    });
    let out = chat_to_anthropic(&body).unwrap();
    assert_eq!(out["model"], "claude-opus-5(high)");
    assert_eq!(out["max_tokens"], 32000); // 缺省回落
    // 模型名自带后缀时客户端参数让位。
    let body2 = json!({
        "model": "claude-opus-5(low)",
        "messages": [{"role": "user", "content": "hi"}],
        "reasoning_effort": "high",
    });
    assert_eq!(
        chat_to_anthropic(&body2).unwrap()["model"],
        "claude-opus-5(low)"
    );
}

#[test]
fn chat_rejects_bad_bodies() {
    assert!(chat_to_anthropic(&json!([])).is_err());
    assert!(chat_to_anthropic(&json!({"messages": []})).is_err());
    assert!(chat_to_anthropic(&json!({"model": "m", "messages": []})).is_err());
}

#[test]
fn chat_checker_rejects_lossy_content_and_tool_shapes() {
    // 图片有等价映射 → 放行,并且转换器真的把它变成 Anthropic image 块
    // (而不是像旧实现那样压平成文本)。
    let image = json!({
        "model": "m",
        "messages": [{"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": "https://example.invalid/a.png"}}
        ]}],
    });
    assert!(check_chat_to_anthropic(&image).is_ok());
    let converted = chat_to_anthropic(&image).unwrap();
    assert_eq!(
        converted["messages"][0]["content"][0],
        json!({"type": "image", "source": {"type": "url", "url": "https://example.invalid/a.png"}})
    );

    // data URL → base64 源。
    let data_image = json!({
        "model": "m",
        "messages": [{"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
        ]}],
    });
    let converted = chat_to_anthropic(&data_image).unwrap();
    assert_eq!(
        converted["messages"][0]["content"][0],
        json!({"type": "image",
               "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}})
    );

    // 目标协议里没有等价位置的来源必须拒绝,不能隐式取回或压平。
    let file_id = json!({
        "model": "m",
        "messages": [{"role": "user", "content": [
            {"type": "input_image", "image_url": "file-abc123"}
        ]}],
    });
    assert!(
        check_chat_to_anthropic(&file_id)
            .unwrap_err()
            .to_string()
            .contains("source")
    );

    let citations = json!({
        "model": "m",
        "messages": [{"role": "user", "content": [{
            "type": "text", "text": "quoted",
            "citations": [{"url": "https://example.invalid"}]
        }]}],
    });
    assert!(
        check_chat_to_anthropic(&citations)
            .unwrap_err()
            .to_string()
            .contains("citations")
    );

    let malformed_arguments = json!({
        "model": "m",
        "messages": [
            {"role": "user", "content": "run"},
            {"role": "assistant", "tool_calls": [{
                "id": "call_1", "type": "function",
                "function": {"name": "shell", "arguments": "not-json"}
            }]}
        ]
    });
    assert!(
        try_chat_to_anthropic(&malformed_arguments)
            .unwrap_err()
            .to_string()
            .contains("must be a JSON object")
    );

    let custom_tool = json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"type": "custom", "name": "shell"}],
    });
    assert!(
        check_chat_to_anthropic(&custom_tool)
            .unwrap_err()
            .to_string()
            .contains("unsupported tool type `custom`")
    );
}

// ---------------------------------------------------------------------------
// 请求侧:responses → anthropic
// ---------------------------------------------------------------------------

#[test]
fn responses_conversion_with_tools() {
    let body = json!({
        "model": "claude-sonnet-5",
        "instructions": "you are codex",
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "ls"}]},
            {"type": "reasoning", "summary": []},
            {"type": "function_call", "call_id": "call_9", "name": "shell",
             "arguments": "{\"cmd\":[\"ls\"]}"},
            {"type": "function_call_output", "call_id": "call_9", "output": "a.txt"},
        ],
        "tools": [
            {"type": "function", "name": "shell", "description": "run",
             "parameters": {"type": "object"}},
            {"type": "web_search", "name": "must-not-be-normalized"},
        ],
        "tool_choice": "required",
        "max_output_tokens": 999,
        "reasoning": {"effort": "medium"},
        "stream": true,
    });
    let out = responses_to_anthropic(&body).unwrap();
    assert_eq!(out["model"], "claude-sonnet-5(medium)");
    assert_eq!(out["system"], "you are codex");
    assert_eq!(out["max_tokens"], 999);
    let messages = out["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3); // user / assistant(tool_use) / user(tool_result)
    assert_eq!(messages[1]["content"][0]["type"], "tool_use");
    assert_eq!(messages[1]["content"][0]["id"], "call_9");
    assert_eq!(messages[2]["content"][0]["type"], "tool_result");
    let tools = out["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1); // 宽松归一化仍忽略 Responses 内建工具
    assert_eq!(out["tool_choice"], json!({"type": "any"}));
    assert!(client_wants_stream(&body));
}

#[test]
fn responses_string_input_and_bare_message() {
    let out = responses_to_anthropic(&json!({"model": "m", "input": "hi"})).unwrap();
    assert_eq!(out["messages"][0]["content"][0]["text"], "hi");
    // 无 type 带 role 的裸消息(SDK 简写)。
    let out2 = responses_to_anthropic(&json!({
        "model": "m",
        "input": [{"role": "user", "content": "yo"}],
    }))
    .unwrap();
    assert_eq!(out2["messages"][0]["content"][0]["text"], "yo");
}

#[test]
fn responses_checker_rejects_reasoning_unknown_blocks_and_builtin_tools() {
    let reasoning = json!({
        "model": "m",
        "input": [
            {"type": "message", "role": "user", "content": "hi"},
            {"type": "reasoning", "summary": [
                {"type": "summary_text", "text": "private chain"}
            ]}
        ]
    });
    assert!(
        check_responses_to_anthropic(&reasoning)
            .unwrap_err()
            .to_string()
            .contains("reasoning")
    );

    let unknown = json!({
        "model": "m",
        "input": [
            {"type": "message", "role": "user", "content": "hi"},
            {"type": "computer_call", "id": "c1"}
        ]
    });
    assert!(
        check_responses_to_anthropic(&unknown)
            .unwrap_err()
            .to_string()
            .contains("computer_call")
    );

    let builtin = json!({
        "model": "m",
        "input": "search",
        "tools": [{"type": "web_search"}]
    });
    assert!(
        try_responses_to_anthropic(&builtin)
            .unwrap_err()
            .to_string()
            .contains("unsupported tool type `web_search`")
    );

    // 空 reasoning 占位没有正文/签名，不造成可观察信息丢失。
    let empty_reasoning = json!({
        "model": "m",
        "input": [
            {"type": "message", "role": "user", "content": "hi"},
            {"type": "reasoning", "summary": []}
        ]
    });
    assert!(check_responses_to_anthropic(&empty_reasoning).is_ok());
}

#[test]
fn translator_checker_handles_tool_choice_without_tools_and_include() {
    for tool_choice in ["auto", "none"] {
        let chat = json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "tool_choice": tool_choice,
        });
        assert!(check_chat_to_anthropic(&chat).is_ok());

        let responses = json!({
            "model": "m",
            "input": "hi",
            "tool_choice": tool_choice,
            "include": [],
        });
        assert!(check_responses_to_anthropic(&responses).is_ok());
    }

    let required_without_tools = json!({
        "model": "m",
        "input": "hi",
        "tool_choice": "required",
    });
    assert!(
        check_responses_to_anthropic(&required_without_tools)
            .unwrap_err()
            .to_string()
            .contains("tool_choice")
    );

    let include = json!({
        "model": "m",
        "input": "hi",
        "include": ["reasoning.encrypted_content"],
    });
    assert!(
        check_responses_to_anthropic(&include)
            .unwrap_err()
            .to_string()
            .contains("include")
    );

    let missing_output = json!({
        "model": "m",
        "input": [{"type": "function_call_output", "call_id": "call_1"}],
    });
    assert!(
        check_responses_to_anthropic(&missing_output)
            .unwrap_err()
            .to_string()
            .contains("output is required")
    );

    let missing_tool_content = json!({
        "model": "m",
        "messages": [{"role": "tool", "tool_call_id": "call_1"}],
    });
    assert!(
        check_chat_to_anthropic(&missing_tool_content)
            .unwrap_err()
            .to_string()
            .contains("content is required")
    );

    // 显式 strict 与 schema 一并保留；非布尔值仍然拒绝。
    let strict_tool = json!({
        "model": "m",
        "input": "hi",
        "tools": [{
            "type": "function",
            "name": "shell",
            "parameters": {"type": "object"},
            "strict": true
        }],
    });
    assert!(check_responses_to_anthropic(&strict_tool).is_ok());
    let bad_strict = json!({
        "model": "m",
        "input": "hi",
        "tools": [{
            "type": "function",
            "name": "shell",
            "parameters": {"type": "object"},
            "strict": "yes"
        }],
    });
    assert!(
        check_responses_to_anthropic(&bad_strict)
            .unwrap_err()
            .to_string()
            .contains("strict")
    );

    let non_strict_tool = json!({
        "model": "m",
        "input": "hi",
        "tools": [{
            "type": "function",
            "name": "shell",
            "parameters": {"type": "object"},
            "strict": false
        }],
    });
    assert!(check_responses_to_anthropic(&non_strict_tool).is_ok());

    let invalid_choice = json!({
        "model": "m",
        "input": "hi",
        "tools": [{"type": "function", "name": "shell"}],
        "tool_choice": {"type": "auto"},
    });
    assert!(
        check_responses_to_anthropic(&invalid_choice)
            .unwrap_err()
            .to_string()
            .contains("tool_choice")
    );
}

// ---------------------------------------------------------------------------
// 响应侧公共 fixture:一段带 text + thinking + tool_use 的 Anthropic SSE
// ---------------------------------------------------------------------------

fn anthropic_sse() -> String {
    [
        r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_1","model":"claude-up","usage":{"input_tokens":10}}}"#,
        r#"event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
        r#"event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"mull"}}"#,
        r#"event: content_block_stop
data: {"type":"content_block_stop","index":0}"#,
        r#"event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
        r#"event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"I'll run ls."}}"#,
        r#"event: content_block_stop
data: {"type":"content_block_stop","index":1}"#,
        r#"event: content_block_start
data: {"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_7","name":"shell","input":{}}}"#,
        r#"event: content_block_delta
data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"cmd\":"}}"#,
        r#"event: content_block_delta
data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"[\"ls\"]}"}}"#,
        r#"event: content_block_stop
data: {"type":"content_block_stop","index":2}"#,
        r#"event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":42}}"#,
        r#"event: message_stop
data: {"type":"message_stop"}"#,
    ]
    .map(|block| format!("{block}\n\n"))
    .join("")
}

#[test]
fn responses_output_limit_is_incomplete_in_stream_json_and_bridge_state() {
    use sumpter_core::bridge::BridgeTerminal;
    for stream in [false, true] {
        let input = anthropic_sse_with_late_input_usage().replace("end_turn", "max_tokens");
        let mut bridge = ResponsesClientBridge::new("limit".into(), "fallback".into(), stream);
        let mut out = Vec::new();
        for chunk in input.as_bytes().chunks(7) {
            out.extend(bridge.feed(chunk));
        }
        out.extend(bridge.finish());
        assert_eq!(
            bridge.terminal(),
            BridgeTerminal::Incomplete("max_output_tokens".into())
        );
        let rendered = String::from_utf8(out).unwrap();
        let response = if stream {
            let terminal: Value = rendered
                .split("\n\n")
                .filter_map(|block| block.lines().find_map(|line| line.strip_prefix("data: ")))
                .filter_map(|data| serde_json::from_str::<Value>(data).ok())
                .find(|event| event["type"] == "response.incomplete")
                .expect("incomplete event");
            assert!(!rendered.contains("response.completed"));
            terminal["response"].clone()
        } else {
            serde_json::from_str(&rendered).unwrap()
        };
        assert_eq!(response["status"], "incomplete");
        assert_eq!(
            response["incomplete_details"]["reason"],
            "max_output_tokens"
        );
        assert!(response["usage"]["input_tokens"].as_u64().unwrap() > 0);
        assert!(response["usage"]["output_tokens"].as_u64().unwrap() > 0);
        assert!(!response["output"].as_array().unwrap().is_empty());
    }
}

/// 按奇数步长分片投喂,验证跨 chunk 拼装。
fn feed_in_pieces(bridge: &mut dyn SseBridge, raw: &str, step: usize) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::new();
    for chunk in bytes.chunks(step) {
        out.extend(bridge.feed(chunk));
    }
    out.extend(bridge.finish());
    String::from_utf8(out).unwrap()
}

fn data_jsons(text: &str) -> Vec<Value> {
    text.split("\n\n")
        .filter_map(|block| {
            block
                .lines()
                .find_map(|l| l.strip_prefix("data: "))
                .filter(|p| *p != "[DONE]")
                .and_then(|p| serde_json::from_str(p).ok())
        })
        .collect()
}

/// 出站桥发出的 `message_start` 只能写 input_tokens=0(那时上游还没报 usage),
/// 真实输入量出现在 `message_delta` 的 usage 里。客户端方言桥必须两处都读,
/// 否则双桥(Chat/Responses 客户端经另一个协议上游)会把 prompt_tokens 记成 0。
fn anthropic_sse_with_late_input_usage() -> String {
    [
        r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_2","model":"claude-up","usage":{"input_tokens":0,"output_tokens":0}}}"#,
        r#"event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        r#"event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}"#,
        r#"event: content_block_stop
data: {"type":"content_block_stop","index":0}"#,
        r#"event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":37,"output_tokens":5}}"#,
        r#"event: message_stop
data: {"type":"message_stop"}"#,
    ]
    .map(|block| format!("{block}\n\n"))
    .join("")
}

#[test]
fn chat_bridge_takes_input_tokens_from_message_delta() {
    let mut bridge = ChatClientBridge::new("m1".into(), "fallback".into(), false);
    let out = feed_in_pieces(&mut bridge, &anthropic_sse_with_late_input_usage(), 7);
    let completion: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(completion["usage"]["prompt_tokens"], 37);
    assert_eq!(completion["usage"]["completion_tokens"], 5);
    assert_eq!(completion["usage"]["total_tokens"], 42);
}

#[test]
fn responses_bridge_takes_input_tokens_from_message_delta() {
    let mut bridge = ResponsesClientBridge::new("m1".into(), "fallback".into(), false);
    let out = feed_in_pieces(&mut bridge, &anthropic_sse_with_late_input_usage(), 5);
    let response: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(response["usage"]["input_tokens"], 37);
    assert_eq!(response["usage"]["output_tokens"], 5);
}

// ---------------------------------------------------------------------------
// chat 反向桥
// ---------------------------------------------------------------------------

#[test]
fn chat_bridge_streams_text_and_tool_calls() {
    let mut bridge = ChatClientBridge::new("m1".into(), "fallback".into(), true);
    let out = feed_in_pieces(&mut bridge, &anthropic_sse(), 7);
    assert!(out.ends_with("data: [DONE]\n\n"));
    let chunks = data_jsons(&out);
    // message_start 模型覆盖 fallback。
    assert!(chunks.iter().all(|c| c["model"] == "claude-up"));
    let text: String = chunks
        .iter()
        .filter_map(|c| c["choices"][0]["delta"]["content"].as_str())
        .collect();
    assert_eq!(text, "I'll run ls.");
    let args: String = chunks
        .iter()
        .filter_map(|c| c["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"].as_str())
        .collect();
    assert_eq!(args, r#"{"cmd":["ls"]}"#);
    let last = chunks.last().unwrap();
    assert_eq!(last["choices"][0]["finish_reason"], "tool_calls");
    assert_eq!(last["usage"]["prompt_tokens"], 10);
    assert_eq!(last["usage"]["completion_tokens"], 42);
    // thinking 映射到 reasoning_content，不外漏到正文 content。
    assert!(!text.contains("mull"));
    let reasoning: String = chunks
        .iter()
        .filter_map(|c| c["choices"][0]["delta"]["reasoning_content"].as_str())
        .collect();
    assert_eq!(reasoning, "mull");
}

#[test]
fn chat_bridge_aggregates_non_stream() {
    let mut bridge = ChatClientBridge::new("m1".into(), "fallback".into(), false);
    let out = feed_in_pieces(&mut bridge, &anthropic_sse(), 11);
    let completion: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(completion["object"], "chat.completion");
    let message = &completion["choices"][0]["message"];
    assert_eq!(message["content"], "I'll run ls.");
    assert_eq!(message["reasoning_content"], "mull");
    assert_eq!(message["tool_calls"][0]["id"], "toolu_7");
    assert_eq!(
        message["tool_calls"][0]["function"]["arguments"],
        r#"{"cmd":["ls"]}"#
    );
    assert_eq!(completion["choices"][0]["finish_reason"], "tool_calls");
    assert_eq!(completion["usage"]["total_tokens"], 52);
}

// ---------------------------------------------------------------------------
// Responses 反向桥
// ---------------------------------------------------------------------------

#[test]
fn responses_bridge_streams_items_and_completed() {
    let mut bridge = ResponsesClientBridge::new("m1".into(), "fallback".into(), true);
    let out = feed_in_pieces(&mut bridge, &anthropic_sse(), 9);
    assert!(out.contains("event: response.created\n"));
    assert!(out.contains("event: response.reasoning_summary_text.delta\n"));
    assert!(out.contains("event: response.output_text.delta\n"));
    assert!(out.contains("event: response.function_call_arguments.delta\n"));
    assert!(out.contains("event: response.completed\n"));
    let events = data_jsons(&out);
    let completed = events
        .iter()
        .find(|e| e["type"] == "response.completed")
        .unwrap();
    let output = completed["response"]["output"].as_array().unwrap();
    assert_eq!(output.len(), 3);
    assert_eq!(output[0]["type"], "reasoning");
    assert_eq!(output[0]["summary"][0]["text"], "mull");
    assert_eq!(output[1]["type"], "message");
    assert_eq!(output[1]["content"][0]["text"], "I'll run ls.");
    assert_eq!(output[2]["type"], "function_call");
    assert_eq!(output[2]["call_id"], "toolu_7");
    assert_eq!(output[2]["name"], "shell");
    assert_eq!(output[2]["arguments"], r#"{"cmd":["ls"]}"#);
    assert_eq!(completed["response"]["usage"]["input_tokens"], 10);
    assert_eq!(completed["response"]["usage"]["output_tokens"], 42);
    // function_call 项在流中间就完整给出(output_item.done),Codex 靠它拿参数。
    let item_done = events
        .iter()
        .filter(|e| e["type"] == "response.output_item.done")
        .find(|e| e["item"]["type"] == "function_call")
        .unwrap();
    assert_eq!(item_done["item"]["arguments"], r#"{"cmd":["ls"]}"#);
}

#[test]
fn responses_bridge_aggregates_non_stream() {
    let mut bridge = ResponsesClientBridge::new("m1".into(), "fallback".into(), false);
    let out = feed_in_pieces(&mut bridge, &anthropic_sse(), 13);
    let response: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(response["object"], "response");
    assert_eq!(response["status"], "completed");
    assert_eq!(response["model"], "claude-up");
    assert_eq!(response["output"].as_array().unwrap().len(), 3);
}

#[test]
fn bridges_report_error_when_upstream_truncated() {
    // 上游中途断流(无 message_stop)必须显式报错,不能伪造成功尾。
    let partial = anthropic_sse();
    let cut = partial.split("event: message_delta").next().unwrap();
    let mut chat = ChatClientBridge::new("m1".into(), "m".into(), true);
    let out = String::from_utf8({
        let mut v = chat.feed(cut.as_bytes());
        v.extend(chat.finish());
        v
    })
    .unwrap();
    assert!(out.contains("api_error"));
    let mut responses = ResponsesClientBridge::new("m1".into(), "m".into(), true);
    let out2 = String::from_utf8({
        let mut v = responses.feed(cut.as_bytes());
        v.extend(responses.finish());
        v
    })
    .unwrap();
    assert!(out2.contains("event: error\n"));
}

// ---------------------------------------------------------------------------
// 推理历史的往返
// ---------------------------------------------------------------------------

/// 带签名的 thinking 块:签名在块末尾的单独增量里。
fn anthropic_sse_with_thinking_signature() -> String {
    [
        r#"event: message_start
data: {"type":"message_start","message":{"id":"m","model":"up","usage":{"input_tokens":3}}}"#,
        r#"event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
        r#"event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"mull"}}"#,
        r#"event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-1"}}"#,
        r#"event: content_block_stop
data: {"type":"content_block_stop","index":0}"#,
        r#"event: content_block_stop
data: {"type":"content_block_stop","index":0}"#,
        r#"event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":3,"output_tokens":2}}"#,
        r#"event: message_stop
data: {"type":"message_stop"}"#,
    ]
    .map(|block| format!("{block}\n\n"))
    .join("")
}

/// 我们发给 Responses 客户端的推理项必须能被自己收回来:否则多轮推理在转换面上
/// 会「发得出去、收不回来」,下一轮直接被自己的检查拒掉。
#[test]
fn reasoning_round_trips_through_the_responses_client() {
    let mut bridge = ResponsesClientBridge::new("m1".into(), "fallback".into(), false);
    let out = feed_in_pieces(&mut bridge, &anthropic_sse_with_thinking_signature(), 9);
    let response: Value = serde_json::from_str(&out).unwrap();
    let item = response["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "reasoning")
        .expect("reasoning 项");
    assert_eq!(item["summary"][0]["text"], "mull");
    let envelope = item["encrypted_content"]
        .as_str()
        .expect("必须带上可回传的封装");

    // 客户端原样回传 → 还原成 thinking 块,历史推理与签名都保住。
    let echoed = json!({
        "model": "claude-opus-5",
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "reasoning", "id": "rs_1", "encrypted_content": envelope,
             "summary": [{"type": "summary_text", "text": "mull"}]},
            {"type": "message", "role": "assistant",
             "content": [{"type": "output_text", "text": "ok"}]},
        ],
    });
    assert!(
        check_responses_to_anthropic(&echoed).is_ok(),
        "自己发出去的推理项必须能收回来"
    );
    let converted = responses_to_anthropic(&echoed).unwrap();
    let thinking = converted["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().cloned().unwrap_or_default())
        .find(|block| block["type"] == "thinking")
        .expect("还原出的 thinking 块");
    assert_eq!(thinking["thinking"], "mull");
    assert_eq!(thinking["signature"], "sig-1");
}

/// 别家的密文解不出来,仍然拒绝 —— 不能把无法回放的历史当成可回放的送上去。
#[test]
fn foreign_reasoning_ciphertext_is_still_rejected() {
    let foreign = json!({
        "model": "claude-opus-5",
        "input": [
            {"type": "reasoning", "id": "rs_1", "encrypted_content": "gAAAAABforeign",
             "summary": []},
        ],
    });
    assert!(check_responses_to_anthropic(&foreign).is_err());

    // 前缀对但内容不是我们的 JSON:同样按无法回放处理。
    let malformed = json!({
        "model": "claude-opus-5",
        "input": [
            {"type": "reasoning", "id": "rs_1", "encrypted_content": "sumpter.v1.not-json",
             "summary": []},
        ],
    });
    assert!(check_responses_to_anthropic(&malformed).is_err());
}

#[test]
fn redacted_thinking_and_unsigned_thinking_round_trip_cleanly() {
    let sse = [
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"model\":\"up\",\"usage\":{\"input_tokens\":3}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"opaque-xyz\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"unsigned\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"text_delta\",\"text\":\"done\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":3,\"output_tokens\":4}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    ]
    .concat();

    // Chat 端不得将 redacted_thinking 变成文本内容。
    let mut chat = ChatClientBridge::new("m_chat".into(), "up".into(), false);
    let chat_out: Value = serde_json::from_str(&feed_in_pieces(&mut chat, &sse, 11)).unwrap();
    assert_eq!(chat_out["choices"][0]["message"]["content"], "done");

    // Responses 端应封装 redacted_thinking 与无签名 thinking，回传时 checker 放行且不向 Anthropic 发送空签名块。
    let mut resp = ResponsesClientBridge::new("m_resp".into(), "up".into(), false);
    let resp_out: Value = serde_json::from_str(&feed_in_pieces(&mut resp, &sse, 11)).unwrap();
    let mut roundtrip_input = vec![json!({
        "type": "message",
        "role": "user",
        "content": [{"type": "input_text", "text": "hi"}]
    })];
    for item in resp_out["output"].as_array().unwrap() {
        roundtrip_input.push(item.clone());
    }
    let echoed = json!({
        "model": "claude-opus-5",
        "input": roundtrip_input,
    });
    assert!(
        check_responses_to_anthropic(&echoed).is_ok(),
        "redacted_thinking and bridge-enveloped unsigned thinking must pass inbound check"
    );
    let converted = responses_to_anthropic(&echoed).unwrap();
    let assistant_blocks = converted["messages"][1]["content"].as_array().unwrap();
    assert!(
        assistant_blocks
            .iter()
            .any(|b| b["type"] == "redacted_thinking" && b["data"] == "opaque-xyz")
    );
    assert!(
        !assistant_blocks
            .iter()
            .any(|b| b["type"] == "thinking" && b["signature"] == ""),
        "must not emit unsigned thinking block to Anthropic"
    );
}

#[test]
fn responses_reasoning_summary_and_text_verbosity_round_trip() {
    let inbound = json!({
        "model": "gpt-5",
        "reasoning": {"effort": "high", "summary": "concise"},
        "text": {
            "verbosity": "low",
            "format": {"type": "json_schema", "schema": {"type": "object"}}
        },
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
    });
    assert!(check_responses_to_anthropic(&inbound).is_ok());
    let anthropic_ir = responses_to_anthropic(&inbound).unwrap();
    assert_eq!(anthropic_ir["_sumpter_reasoning_summary"], "concise");
    assert_eq!(anthropic_ir["output_config"]["verbosity"], "low");

    let req = sumpter_core::routing::RoutingRequest::from_value(&anthropic_ir).unwrap();
    let outbound = sumpter_core::bridge::make_responses_body(&req, "gpt-5", None, false);
    assert_eq!(
        outbound["reasoning"],
        json!({"effort": "high", "summary": "concise"})
    );
    assert_eq!(outbound["text"]["verbosity"], json!("low"));
    assert_eq!(outbound["text"]["format"]["type"], json!("json_schema"));

    let bad_summary = json!({
        "model": "gpt-5",
        "reasoning": {"summary": "unknown"},
        "input": "hi"
    });
    assert!(matches!(
        check_responses_to_anthropic(&bad_summary),
        Err(sumpter_core::bridge::TranslationError::InvalidInput(_))
    ));

    let bad_verbosity = json!({
        "model": "gpt-5",
        "text": {"verbosity": "huge"},
        "input": "hi"
    });
    assert!(matches!(
        check_responses_to_anthropic(&bad_verbosity),
        Err(sumpter_core::bridge::TranslationError::InvalidInput(_))
    ));
}

#[test]
fn message_phase_validates_on_inbound_and_labels_responses_output() {
    let valid = json!({
        "model": "gpt-5",
        "input": [
            {"type": "message", "role": "user", "content": "hi"},
            {"type": "message", "role": "assistant", "phase": "commentary", "content": [{"type": "output_text", "text": "thinking..."}]},
            {"type": "message", "role": "assistant", "phase": "final_answer", "content": [{"type": "output_text", "text": "done"}]}
        ]
    });
    assert!(check_responses_to_anthropic(&valid).is_ok());

    let invalid = json!({
        "model": "gpt-5",
        "input": [
            {"type": "message", "role": "assistant", "phase": "draft", "content": "hi"}
        ]
    });
    assert!(matches!(
        check_responses_to_anthropic(&invalid),
        Err(sumpter_core::bridge::TranslationError::InvalidInput(_))
    ));

    let mut resp_tools = ResponsesClientBridge::new("m1".into(), "up".into(), false);
    let out_tools: Value =
        serde_json::from_str(&feed_in_pieces(&mut resp_tools, &anthropic_sse(), 9)).unwrap();
    let msg_commentary = out_tools["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "message")
        .unwrap();
    assert_eq!(msg_commentary["phase"], "commentary");

    let mut resp_final = ResponsesClientBridge::new("m2".into(), "up".into(), false);
    let out_final: Value = serde_json::from_str(&feed_in_pieces(
        &mut resp_final,
        &anthropic_sse_with_late_input_usage(),
        7,
    ))
    .unwrap();
    assert_eq!(out_final["output"][0]["phase"], "final_answer");
}

#[test]
fn cache_tokens_restore_totals_and_conserve_across_double_bridge() {
    let cached_sse = [
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"model\":\"claude-up\",\"usage\":{\"input_tokens\":100,\"cache_read_input_tokens\":60,\"cache_creation_input_tokens\":20,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":100,\"cache_read_input_tokens\":60,\"cache_creation_input_tokens\":20,\"output_tokens\":15}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    ]
    .concat();

    let mut chat = ChatClientBridge::new("m_chat".into(), "up".into(), false);
    let chat_out: Value =
        serde_json::from_str(&feed_in_pieces(&mut chat, &cached_sse, 13)).unwrap();
    assert_eq!(chat_out["usage"]["prompt_tokens"], 180);
    assert_eq!(chat_out["usage"]["completion_tokens"], 15);
    assert_eq!(chat_out["usage"]["total_tokens"], 195);
    assert_eq!(
        chat_out["usage"]["prompt_tokens_details"]["cached_tokens"],
        60
    );

    let mut resp = ResponsesClientBridge::new("m_resp".into(), "up".into(), false);
    let resp_out: Value =
        serde_json::from_str(&feed_in_pieces(&mut resp, &cached_sse, 13)).unwrap();
    assert_eq!(resp_out["usage"]["input_tokens"], 180);
    assert_eq!(resp_out["usage"]["output_tokens"], 15);
    assert_eq!(resp_out["usage"]["total_tokens"], 195);
    assert_eq!(
        resp_out["usage"]["input_tokens_details"]["cached_tokens"],
        60
    );

    // 双桥往返总输入量守恒: OpenAI 上游 (total=180, cached=60) -> Outbound Bridge -> Client Bridge -> total=180, cached=60
    let upstream_resp_sse = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":180,\"output_tokens\":15,\"input_tokens_details\":{\"cached_tokens\":60}}}}\n\n"
    );
    let mut outbound =
        sumpter_core::bridge::ResponsesStreamBridge::new("msg_d".into(), "gpt-5".into(), false);
    let mid_anthropic_sse = outbound.feed(upstream_resp_sse.as_bytes());
    let mut inbound = ResponsesClientBridge::new("m_d".into(), "gpt-5".into(), false);
    let client_bytes = inbound.feed(&mid_anthropic_sse);
    let client_json: Value = serde_json::from_slice(&client_bytes).unwrap();
    assert_eq!(client_json["usage"]["input_tokens"], 180);
    assert_eq!(
        client_json["usage"]["input_tokens_details"]["cached_tokens"],
        60
    );
}

#[test]
fn chat_assistant_null_tool_calls_is_accepted() {
    let body = json!({
        "model": "gpt-5",
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "hello", "tool_calls": null},
            {"role": "user", "content": "next"}
        ]
    });
    check_chat_to_anthropic(&body).unwrap();
    let converted = chat_to_anthropic(&body).unwrap();
    assert_eq!(converted["messages"].as_array().unwrap().len(), 3);
}

#[test]
fn prompt_cache_key_survives_chat_and_responses_bridging() {
    let chat_req = chat_to_anthropic(&json!({
        "model": "gpt-5",
        "prompt_cache_key": "sess-cache-1",
        "messages": [{"role": "user", "content": "hi"}]
    }))
    .unwrap();
    let routing = sumpter_core::routing::RoutingRequest::from_value(&chat_req).unwrap();
    let responses_body = sumpter_core::bridge::make_responses_body(&routing, "gpt-5", None, false);
    assert_eq!(responses_body["prompt_cache_key"], "sess-cache-1");

    let resp_req = responses_to_anthropic(&json!({
        "model": "gpt-5",
        "prompt_cache_key": "sess-cache-2",
        "input": "hi"
    }))
    .unwrap();
    let routing2 = sumpter_core::routing::RoutingRequest::from_value(&resp_req).unwrap();
    let chat_body = sumpter_core::bridge::make_openai_chat_body(&routing2, "gpt-5", None, false);
    assert_eq!(chat_body["prompt_cache_key"], "sess-cache-2");
}

#[test]
fn openai_chat_and_responses_reasoning_deltas_bridge_to_anthropic_thinking() {
    use sumpter_core::bridge::{OpenAiStreamBridge, ResponsesStreamBridge, SseBridge};

    let mut chat_bridge = OpenAiStreamBridge::new("m1".into(), "deepseek-r1".into(), false, false);
    let chat_sse = concat!(
        "data: {\"id\":\"c1\",\"model\":\"deepseek-r1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"step 1\"}}]}\n\n",
        "data: {\"id\":\"c1\",\"model\":\"deepseek-r1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"}}]}\n\n",
        "data: {\"id\":\"c1\",\"model\":\"deepseek-r1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let chat_out = String::from_utf8(chat_bridge.feed(chat_sse.as_bytes())).unwrap();
    assert!(chat_out.contains("\"type\":\"thinking_delta\""));
    assert!(chat_out.contains("\"thinking\":\"step 1\""));
    assert!(chat_out.contains("\"text\":\"answer\""));

    let mut resp_bridge = ResponsesStreamBridge::new("m2".into(), "o3".into(), false);
    let resp_sse = concat!(
        "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"model\":\"o3\"}}\n\n",
        "event: response.reasoning_summary_text.delta\ndata: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"pondering\"}\n\n",
        "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"done\"}\n\n",
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":5,\"output_tokens\":3}}}\n\n"
    );
    let resp_out = String::from_utf8(resp_bridge.feed(resp_sse.as_bytes())).unwrap();
    assert!(resp_out.contains("\"type\":\"thinking_delta\""));
    assert!(resp_out.contains("\"thinking\":\"pondering\""));
    assert!(resp_out.contains("\"text\":\"done\""));
}

#[test]
fn bridged_tool_history_repairs_unanswered_calls_and_orphan_results() {
    let req = sumpter_core::routing::RoutingRequest::from_value(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 1024,
        "thinking": {"type": "enabled", "budget_tokens": 16000},
        "messages": [
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "orphan_1", "content": "stale"}]},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "call_1", "name": "ls", "input": {}}]},
            {"role": "user", "content": "never mind, continue"}
        ]
    }))
    .unwrap();
    let chat_body = sumpter_core::bridge::make_openai_chat_body(&req, "gpt-5", None, false);
    assert_eq!(chat_body["reasoning_effort"], "high");
    let msgs = chat_body["messages"].as_array().unwrap();
    // Orphan tool_result becomes normal user text, not role="tool".
    assert_eq!(msgs[0]["role"], "user");
    assert_eq!(msgs[0]["content"], "stale");
    // Unanswered call_1 gets a synthetic tool message before the next user text.
    assert!(
        msgs.iter()
            .any(|m| m["role"] == "tool" && m["tool_call_id"] == "call_1")
    );
}

#[test]
fn historical_truncated_base64_image_is_replaced_but_latest_turn_is_preserved() {
    let req = sumpter_core::routing::RoutingRequest::from_value(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 1024,
        "messages": [
            {
                "role": "user",
                "content": [{
                    "type": "image",
                    "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}
                }]
            },
            {"role": "assistant", "content": "ok"},
            {
                "role": "user",
                "content": [{
                    "type": "image",
                    "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}
                }]
            }
        ]
    }))
    .unwrap();
    let chat_body = sumpter_core::bridge::make_openai_chat_body(&req, "gpt-5", None, false);
    let msgs = chat_body["messages"].as_array().unwrap();
    // Historical truncated PNG replaced with placeholder text.
    assert_eq!(
        msgs[0]["content"],
        "[Image omitted: incomplete or corrupted data]"
    );
    // Latest turn image preserved verbatim (never silently stripped on current turn).
    assert_eq!(msgs[2]["content"][0]["type"], "image_url");
}

#[test]
fn repair_handles_split_parallel_user_results_trailing_tool_use_and_historical_tool_images() {
    // 1. Parallel tool_use answered across two consecutive user messages + historical truncated image in tool_result.
    let req = sumpter_core::routing::RoutingRequest::from_value(&json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 1024,
        "tools": [
            {"name": "read_a", "input_schema": {"type": "object"}},
            {"name": "read_b", "input_schema": {"type": "object"}}
        ],
        "messages": [
            {"role": "user", "content": "start"},
            {
                "role": "assistant",
                "content": [
                    {"type": "tool_use", "id": "call_1", "name": "read_a", "input": {}},
                    {"type": "tool_use", "id": "call_2", "name": "read_b", "input": {}}
                ]
            },
            {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "call_1",
                    "content": [
                        {"type": "text", "text": "result_a"},
                        {
                            "type": "image",
                            "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}
                        }
                    ]
                }]
            },
            {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "call_2",
                    "content": "result_b"
                }]
            },
            {
                "role": "assistant",
                "content": [
                    {"type": "tool_use", "id": "call_trailing", "name": "read_a", "input": {}}
                ]
            }
        ]
    }))
    .unwrap();

    // OpenAI Chat checker must accept historical truncated tool_result image after repair.
    let chat = sumpter_core::bridge::try_make_openai_chat_body(&req, "gpt-5", None, false).unwrap();
    let msgs = chat["messages"].as_array().unwrap();
    let tool_msgs: Vec<&Value> = msgs.iter().filter(|m| m["role"] == "tool").collect();
    assert_eq!(tool_msgs.len(), 3);
    assert_eq!(tool_msgs[0]["tool_call_id"], "call_1");
    assert!(
        tool_msgs[0]["content"]
            .as_str()
            .unwrap()
            .contains("[Image omitted: incomplete or corrupted data]")
    );
    assert_eq!(tool_msgs[1]["tool_call_id"], "call_2");
    assert_eq!(tool_msgs[1]["content"], "result_b");
    assert_eq!(tool_msgs[2]["tool_call_id"], "call_trailing");

    // Gemini body must not have consecutive user turns and must answer trailing tool_use.
    let gemini = sumpter_core::bridge_gemini::try_make_gemini_body(&req, None, None).unwrap();
    let contents = gemini["contents"].as_array().unwrap();
    for pair in contents.windows(2) {
        assert_ne!(
            pair[0]["role"], pair[1]["role"],
            "Gemini turns must alternate"
        );
    }
    assert_eq!(contents.last().unwrap()["role"], "user");
}

#[test]
fn streaming_base64_validator_catches_exif_thumbnail_truncation_gif_mid_3b_and_invalid_quartet() {
    fn b64_encode(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let b0 = chunk[0];
            let b1 = chunk.get(1).copied().unwrap_or(0);
            let b2 = chunk.get(2).copied().unwrap_or(0);
            out.push(TABLE[(b0 >> 2) as usize] as char);
            out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[(((b1 & 0x0F) << 2) | (b2 >> 6)) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(b2 & 0x3F) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    // Truncated JPEG whose APP1 header contains an embedded EXIF thumbnail ending with FF D9,
    // followed by main SOS (FF DA) without a closing main EOI.
    let mut truncated_exif_jpeg = vec![
        0xFF, 0xD8, // SOI
        0xFF, 0xE1, 0x00, 0x08, // APP1 length = 8 (6 payload bytes)
        0xAA, 0xBB, 0xFF, 0xD9, 0xCC, 0xDD, // embedded thumbnail EOI inside APP1!
        0xFF, 0xDA, 0x00, 0x04, 0x01, 0x00, // SOS length = 4
        0x11, 0x22, 0x33, 0x44, // truncated scan data (no main FF D9)
    ];
    assert!(sumpter_core::bridge::is_truncated_base64_image(
        "image/jpeg",
        &b64_encode(&truncated_exif_jpeg)
    ));
    truncated_exif_jpeg.extend_from_slice(&[0xFF, 0xD9]);
    assert!(!sumpter_core::bridge::is_truncated_base64_image(
        "image/jpeg",
        &b64_encode(&truncated_exif_jpeg)
    ));

    // Truncated GIF containing 0x3B inside palette/payload but not at trailer.
    let mut truncated_gif = b"GIF89a\x01\x00\x01\x00\x3B\x00\x00\x2C\x00".to_vec();
    assert!(sumpter_core::bridge::is_truncated_base64_image(
        "image/gif",
        &b64_encode(&truncated_gif)
    ));
    truncated_gif.push(0x3B);
    assert!(!sumpter_core::bridge::is_truncated_base64_image(
        "image/gif",
        &b64_encode(&truncated_gif)
    ));

    // Invalid Base64 length % 4 == 1 must be flagged as truncated.
    let mut broken_b64 = b64_encode(&truncated_gif);
    broken_b64.push('A');
    assert!(sumpter_core::bridge::is_truncated_base64_image(
        "image/gif",
        &broken_b64
    ));
}

#[test]
fn stream_bridges_preserve_post_tool_thinking_and_non_overlapping_parallel_tool_blocks() {
    use sumpter_core::bridge::SseBridge;
    // Responses stream: parallel tool calls + post-tool reasoning delta.
    let mut bridge =
        sumpter_core::bridge::ResponsesStreamBridge::new("m1".into(), "gpt-5".into(), false);
    let frames = [
        json!({"type": "response.created", "response": {"model": "gpt-5"}}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "function_call", "id": "fc_0", "call_id": "c_0", "name": "t0", "arguments": ""}}),
        json!({"type": "response.output_item.added", "output_index": 1, "item": {"type": "function_call", "id": "fc_1", "call_id": "c_1", "name": "t1", "arguments": ""}}),
        json!({"type": "response.function_call_arguments.delta", "item_id": "fc_0", "delta": "{\"a\":1}"}),
        json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1", "delta": "{\"b\":2}"}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "function_call", "id": "fc_0", "call_id": "c_0", "name": "t0", "arguments": "{\"a\":1}"}}),
        json!({"type": "response.output_item.done", "output_index": 1, "item": {"type": "function_call", "id": "fc_1", "call_id": "c_1", "name": "t1", "arguments": "{\"b\":2}"}}),
        json!({"type": "response.reasoning_summary_text.delta", "delta": "post-tool thought"}),
        json!({"type": "response.completed", "response": {"status": "completed"}}),
    ];
    let mut raw = Vec::new();
    for f in &frames {
        raw.extend(bridge.feed(format!("data: {f}\n\n").as_bytes()));
    }
    let text = String::from_utf8(raw).unwrap();
    let events: Vec<Value> = text
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();

    // Verify strict non-overlapping content_block_start / content_block_stop pairing.
    let mut active_block: Option<u64> = None;
    let mut saw_post_tool_thinking = false;
    for ev in &events {
        match ev["type"].as_str() {
            Some("content_block_start") => {
                assert!(
                    active_block.is_none(),
                    "overlapping content_block_start: {events:?}"
                );
                active_block = ev["index"].as_u64();
            }
            Some("content_block_stop") => {
                assert_eq!(active_block, ev["index"].as_u64());
                active_block = None;
            }
            Some("content_block_delta")
                if ev["delta"]["type"] == "thinking_delta"
                    && ev["delta"]["thinking"] == "post-tool thought" =>
            {
                saw_post_tool_thinking = true;
            }
            _ => {}
        }
    }
    assert!(active_block.is_none());
    assert!(saw_post_tool_thinking, "post-tool thinking must stream");
}
