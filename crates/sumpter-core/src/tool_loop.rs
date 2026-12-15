//! Cross-turn tool-loop detection across recent assistant tool invocations.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::bridge::canonical_json;
use crate::request_policy::ToolLoopPolicy;
use crate::routing::RoutingRequest;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolLoopDetection {
    pub reason: &'static str,
    pub tool_name: String,
    pub repeat_count: u32,
}

enum TurnEvent {
    ToolCalls(Vec<(String, String)>),
    Break,
}

fn user_message_breaks_loop(content: &Value) -> bool {
    match content {
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(blocks) => blocks
            .iter()
            .any(|block| block.get("type").and_then(Value::as_str) != Some("tool_result")),
        _ => false,
    }
}

fn turns_from_anthropic_messages(request: &RoutingRequest) -> Vec<TurnEvent> {
    let mut turns = Vec::new();
    for message in &request.messages {
        match message.role.as_str() {
            "assistant" => {
                let calls: Vec<(String, String)> = message
                    .content
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
                    .filter_map(|block| {
                        let name = block.get("name").and_then(Value::as_str)?.trim();
                        (!name.is_empty()).then(|| {
                            (
                                name.to_string(),
                                canonical_json(block.get("input").unwrap_or(&Value::Null)),
                            )
                        })
                    })
                    .collect();
                if calls.is_empty() {
                    turns.push(TurnEvent::Break);
                } else {
                    turns.push(TurnEvent::ToolCalls(calls));
                }
            }
            "user" if user_message_breaks_loop(&message.content) => {
                turns.push(TurnEvent::Break);
            }
            _ => {}
        }
    }
    turns
}

fn turns_from_raw_body(raw: &Value) -> Vec<TurnEvent> {
    if let Some(items) = raw.get("input").and_then(Value::as_array) {
        let mut turns = Vec::new();
        let mut pending_calls: Vec<(String, String)> = Vec::new();
        let flush_calls = |pending: &mut Vec<(String, String)>, out: &mut Vec<TurnEvent>| {
            if !pending.is_empty() {
                out.push(TurnEvent::ToolCalls(std::mem::take(pending)));
            }
        };
        for item in items {
            let Some(obj) = item.as_object() else {
                continue;
            };
            match obj.get("type").and_then(Value::as_str).unwrap_or("") {
                "function_call" | "custom_tool_call" => {
                    if let Some(name) = obj
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|n| !n.is_empty())
                    {
                        let args_val = obj
                            .get("arguments")
                            .or_else(|| obj.get("input"))
                            .unwrap_or(&Value::Null);
                        let normalized_args = match args_val {
                            Value::String(s) => serde_json::from_str::<Value>(s)
                                .map(|parsed| canonical_json(&parsed))
                                .unwrap_or_else(|_| canonical_json(args_val)),
                            other => canonical_json(other),
                        };
                        pending_calls.push((name.to_string(), normalized_args));
                    }
                }
                "function_call_output" | "custom_tool_call_output" | "function_result" => {
                    flush_calls(&mut pending_calls, &mut turns);
                }
                "message" | "user_input" | "model_output" => {
                    flush_calls(&mut pending_calls, &mut turns);
                    turns.push(TurnEvent::Break);
                }
                "thought" => {}
                _ => {
                    if obj.get("role").is_some() {
                        flush_calls(&mut pending_calls, &mut turns);
                        turns.push(TurnEvent::Break);
                    }
                }
            }
        }
        flush_calls(&mut pending_calls, &mut turns);
        return turns;
    }

    if let Some(contents) = raw.get("contents").and_then(Value::as_array) {
        let mut turns = Vec::new();
        for content in contents {
            let Some(obj) = content.as_object() else {
                continue;
            };
            let role = obj.get("role").and_then(Value::as_str).unwrap_or("user");
            let parts = obj
                .get("parts")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if role == "model" {
                let calls: Vec<(String, String)> = parts
                    .iter()
                    .filter_map(|p| p.get("functionCall").and_then(Value::as_object))
                    .filter_map(|call| {
                        let name = call.get("name").and_then(Value::as_str)?.trim();
                        (!name.is_empty()).then(|| {
                            (
                                name.to_string(),
                                canonical_json(call.get("args").unwrap_or(&Value::Null)),
                            )
                        })
                    })
                    .collect();
                if calls.is_empty() {
                    turns.push(TurnEvent::Break);
                } else {
                    turns.push(TurnEvent::ToolCalls(calls));
                }
            } else if parts.iter().any(|p| p.get("functionResponse").is_none()) {
                turns.push(TurnEvent::Break);
            }
        }
        return turns;
    }

    Vec::new()
}

