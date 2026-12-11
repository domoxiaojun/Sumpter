//! Cross-provider thinking/reasoning signature validation and sanitization.

use serde_json::{Map, Value, json};

pub const REASONING_ENVELOPE_PREFIX: &str = "sumpter.v1.";
pub const GEMINI_SKIP_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";

pub fn is_valid_anthropic_signature(sig: Option<&str>) -> bool {
    let Some(trimmed) = sig.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    trimmed != GEMINI_SKIP_THOUGHT_SIGNATURE && !trimmed.starts_with(REASONING_ENVELOPE_PREFIX)
}

pub fn is_sumpter_reasoning_envelope(encrypted: &str) -> bool {
    encrypted
        .trim_start()
        .starts_with(REASONING_ENVELOPE_PREFIX)
}

/// Strip gateway-sealed `sumpter.v1.` envelopes before sending a Responses
/// payload to a native OpenAI/Codex upstream so it never rejects an unfamiliar
/// `encrypted_content`. Returns whether `body` was modified.
pub fn sanitize_responses_input_for_native_upstream(body: &mut Value) -> bool {
    let Some(items) = body
        .as_object_mut()
        .and_then(|obj| obj.get_mut("input"))
        .and_then(Value::as_array_mut)
    else {
        return false;
    };
    let mut changed = false;
    let mut index = 0;
    while index < items.len() {
        let mut drop_item = false;
        if let Some(obj) = items[index].as_object_mut()
            && obj.get("type").and_then(Value::as_str) == Some("reasoning")
            && obj
                .get("encrypted_content")
                .and_then(Value::as_str)
                .is_some_and(is_sumpter_reasoning_envelope)
        {
            obj.remove("encrypted_content");
            changed = true;
            let has_nonempty_summary =
                obj.get("summary")
                    .and_then(Value::as_array)
                    .is_some_and(|summary| {
                        summary.iter().any(|entry| {
                            entry
                                .get("text")
                                .and_then(Value::as_str)
                                .is_some_and(|text| !text.is_empty())
                        })
                    });
            if !has_nonempty_summary {
                drop_item = true;
            }
        }
        if drop_item {
            items.remove(index);
        } else {
            index += 1;
        }
    }
    changed
}

/// Sanitize Anthropic `assistant` message history before forwarding upstream:
/// drop thinking/redacted blocks when thinking is disabled, and drop invalid
/// (empty, whitespace, or Gemini sentinel) thinking signatures.
pub fn sanitize_anthropic_messages_for_upstream(
    body: &mut Map<String, Value>,
    thinking_disabled: bool,
) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for message in messages {
        let Some(msg) = message.as_object_mut() else {
            continue;
        };
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        if blocks.is_empty() {
            continue;
        }
        let original_len = blocks.len();
        blocks.retain(|block| {
            let Some(obj) = block.as_object() else {
                return true;
            };
            match obj.get("type").and_then(Value::as_str) {
                Some("thinking") => {
                    !thinking_disabled
                        && is_valid_anthropic_signature(
                            obj.get("signature").and_then(Value::as_str),
                        )
                }
                Some("redacted_thinking") => {
                    !thinking_disabled
                        && obj
                            .get("data")
                            .and_then(Value::as_str)
                            .is_some_and(|data| !data.trim().is_empty())
                }
                _ => true,
            }
        });
        if original_len > 0 && blocks.is_empty() {
            blocks.push(json!({"type": "text", "text": ""}));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_signatures_across_providers() {
        assert!(!is_valid_anthropic_signature(None));
        assert!(!is_valid_anthropic_signature(Some("")));
        assert!(!is_valid_anthropic_signature(Some("   ")));
        assert!(!is_valid_anthropic_signature(Some(
            GEMINI_SKIP_THOUGHT_SIGNATURE
        )));
        assert!(!is_valid_anthropic_signature(Some("sumpter.v1.{}")));
        assert!(is_valid_anthropic_signature(Some("EqwB-valid-sig")));
    }

    #[test]
    fn native_responses_sanitizer_drops_sumpter_envelope_and_keeps_others() {
        let mut payload = json!({
            "model": "gpt-5",
            "input": [
                {
                    "type": "reasoning",
                    "id": "rs_empty",
                    "summary": [],
                    "encrypted_content": "sumpter.v1.{\"thinking\":\"t\",\"signature\":\"s\"}"
                },
                {
                    "type": "reasoning",
                    "id": "rs_with_summary",
                    "summary": [{"type": "summary_text", "text": "brief"}],
                    "encrypted_content": "sumpter.v1.{\"thinking\":\"t\",\"signature\":\"s\"}"
                },
                {
                    "type": "reasoning",
                    "id": "rs_native",
                    "summary": [],
                    "encrypted_content": "gAAAA-native-openai-seal"
                },
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
            ]
        });

        assert!(sanitize_responses_input_for_native_upstream(&mut payload));
        let input = payload["input"].as_array().unwrap();
        assert_eq!(input.len(), 3);
        assert_eq!(input[0]["id"], "rs_with_summary");
        assert!(input[0].get("encrypted_content").is_none());
        assert_eq!(input[1]["id"], "rs_native");
        assert_eq!(input[1]["encrypted_content"], "gAAAA-native-openai-seal");
        assert!(!sanitize_responses_input_for_native_upstream(&mut payload));
    }

    #[test]
    fn anthropic_sanitizer_drops_invalid_signatures_and_clears_when_thinking_disabled() {
        let mut body = json!({
            "messages": [
                {"role": "user", "content": "q"},
                {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "skip", "signature": "skip_thought_signature_validator"},
                        {"type": "thinking", "thinking": "empty", "signature": "  "},
                        {"type": "thinking", "thinking": "real", "signature": "sig-ok"},
                        {"type": "redacted_thinking", "data": "cipher"},
                        {"type": "text", "text": "answer"}
                    ]
                },
                {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "only", "signature": ""}
                    ]
                }
            ]
        })
        .as_object()
        .unwrap()
        .clone();

        sanitize_anthropic_messages_for_upstream(&mut body, false);
        let first = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(first.len(), 3);
        assert_eq!(first[0]["signature"], "sig-ok");
        assert_eq!(first[1]["type"], "redacted_thinking");
        assert_eq!(first[2]["text"], "answer");
        // All-thinking message with no valid content preserves turn continuity safely.
        assert_eq!(
            body["messages"][2]["content"],
            json!([{"type": "text", "text": ""}])
        );

        sanitize_anthropic_messages_for_upstream(&mut body, true);
        let disabled = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(disabled, &[json!({"type": "text", "text": "answer"})]);
    }
}
