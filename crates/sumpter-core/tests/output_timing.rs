use sumpter_core::stream_terminal::{SseDialect, SseTerminalTracker, estimate_text_tokens};

#[test]
fn counts_complete_nonempty_output_deltas_in_each_supported_dialect() {
    for (dialect, payload) in [
        (
            SseDialect::Anthropic,
            r#"{"type":"content_block_delta","delta":{"text":"hi"}}"#,
        ),
        (
            SseDialect::OpenAiChat,
            r#"{"choices":[{"delta":{"reasoning_content":"thinking"}}]}"#,
        ),
        (
            SseDialect::OpenAiResponses,
            r#"{"type":"response.function_call_arguments.delta","delta":"{}"}"#,
        ),
        (
            SseDialect::Gemini,
            r#"{"candidates":[{"content":{"parts":[{"text":"hi"}]}}]}"#,
        ),
    ] {
        let mut tracker = SseTerminalTracker::new(dialect);
        let frame = format!("data: {payload}\n\n");
        for byte in frame.as_bytes() {
            let _ = tracker.push(&[*byte]);
        }
        assert_eq!(tracker.output_events(), 1, "{dialect:?}");
        let _ = tracker.push(frame.as_bytes());
        assert_eq!(tracker.output_events(), 2, "{dialect:?}");
    }
}

#[test]
fn lifecycle_usage_and_empty_deltas_are_not_output_samples() {
    for dialect in [
        SseDialect::Anthropic,
        SseDialect::OpenAiChat,
        SseDialect::OpenAiResponses,
        SseDialect::Gemini,
    ] {
        let mut tracker = SseTerminalTracker::new(dialect);
        for payload in [
            r#"{"type":"response.created","response":{"output":[]}}"#,
            r#"{"type":"response.output_text.delta","delta":""}"#,
            r#"{"choices":[{"delta":{"role":"assistant","content":""}}]}"#,
            r#"{"usage":{"output_tokens":100}}"#,
            r#"{"usageMetadata":{"candidatesTokenCount":100}}"#,
            r#"{"type":"content_block_start","content_block":{"type":"tool_use","name":"read"}}"#,
        ] {
            let _ = tracker.push(format!("data: {payload}\n\n").as_bytes());
        }
        let _ = tracker.push(b": keepalive\n\n");
        assert_eq!(tracker.output_events(), 0, "{dialect:?}");
    }
}

#[test]
fn tracks_extended_output_deltas_reasoning_and_server_tool_pauses() {
    let mut responses = SseTerminalTracker::new(SseDialect::OpenAiResponses);
    for payload in [
        r#"{"type":"response.mcp_call_arguments.delta","delta":"{\"q\":\"rust\"}"}"#,
        r#"{"type":"response.code_interpreter_call_code.delta","delta":"print(1)"}"#,
        r#"{"type":"response.audio_transcript.delta","delta":"hello"}"#,
        r#"{"type":"response.audio.delta","delta":"AQID"}"#,
    ] {
        let _ = responses.push(format!("data: {payload}\n\n").as_bytes());
    }
    assert_eq!(responses.visible_output_events(), 4);
    assert_eq!(responses.reasoning_output_events(), 0);
    assert!(!responses.server_tool_in_progress());

    let _ = responses.push(
        b"data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"ws_1\",\"type\":\"web_search_call\",\"status\":\"in_progress\"}}\n\n",
    );
    let _ = responses
        .push(b"data: {\"type\":\"response.web_search_call.searching\",\"item_id\":\"ws_1\"}\n\n");
    assert!(responses.server_tool_in_progress());
    let _ = responses.push(
        b"data: {\"type\":\"response.output_item.done\",\"item\":{\"id\":\"ws_1\",\"type\":\"web_search_call\",\"status\":\"completed\"}}\n\n",
    );
    assert!(!responses.server_tool_in_progress());

    let mut gemini = SseTerminalTracker::new(SseDialect::Gemini);
    let _ = gemini.push(
        b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"search\",\"args\":{\"q\":\"sumpter\"}}}]}}]}\n\n",
    );
    let _ = gemini.push(
        b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"executableCode\":{\"code\":\"1+1\"}}]}}]}\n\n",
    );
    let _ = gemini.push(
        b"data: {\"event_type\":\"content.delta\",\"delta\":{\"type\":\"thought\",\"thought\":\"plan\"}}\n\n",
    );
    let _ = gemini
        .push(b"data: {\"event_type\":\"content.delta\",\"delta\":{\"text\":\"answer\"}}\n\n");
    assert_eq!(gemini.visible_output_events(), 3);
    assert_eq!(gemini.reasoning_output_events(), 1);

    let mut chat = SseTerminalTracker::new(SseDialect::OpenAiChat);
    let _ = chat.push(
        b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"function\":{\"name\":\"read\"}}]}}]}\n\n",
    );
    let _ = chat.push(
        b"data: {\"choices\":[{\"delta\":{\"reasoning_details\":[{\"type\":\"reasoning.text\"}]}}]}\n\n",
    );
    assert_eq!(chat.visible_output_events(), 1);
    assert_eq!(chat.reasoning_output_events(), 1);

    let mut anthropic = SseTerminalTracker::new(SseDialect::Anthropic);
    let _ = anthropic.push(
        b"data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"redacted_thinking\"}}\n\n",
    );
    let _ = anthropic.push(
        b"data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"server_tool_use\",\"id\":\"srv_1\",\"name\":\"web_search\"}}\n\n",
    );
    assert!(anthropic.server_tool_in_progress());
    let _ = anthropic.push(
        b"data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"web_search_tool_result\",\"tool_use_id\":\"srv_1\"}}\n\n",
    );
    assert!(!anthropic.server_tool_in_progress());
    let _ = anthropic.push(
        b"data: {\"type\":\"content_block_delta\",\"index\":3,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig\"}}\n\n",
    );
    assert_eq!(anthropic.reasoning_output_events(), 2);
}

#[test]
fn estimates_tokens_and_supports_millisecond_provider_timestamps() {
    assert_eq!(estimate_text_tokens(""), 0.0);
    assert!((estimate_text_tokens("abcd1234") - 2.0).abs() < 1e-6);
    assert!((estimate_text_tokens("你好世界") - 2.6).abs() < 1e-6);

    let mut tracker = SseTerminalTracker::new(SseDialect::OpenAiResponses);
    tracker.observe_json(
        br#"{"status":"completed","created_at":1700000000000,"completed_at":1700000002500}"#,
    );
    assert_eq!(tracker.provider_response_duration_ms(), Some(2500));

    let mut streamed = SseTerminalTracker::new(SseDialect::OpenAiResponses);
    let _ = streamed.push(
        b"data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"created_at\":1700000000,\"completed_at\":1700000003}}\n\n",
    );
    let _ =
        streamed.push(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"late\"}\n\n");
    assert_eq!(streamed.provider_response_duration_ms(), Some(3000));
}
