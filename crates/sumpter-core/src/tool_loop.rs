//! Cross-turn tool-loop detection across recent assistant tool invocations.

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

/// Inspect recent consecutive assistant `tool_use` turns (from newest backwards)
/// and flag runaway identical-call or same-tool loops.
pub fn detect_tool_loop(
    request: &RoutingRequest,
    policy: &ToolLoopPolicy,
) -> Option<ToolLoopDetection> {
    if policy.max_consecutive_identical_calls == 0 && policy.max_consecutive_same_tool == 0 {
        return None;
    }

    let mut newest_names: Option<String> = None;
    let mut newest_full: Option<String> = None;
    let mut same_tool_streak: u32 = 0;
    let mut same_tool_broken = false;
    let mut identical_streak: u32 = 0;
    let mut identical_broken = false;
    let mut display_tool = String::new();

    for message in request.messages.iter().rev() {
        if message.role != "assistant" {
            continue;
        }
        let calls: Vec<(&str, &Value)> = message
            .content
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
            .filter_map(|block| {
                let name = block.get("name").and_then(Value::as_str)?.trim();
                (!name.is_empty()).then(|| (name, block.get("input").unwrap_or(&Value::Null)))
            })
            .collect();
        if calls.is_empty() {
            break;
        }

        let names_sig = calls
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(",");
        let full_sig = calls
            .iter()
            .map(|(name, input)| format!("{name}={}", canonical_json(input)))
            .collect::<Vec<_>>()
            .join("\0");

        match (&newest_names, &newest_full) {
            (None, None) => {
                display_tool = calls[0].0.to_string();
                newest_names = Some(names_sig);
                newest_full = Some(full_sig);
                same_tool_streak = 1;
                identical_streak = 1;
            }
            (Some(target_names), Some(target_full)) => {
                if !same_tool_broken && *target_names == names_sig {
                    same_tool_streak = same_tool_streak.saturating_add(1);
                } else {
                    same_tool_broken = true;
                }
                if !identical_broken && *target_full == full_sig {
                    identical_streak = identical_streak.saturating_add(1);
                } else {
                    identical_broken = true;
                }
                if same_tool_broken && identical_broken {
                    break;
                }
            }
            _ => unreachable!(),
        }
    }

    if policy.max_consecutive_identical_calls > 0
        && identical_streak >= policy.max_consecutive_identical_calls
    {
        return Some(ToolLoopDetection {
            reason: "tool_loop_identical_call",
            tool_name: display_tool,
            repeat_count: identical_streak,
        });
    }
    if policy.max_consecutive_same_tool > 0 && same_tool_streak >= policy.max_consecutive_same_tool
    {
        return Some(ToolLoopDetection {
            reason: "tool_loop_same_tool",
            tool_name: display_tool,
            repeat_count: same_tool_streak,
        });
    }
    None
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
}
