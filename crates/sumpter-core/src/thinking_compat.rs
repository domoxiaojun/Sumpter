//! Cross-provider thinking/reasoning signature validation and sanitization.

use serde_json::{Map, Value, json};

pub const REASONING_ENVELOPE_PREFIX: &str = "sumpter.v1.";
pub const GEMINI_THOUGHT_SIGNATURE_PREFIX: &str = "sumpter.gemini.v1.";
pub const SYNTHETIC_REASONING_ID_PREFIX: &str = "rs_resp_";
pub const GEMINI_SKIP_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";

pub fn is_valid_anthropic_signature(sig: Option<&str>) -> bool {
    let Some(trimmed) = sig.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    trimmed != GEMINI_SKIP_THOUGHT_SIGNATURE
        && !trimmed.starts_with(REASONING_ENVELOPE_PREFIX)
        && !trimmed.starts_with(GEMINI_THOUGHT_SIGNATURE_PREFIX)
}

pub fn is_valid_gemini_thought_signature(sig: Option<&str>) -> bool {
    let Some(trimmed) = sig.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    trimmed != GEMINI_SKIP_THOUGHT_SIGNATURE && !trimmed.starts_with(REASONING_ENVELOPE_PREFIX)
}

/// Tag a Gemini `thoughtSignature` when exposing it inside an Anthropic
/// `thinking` block so downstream failover to native Anthropic can recognize
/// and strip the foreign provider signature instead of failing with HTTP 400.
pub fn wrap_gemini_thought_signature(sig: &str) -> String {
    let trimmed = sig.trim();
    if trimmed.starts_with(GEMINI_THOUGHT_SIGNATURE_PREFIX) {
        trimmed.to_string()
    } else {
        format!("{GEMINI_THOUGHT_SIGNATURE_PREFIX}{trimmed}")
    }
}

pub fn is_sumpter_reasoning_envelope(encrypted: &str) -> bool {
    encrypted
        .trim_start()
        .starts_with(REASONING_ENVELOPE_PREFIX)
}

/// Quick structural check (without scanning raw JSON bytes) for whether a
/// parsed Responses payload contains any Sumpter-synthesized reasoning items
/// (`sumpter.v1.` envelopes or `rs_resp_*` synthetic IDs) that must be stripped
/// before forwarding to a native OpenAI/Codex upstream.
pub fn responses_input_needs_sanitization(body: &Value) -> bool {
    let Some(items) = body.get("input").and_then(Value::as_array) else {
        return false;
    };
    items.iter().any(|item| {
        let Some(obj) = item.as_object() else {
            return false;
        };
        if obj.get("type").and_then(Value::as_str) != Some("reasoning") {
            return false;
        }
        obj.get("encrypted_content")
            .and_then(Value::as_str)
            .is_some_and(is_sumpter_reasoning_envelope)
            || obj
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| id.starts_with(SYNTHETIC_REASONING_ID_PREFIX))
    })
}

/// Drop gateway-synthesized reasoning items (`sumpter.v1.` envelopes or
/// `rs_resp_*` synthetic IDs) before sending a Responses payload to a native
/// OpenAI/Codex upstream so it never rejects unfamiliar `encrypted_content` or
/// synthetic item IDs. Returns whether `body` was modified.
pub fn sanitize_responses_input_for_native_upstream(body: &mut Value) -> bool {
    let Some(items) = body
        .as_object_mut()
        .and_then(|obj| obj.get_mut("input"))
        .and_then(Value::as_array_mut)
    else {
        return false;
    };
    let mut changed = false;
    items.retain(|item| {
        let Some(obj) = item.as_object() else {
            return true;
        };
        if obj.get("type").and_then(Value::as_str) != Some("reasoning") {
            return true;
        }
        let has_sumpter_envelope = obj
            .get("encrypted_content")
            .and_then(Value::as_str)
            .is_some_and(is_sumpter_reasoning_envelope);
        let has_synthetic_id = obj
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| id.starts_with(SYNTHETIC_REASONING_ID_PREFIX));
        if has_sumpter_envelope || has_synthetic_id {
            changed = true;
            return false;
        }
        true
    });
    changed
}