fn evaluate_turns(turns: &[TurnEvent], policy: &ToolLoopPolicy) -> Option<ToolLoopDetection> {
    let identical_limit = match policy.max_consecutive_identical_calls {
        0 => 0,
        n => n.max(2),
    };
    let same_tool_limit = match policy.max_consecutive_same_tool {
        0 => 0,
        n => n.max(2),
    };
    if identical_limit == 0 && same_tool_limit == 0 {
        return None;
    }

    let mut active_identical: Option<HashMap<(String, String), u32>> = None;
    let mut active_same_tool: Option<HashMap<String, u32>> = None;
    let mut best_identical: Option<(String, u32)> = None;
    let mut best_same_tool: Option<(String, u32)> = None;

    for turn in turns.iter().rev() {
        let TurnEvent::ToolCalls(calls) = turn else {
            break;
        };
        let call_set: HashSet<(String, String)> = calls.iter().cloned().collect();
        let name_set: HashSet<String> = calls.iter().map(|(n, _)| n.clone()).collect();

        match &mut active_identical {
            None => {
                let mut map = HashMap::new();
                for key in call_set {
                    map.insert(key, 1);
                }
                active_identical = Some(map);
            }
            Some(map) => {
                map.retain(|k, count| {
                    if call_set.contains(k) {
                        *count = count.saturating_add(1);
                        true
                    } else {
                        false
                    }
                });
            }
        }

        match &mut active_same_tool {
            None => {
                let mut map = HashMap::new();
                for name in name_set {
                    map.insert(name, 1);
                }
                active_same_tool = Some(map);
            }
            Some(map) => {
                map.retain(|k, count| {
                    if name_set.contains(k) {
                        *count = count.saturating_add(1);
                        true
                    } else {
                        false
                    }
                });
            }
        }

        if let Some(map) = &active_identical {
            for ((name, _), &count) in map {
                if best_identical
                    .as_ref()
                    .is_none_or(|(bn, bc)| count > *bc || (count == *bc && name < bn))
                {
                    best_identical = Some((name.clone(), count));
                }
            }
        }
        if let Some(map) = &active_same_tool {
            for (name, &count) in map {
                if best_same_tool
                    .as_ref()
                    .is_none_or(|(bn, bc)| count > *bc || (count == *bc && name < bn))
                {
                    best_same_tool = Some((name.clone(), count));
                }
            }
        }

        if active_identical.as_ref().is_some_and(HashMap::is_empty)
            && active_same_tool.as_ref().is_some_and(HashMap::is_empty)
        {
            break;
        }
    }

    if identical_limit > 0
        && let Some((tool_name, repeat_count)) = best_identical
        && repeat_count >= identical_limit
    {
        return Some(ToolLoopDetection {
            reason: "tool_loop_identical_call",
            tool_name,
            repeat_count,
        });
    }
    if same_tool_limit > 0
        && let Some((tool_name, repeat_count)) = best_same_tool
        && repeat_count >= same_tool_limit
    {
        return Some(ToolLoopDetection {
            reason: "tool_loop_same_tool",
            tool_name,
            repeat_count,
        });
    }
    None
}

/// Inspect recent consecutive assistant tool turns (from newest backwards)
/// and flag runaway identical-call or same-tool loops. Falls back to inspecting
/// raw OpenAI Responses `input` or Gemini `contents` when `request.messages` is
/// empty (e.g., native-only payloads that skipped Anthropic IR conversion).
pub fn detect_tool_loop(
    request: &RoutingRequest,
    policy: &ToolLoopPolicy,
) -> Option<ToolLoopDetection> {
    detect_tool_loop_with_raw(request, None, policy)
}

