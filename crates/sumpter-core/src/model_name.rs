//! 模型名解析:剥尾部 `[1m]` 标记与合法 `(effort)` 后缀、`prefix-*` 通配匹配。
//! 对齐 Swift `ModelName` / `ModelPattern`(Models.swift)。

use serde::{Deserialize, Serialize};

/// CPA / CLIProxyAPI 兼容的 reasoning effort 档位(模型名后缀 `model(high)`)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum ReasoningEffort {
    None,
    Auto,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
    Ultra,
    Persistent,
    Other(ExtensionEffort),
}

/// Bounded wire identifier; it cannot be confused with an arbitrary model suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtensionEffort([u8; 32]);

pub fn valid_token(s: &str, max: usize) -> bool {
    s.len() <= max
        && s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

impl TryFrom<String> for ReasoningEffort {
    type Error = &'static str;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::from_wire(&s).ok_or("invalid reasoning effort")
    }
}
impl From<ReasoningEffort> for String {
    fn from(value: ReasoningEffort) -> Self {
        value.as_str().to_owned()
    }
}

impl ReasoningEffort {
    pub fn from_wire(raw: &str) -> Option<Self> {
        if !valid_token(raw, 32) {
            return None;
        }
        let normalized = raw.to_ascii_lowercase();
        Self::parse(&normalized).or_else(|| {
            let mut bytes = [0; 32];
            bytes[..normalized.len()].copy_from_slice(normalized.as_bytes());
            Some(Self::Other(ExtensionEffort(bytes)))
        })
    }

    // Bare model names and cross-protocol translations require a known meaning.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "none" => Some(Self::None),
            "auto" => Some(Self::Auto),
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::Xhigh),
            "max" => Some(Self::Max),
            "ultra" => Some(Self::Ultra),
            "persistent" => Some(Self::Persistent),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::None => "none",
            Self::Auto => "auto",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
            Self::Ultra => "ultra",
            Self::Persistent => "persistent",
            Self::Other(ExtensionEffort(bytes)) => std::str::from_utf8(bytes)
                .expect("ASCII effort")
                .trim_end_matches('\0'),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedModel {
    pub base_name: String,
    pub effort: Option<ReasoningEffort>,
}

/// 解析模型名:去掉尾部 `[...]`(一次)与合法 `(effort)` 后缀。
///
/// 与 Swift `ModelName.parse` 逐步对齐:先 trim,再剥尾部 `\[[^\]]*\]\s*$`,再 trim;
/// 然后仅当最后一对括号内(trim + lowercase 后)是已知 effort 档位才剥离,
/// 未知括号原样保留,避免误伤真实模型 id。
pub fn parse(model: &str) -> ParsedModel {
    let mut cleaned = model.trim().to_string();

    // 尾部 [..] 标记(如 `[1m]`):等价于正则 `\[[^\]]*\]\s*$`,只剥一次。
    if cleaned.ends_with(']')
        && let Some(open) = cleaned.rfind('[')
    {
        let inner = &cleaned[open + 1..cleaned.len() - 1];
        if !inner.contains(']') {
            cleaned.truncate(open);
            cleaned = cleaned.trim().to_string();
        }
    }

    if cleaned.ends_with(')')
        && let Some(open) = cleaned.rfind('(')
    {
        let raw = cleaned[open + 1..cleaned.len() - 1].trim().to_lowercase();
        if let Some(effort) = ReasoningEffort::parse(&raw) {
            let base = cleaned[..open].trim().to_string();
            return ParsedModel {
                base_name: base,
                effort: Some(effort),
            };
        }
    }
    ParsedModel {
        base_name: cleaned,
        effort: None,
    }
}

pub fn clean(model: &str) -> String {
    parse(model).base_name
}

pub fn reasoning_effort(model: &str) -> Option<ReasoningEffort> {
    parse(model).effort
}

/// 只按最后一段识别模型家族；供应商前缀仍参与路由匹配并完整发给上游。
pub fn is_grok(model: &str) -> bool {
    clean(model)
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .starts_with("grok-")
}

