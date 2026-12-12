//! Normalized, non-authoritative model specifications from the pricing downloads.
use crate::official_pricing_sync::{is_first_party_litellm_provider, is_first_party_models_dev};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock, RwLock},
};
use sumpter_core::{config::ModelParameters, config_store::ConfigDir};

#[derive(Clone, Default, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Reference {
    pub parameters: ModelParameters,
    pub reasoning: Option<bool>,
    pub tool_call: Option<bool>,
    pub name: Option<String>,
}
type Models = BTreeMap<String, Reference>;
pub(crate) type Feeds = BTreeMap<&'static str, Arc<Models>>;
const SOURCES: [(&str, &str); 2] = [
    ("models.dev", "models_dev.json"),
    ("LiteLLM", "litellm.json"),
];
fn store() -> &'static RwLock<Feeds> {
    static FEEDS: OnceLock<RwLock<Feeds>> = OnceLock::new();
    FEEDS.get_or_init(Default::default)
}
pub(crate) fn snapshot() -> Feeds {
    store().read().unwrap().clone()
}
fn limit(v: &Value) -> Option<u64> {
    v.as_u64().filter(|n| (1..=i32::MAX as u64).contains(n))
}
fn modes(v: &Value) -> Option<Vec<String>> {
    let modes = v
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .filter(|s| matches!(*s, "text" | "image" | "audio" | "video" | "pdf"))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    (!modes.is_empty() && modes.len() <= 8).then_some(modes)
}
fn parse(payload: &Value, dev: bool) -> Models {
    let mut out = Models::new();
    let mut add = |id: &str, m: &Value| {
        if id.is_empty() || id.len() > 256 || out.len() >= 20000 {
            return;
        }
        let (ctx, output, input_modalities, output_modalities, reasoning, tool_call) = if dev {
            (
                limit(&m["limit"]["context"]),
                limit(&m["limit"]["output"]),
                modes(&m["modalities"]["input"]),
                modes(&m["modalities"]["output"]),
                m["reasoning"].as_bool(),
                m["tool_call"].as_bool(),
            )
        } else {
            (
                limit(&m["max_input_tokens"]),
                limit(&m["max_output_tokens"]),
                m["supports_vision"].as_bool().map(|vision| {
                    if vision {
                        vec!["text".into(), "image".into()]
                    } else {
                        vec!["text".into()]
                    }
                }),
                None,
                m["supports_reasoning"].as_bool(),
                m["supports_function_calling"].as_bool(),
            )
        };
        if ctx.is_none() && output.is_none() && input_modalities.is_none() && reasoning.is_none() {
            return;
        }
        out.insert(
            id.to_ascii_lowercase(),
            Reference {
                parameters: ModelParameters {
                    context_window: ctx,
                    max_output_tokens: output,
                    input_modalities,
                    output_modalities,
                    ..Default::default()
                },
                reasoning,
                tool_call,
                name: m["name"]
                    .as_str()
                    .filter(|n| n.len() <= 256)
                    .map(str::to_owned),
            },
        );
    };
    for (key, value) in payload.as_object().into_iter().flatten() {
        if dev && is_first_party_models_dev(key) {
            for (id, m) in value["models"].as_object().into_iter().flatten() {
                add(id, m);
            }
        } else if !dev
            && is_first_party_litellm_provider(
                value["litellm_provider"].as_str().unwrap_or_default(),
            )
        {
            add(key, value);
        }
    }
    out
}
pub(crate) fn hydrate(dir: &ConfigDir) {
    for (name, file) in SOURCES {
        if let Ok(data) = dir.load_model_catalog(file)
            && data.len() <= 4 * 1024 * 1024
            && let Ok(models) = serde_json::from_slice::<Models>(&data)
            && !models.is_empty()
            && models.len() <= 20000
            && models.values().all(|m| m.parameters.validate().is_ok())
        {
            store().write().unwrap().insert(name, Arc::new(models));
        }
    }
}
pub(crate) fn publish(dir: Option<&ConfigDir>, dev: bool, payload: &Value) -> Result<(), String> {
    let (name, file) = SOURCES[usize::from(!dev)];
    let models = parse(payload, dev);
    let mut feeds = store().write().unwrap();
    if models.is_empty()
        || feeds
            .get(name)
            .is_some_and(|old| models.len() * 2 < old.len())
    {
        return Err(format!("{name} 模型参数异常减少，保留上次结果"));
    }
    if feeds.get(name).is_some_and(|old| **old == models) {
        return Ok(());
    }
    let bytes = serde_json::to_vec(&models).map_err(|e| e.to_string())?;
    if bytes.len() > 4 * 1024 * 1024 {
        return Err(format!("{name} 参数缓存超限"));
    }
    if let Some(dir) = dir {
        let _ = dir
            .save_model_catalog(file, &bytes)
            .map_err(|e| e.to_string())?;
    }
    feeds.insert(name, Arc::new(models));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn catalog_reference_parses_official_limits_and_ignores_resellers() {
        let dev = parse(
            &json!({"google":{"models":{"gemini-test":{"limit":{"context":1048576,"output":65536},"reasoning":true,"modalities":{"input":["text","image"],"output":["text"]}}}},"openrouter":{"models":{"gemini-test":{"limit":{"context":123}}}}}),
            true,
        );
        assert_eq!(dev["gemini-test"].parameters.context_window, Some(1048576));
        assert_eq!(dev["gemini-test"].reasoning, Some(true));
        assert_eq!(dev["gemini-test"].parameters.reasoning_levels, None);
        let lite = parse(
            &json!({"test":{"litellm_provider":"openai","max_input_tokens":42000,"max_output_tokens":4096,"supports_vision":true}}),
            false,
        );
        assert_eq!(lite["test"].parameters.max_output_tokens, Some(4096));
        assert_eq!(
            lite["test"].parameters.input_modalities.as_deref().unwrap(),
            ["text", "image"]
        );
    }
}