pub fn detect_tool_loop_with_raw(
    request: &RoutingRequest,
    raw_fallback: Option<&Value>,
    policy: &ToolLoopPolicy,
) -> Option<ToolLoopDetection> {
    if policy.max_consecutive_identical_calls == 0 && policy.max_consecutive_same_tool == 0 {
        return None;
    }
    let turns = if !request.messages.is_empty() {
        turns_from_anthropic_messages(request)
    } else if let Some(raw) = raw_fallback {
        turns_from_raw_body(raw)
    } else {
        let raw_obj = Value::Object(request.raw.clone());
        turns_from_raw_body(&raw_obj)
    };
    evaluate_turns(&turns, policy)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn req(messages: Value) -> RoutingRequest {
        RoutingRequest::from_value(&json!({
            "model": "claude-sonnet-4-6",
            "messages": messages,
        }))
        .unwrap()
    }

    fn tool_turn(id: &str, name: &str, input: Value) -> Vec<Value> {
        vec![
            json!({
                "role": "assistant",
                "content": [{"type": "tool_use", "id": id, "name": name, "input": input}]
            }),
            json!({
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": id, "content": "ok"}]
            }),
        ]
    }

    #[test]
    fn detects_identical_and_same_tool_loops_and_resets_on_text_reply() {
        let mut msgs = Vec::new();
        for i in 0..3 {
            msgs.extend(tool_turn(&format!("t{i}"), "Read", json!({"path": "a.rs"})));
        }
        let r = req(Value::Array(msgs));
        assert!(detect_tool_loop(&r, &ToolLoopPolicy::default()).is_none());

        let policy = ToolLoopPolicy {
            max_consecutive_identical_calls: 3,
            max_consecutive_same_tool: 5,
        };
        assert_eq!(
            detect_tool_loop(&r, &policy),
            Some(ToolLoopDetection {
                reason: "tool_loop_identical_call",
                tool_name: "Read".into(),
                repeat_count: 3,
            })
        );

        let varied = req(Value::Array(
            [
                tool_turn("t1", "Bash", json!({"cmd": "ls"})),
                tool_turn("t2", "Bash", json!({"cmd": "pwd"})),
                tool_turn("t3", "Bash", json!({"cmd": "whoami"})),
            ]
            .into_iter()
            .flatten()
            .collect(),
        ));
        let same_policy = ToolLoopPolicy {
            max_consecutive_identical_calls: 3,
            max_consecutive_same_tool: 3,
        };
        assert_eq!(
            detect_tool_loop(&varied, &same_policy),
            Some(ToolLoopDetection {
                reason: "tool_loop_same_tool",
                tool_name: "Bash".into(),
                repeat_count: 3,
            })
        );

        // 中间插入不含 tool_use 的纯文本 assistant 回复后重新计次。
        let mut reset_msgs = Vec::new();
        reset_msgs.extend(tool_turn("t1", "Read", json!({"path": "a.rs"})));
        reset_msgs.extend(tool_turn("t2", "Read", json!({"path": "a.rs"})));
        reset_msgs
            .push(json!({"role": "assistant", "content": [{"type": "text", "text": "clarified"}]}));
        reset_msgs.extend(tool_turn("t3", "Read", json!({"path": "a.rs"})));
        assert!(detect_tool_loop(&req(Value::Array(reset_msgs)), &policy).is_none());
    }

    #[test]
    fn user_text_intervention_breaks_loop_and_threshold_one_never_bricks() {
        let mut msgs = Vec::new();
        for i in 0..3 {
            msgs.extend(tool_turn(&format!("t{i}"), "Read", json!({"path": "a.rs"})));
        }
        // Human intervenes with text instruction after 422 rejection.
        msgs.push(json!({"role": "user", "content": "Stop reading a.rs, do something else"}));
        let policy = ToolLoopPolicy {
            max_consecutive_identical_calls: 3,
            max_consecutive_same_tool: 3,
        };
        assert!(detect_tool_loop(&req(Value::Array(msgs)), &policy).is_none());

        // Single tool call must never trigger even if un-normalized threshold == 1.
        let single = req(Value::Array(tool_turn(
            "t1",
            "Read",
            json!({"path": "a.rs"}),
        )));
        let strict = ToolLoopPolicy {
            max_consecutive_identical_calls: 1,
            max_consecutive_same_tool: 1,
        };
        assert!(detect_tool_loop(&single, &strict).is_none());
    }

    #[test]
    fn detects_parallel_reordered_and_raw_responses_loops() {
        let msgs = vec![
            json!({"role": "assistant", "content": [
                {"type": "tool_use", "id": "a1", "name": "Bash", "input": {"cmd": "1"}},
                {"type": "tool_use", "id": "r1", "name": "Read", "input": {"path": "x"}}
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "a1", "content": "ok"},
                {"type": "tool_result", "tool_use_id": "r1", "content": "ok"}
            ]}),
            json!({"role": "assistant", "content": [
                {"type": "tool_use", "id": "r2", "name": "Read", "input": {"path": "x"}},
                {"type": "tool_use", "id": "a2", "name": "Bash", "input": {"cmd": "2"}}
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "r2", "content": "ok"},
                {"type": "tool_result", "tool_use_id": "a2", "content": "ok"}
            ]}),
        ];
        let policy = ToolLoopPolicy {
            max_consecutive_identical_calls: 2,
            max_consecutive_same_tool: 0,
        };
        assert_eq!(
            detect_tool_loop(&req(Value::Array(msgs)), &policy),
            Some(ToolLoopDetection {
                reason: "tool_loop_identical_call",
                tool_name: "Read".into(),
                repeat_count: 2,
            })
        );

        // Native Responses fallback payload with empty `messages`.
        let fallback_req = RoutingRequest::from_value(&json!({"model": "gpt-5"})).unwrap();
        let raw_responses = json!({
            "model": "gpt-5",
            "input": [
                {"type": "function_call", "call_id": "c1", "name": "Read", "arguments": "{\"path\":\"a\"}"},
                {"type": "function_call_output", "call_id": "c1", "output": "ok"},
                {"type": "function_call", "call_id": "c2", "name": "Read", "arguments": "{\"path\":\"a\"}"},
                {"type": "function_call_output", "call_id": "c2", "output": "ok"}
            ]
        });
        assert_eq!(
            detect_tool_loop_with_raw(&fallback_req, Some(&raw_responses), &policy),
            Some(ToolLoopDetection {
                reason: "tool_loop_identical_call",
                tool_name: "Read".into(),
                repeat_count: 2,
            })
        );
    }
}