/// 仅检查映射后模型的最后一段，不把供应商名或别名中的 Gemini 当作模型家族。
pub fn is_gemini(model: &str) -> bool {
    let name = clean(model);
    let id = name.rsplit('/').next().unwrap_or_default();
    id.eq_ignore_ascii_case("gemini") || id.to_ascii_lowercase().starts_with("gemini-")
}

/// 客户端模型匹配:精确名或 `claude-opus-*` 前缀通配;双方先 clean。
/// 空 pattern 恒不命中。对齐 Swift `ModelPattern.matches`。
pub fn pattern_matches(pattern: &str, model: &str) -> bool {
    let cleaned_model = clean(model);
    let cleaned_pattern = clean(pattern);
    if cleaned_pattern.is_empty() {
        return false;
    }
    if let Some(prefix) = cleaned_pattern.strip_suffix('*') {
        cleaned_model.starts_with(prefix)
    } else {
        cleaned_model == cleaned_pattern
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grok_family_uses_leaf_but_routing_keeps_the_namespace() {
        for model in ["grok-4.7", "xai/grok-4.7", "gateway/xai/GROK-4.7(high)[1m]"] {
            assert!(is_grok(model), "{model}");
        }
        for model in [
            "grok-provider/claude-opus-5",
            "xai/not-grok-4.7",
            "xai/grok-4.7/",
        ] {
            assert!(!is_grok(model), "{model}");
        }
        assert_eq!(clean("xai/grok-4.7(high)"), "xai/grok-4.7");
        assert!(pattern_matches("xai/grok-*", "xai/grok-4.7"));
        assert!(!pattern_matches("grok-*", "xai/grok-4.7"));
    }

    #[test]
    fn strips_bracket_and_effort_suffix() {
        assert_eq!(clean("claude-fable-5[1m]"), "claude-fable-5");
        assert_eq!(clean("gpt-5.6-luna(high)[1m]"), "gpt-5.6-luna");
        assert_eq!(clean("gpt-5.6-luna(high)"), "gpt-5.6-luna");
        assert_eq!(clean("  claude-opus-5  "), "claude-opus-5");
        assert_eq!(reasoning_effort("m(XHIGH)"), Some(ReasoningEffort::Xhigh));
        assert_eq!(reasoning_effort("m (max)"), Some(ReasoningEffort::Max));
        assert_eq!(reasoning_effort("m(none)"), Some(ReasoningEffort::None));
    }

    #[test]
    fn effort_extensions_are_bounded_and_round_trip() {
        let effort: ReasoningEffort = serde_json::from_str(r#""future-v2""#).unwrap();
        assert_eq!(serde_json::to_string(&effort).unwrap(), r#""future-v2""#);
        assert_eq!(clean("demo(future-v2)"), "demo(future-v2)");
        for bad in ["", "a b", "oops\n", "(", "bad/name", &"x".repeat(33)] {
            assert!(ReasoningEffort::from_wire(bad).is_none());
        }
    }

    #[test]
    fn keeps_unknown_parens_and_brackets() {
        assert_eq!(clean("model(custom)"), "model(custom)");
        assert_eq!(reasoning_effort("model(custom)"), None);
        assert_eq!(clean("model(ultra)"), "model");
        assert_eq!(clean("model(persistent)[1m]"), "model");
        assert_eq!(
            reasoning_effort("model(PERSISTENT)"),
            Some(ReasoningEffort::Persistent)
        );
        // `[..]` 只剥最尾部一段。
        assert_eq!(clean("a[x]b"), "a[x]b");
        assert_eq!(clean("model[beta][1m]"), "model[beta]");
    }

    #[test]
    fn pattern_matching() {
        assert!(pattern_matches("claude-opus-*", "claude-opus-4-8"));
        assert!(pattern_matches("claude-opus-*", "claude-opus-5[1m]"));
        assert!(pattern_matches("claude-fable-5", "claude-fable-5(high)"));
        assert!(!pattern_matches("claude-opus-*", "claude-sonnet-5"));
        assert!(!pattern_matches("", "anything"));
        assert!(!pattern_matches("   ", "anything"));
        assert!(pattern_matches(" claude-fable-5 ", "claude-fable-5"));
    }
}