/// Sanitize Anthropic `assistant` message history before forwarding upstream:
/// drop thinking/redacted blocks when thinking is disabled, and drop invalid
/// (empty, whitespace, Gemini sentinel, or foreign-provider) thinking signatures.
/// If stripping empties an assistant message, drop the empty message instead of
/// injecting an invalid empty `{"type":"text","text":""}` block.
pub fn sanitize_anthropic_messages_for_upstream(
    body: &mut Map<String, Value>,
    thinking_disabled: bool,
) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let mut empty_assistant_indices = Vec::new();
    for (idx, message) in messages.iter_mut().enumerate() {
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
            empty_assistant_indices.push(idx);
        }
    }
    if empty_assistant_indices.is_empty() {
        return;
    }
    if empty_assistant_indices.len() == messages.len() {
        // Degenerate single/all thinking-only assistant turns: keep non-empty
        // placeholder text so Anthropic neither sees empty messages nor empty text.
        for idx in empty_assistant_indices {
            if let Some(blocks) = messages[idx]
                .as_object_mut()
                .and_then(|msg| msg.get_mut("content"))
                .and_then(Value::as_array_mut)
            {
                blocks.push(json!({"type": "text", "text": "[thinking omitted]"}));
            }
        }
        return;
    }
    for idx in empty_assistant_indices.into_iter().rev() {
        // Removing an assistant turn between two `user` turns would leave consecutive
        // `user` messages (which Anthropic rejects with 400); use a non-empty placeholder instead.
        let prev_is_user =
            idx > 0 && messages[idx - 1].get("role").and_then(Value::as_str) == Some("user");
        let next_is_user = idx + 1 < messages.len()
            && messages[idx + 1].get("role").and_then(Value::as_str) == Some("user");
        if prev_is_user && next_is_user {
            if let Some(blocks) = messages[idx]
                .as_object_mut()
                .and_then(|msg| msg.get_mut("content"))
                .and_then(Value::as_array_mut)
            {
                blocks.push(json!({"type": "text", "text": "[thinking omitted]"}));
            }
        } else {
            messages.remove(idx);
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
        assert!(!is_valid_anthropic_signature(Some(
            &wrap_gemini_thought_signature("gemini-sig")
        )));
        assert!(is_valid_anthropic_signature(Some("EqwB-valid-sig")));
        assert!(is_valid_gemini_thought_signature(Some("gemini-sig")));
        assert!(!is_valid_gemini_thought_signature(Some(
            GEMINI_SKIP_THOUGHT_SIGNATURE
        )));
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
                    "id": "rs_resp_msg_oai_1",
                    "summary": [{"type": "summary_text", "text": "brief"}],
                    "encrypted_content": "sumpter.v1.{\"thinking\":\"t\",\"signature\":\"s\"}"
                },
                {
                    "type": "reasoning",
                    "id": "rs_resp_only_summary",
                    "summary": [{"type": "summary_text", "text": "brief"}]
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
        assert_eq!(input.len(), 2);
        assert_eq!(input[0]["id"], "rs_native");
        assert_eq!(input[0]["encrypted_content"], "gAAAA-native-openai-seal");
        assert_eq!(input[1]["type"], "message");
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
                        {"type": "thinking", "thinking": "gemini", "signature": wrap_gemini_thought_signature("g-sig")},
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
        // Empty thinking-only assistant turn is removed rather than injecting invalid `{"type":"text","text":""}`.
        assert_eq!(body["messages"].as_array().unwrap().len(), 2);
        let first = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(first.len(), 3);
        assert_eq!(first[0]["signature"], "sig-ok");
        assert_eq!(first[1]["type"], "redacted_thinking");
        assert_eq!(first[2]["text"], "answer");

        sanitize_anthropic_messages_for_upstream(&mut body, true);
        let disabled = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(disabled, &[json!({"type": "text", "text": "answer"})]);
    }
}
