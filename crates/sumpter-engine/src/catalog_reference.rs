//! First-party models.dev specifications. LiteLLM participates in pricing only.
use crate::official_pricing_sync::is_first_party_models_dev;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock, RwLock},
};
use sumpter_core::{config::ModelParameters, config_store::ConfigDir, model_name::valid_token};

#[derive(Clone, Default, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Reference {
    pub parameters: ModelParameters,
    pub total_context: Option<u64>,
    pub max_input_tokens: Option<u64>,
    #[serde(default)]
    pub service_tiers: Vec<String>,
    pub reasoning: Option<bool>,
    pub tool_call: Option<bool>,
    pub name: Option<String>,
}
pub(crate) type Models = BTreeMap<String, Reference>;
const CACHE: &str = "models_dev.json";
fn store() -> &'static RwLock<Arc<Models>> {
    static MODELS: OnceLock<RwLock<Arc<Models>>> = OnceLock::new();
    MODELS.get_or_init(Default::default)
}
pub(crate) fn snapshot() -> Arc<Models> {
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
fn effort_levels(model: &Value) -> Option<Vec<String>> {
    if model["reasoning"] == false {
        return Some(vec!["none".into()]);
    }
    let mut levels = Vec::new();
    for value in model["reasoning_options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|o| o["type"] == "effort")
        .flat_map(|o| o["values"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .filter(|s| valid_token(s, 32))
    {
        let level = value.to_ascii_lowercase();
        if !levels.contains(&level) {
            levels.push(level);
        }
        if levels.len() == 32 {
            break;
        }
    }
    (!levels.is_empty()).then_some(levels)
}

fn speed_tiers(model: &Value) -> Vec<String> {
    // Only import speed modes, never vendor request fragments, prices or
    // unrelated modes such as pro (reasoning) and flex (deferred processing).
    let mut tiers = Vec::new();
    for (mode, id) in [
        ("fast", "priority"),
        ("priority", "priority"),
        ("ultrafast", "ultrafast"),
    ] {
        if model["experimental"]["modes"][mode]["provider"]["body"]["service_tier"] == id
            && !tiers.iter().any(|v| v == id)
        {
            tiers.push(id.to_owned());
        }
    }
    tiers
}

pub(crate) fn parse(payload: &Value) -> Models {
    let mut out = Models::new();
    for (provider, value) in payload.as_object().into_iter().flatten() {
        if !is_first_party_models_dev(provider) {
            continue;
        }
        for (key, m) in value["models"].as_object().into_iter().flatten() {
            let id = m["id"].as_str().unwrap_or(key).trim();
            if id.is_empty()
                || id.len() > 256
                || id.contains(char::is_control)
                || out.len() >= 20_000
            {
                continue;
            }
            let total_context = limit(&m["limit"]["context"]);
            let max_input_tokens =
                limit(&m["limit"]["input"]).filter(|n| total_context.is_none_or(|ctx| *n <= ctx));
            let parameters = ModelParameters {
                max_output_tokens: limit(&m["limit"]["output"]),
                input_modalities: modes(&m["modalities"]["input"]),
                output_modalities: modes(&m["modalities"]["output"]),
                reasoning_levels: effort_levels(m),
                ..Default::default()
            };
            let service_tiers = speed_tiers(m);
            let reasoning = m["reasoning"].as_bool();
            if total_context.is_none()
                && max_input_tokens.is_none()
                && parameters == ModelParameters::default()
                && service_tiers.is_empty()
                && reasoning.is_none()
            {
                continue;
            }
            out.insert(
                id.to_ascii_lowercase(),
                Reference {
                    parameters,
                    total_context,
                    max_input_tokens,
                    service_tiers,
                    reasoning,
                    tool_call: m["tool_call"].as_bool(),
                    name: m["name"]
                        .as_str()
                        .filter(|n| n.len() <= 256)
                        .map(str::to_owned),
                },
            );
        }
    }
    out
}

pub(crate) fn hydrate(dir: &ConfigDir) {
    // v0.4.101 stored limit.context in parameters.contextWindow and had no
    // serviceTiers. Read that cache as total context, never as a Codex limit.
    if let Ok(data) = dir.load_model_catalog(CACHE)
        && data.len() <= 4 * 1024 * 1024
        && let Ok(mut models) = serde_json::from_slice::<Models>(&data)
        && !models.is_empty()
        && models.len() <= 20000
        && models.values().all(|m| {
            m.parameters.validate().is_ok()
                && m.service_tiers
                    .iter()
                    .all(|s| matches!(s.as_str(), "priority" | "ultrafast"))
        })
    {
        for r in models.values_mut() {
            r.total_context = r.total_context.or(r.parameters.context_window.take());
        }
        *store().write().unwrap() = Arc::new(models);
    }
}

pub(crate) fn publish(dir: Option<&ConfigDir>, payload: &Value) -> Result<(), String> {
    let models = parse(payload);
    let mut active = store().write().unwrap();
    if models.is_empty() || models.len() * 2 < active.len() {
        return Err("models.dev 模型参数异常减少，保留上次结果".into());
    }
    if **active == models {
        return Ok(());
    }
    let bytes = serde_json::to_vec(&models).map_err(|e| e.to_string())?;
    if bytes.len() > 4 * 1024 * 1024 {
        return Err("models.dev 参数缓存超限".into());
    }
    if let Some(dir) = dir {
        let _ = dir
            .save_model_catalog(CACHE, &bytes)
            .map_err(|e| e.to_string())?;
    }
    *active = Arc::new(models);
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
        );
        assert_eq!(dev["gemini-test"].total_context, Some(1048576));
        assert_eq!(dev["gemini-test"].reasoning, Some(true));
        assert_eq!(dev["gemini-test"].parameters.reasoning_levels, None);
        assert_eq!(dev["gemini-test"].max_input_tokens, None);
    }

    #[test]
    fn catalog_reference_reads_distinct_limits_efforts_and_speed_modes() {
        let models = parse(&json!({"openai":{"models":{"sample":{
            "limit":{"context":1050000,"input":922000,"output":128000},
            "reasoning_options":[{"type":"budget_tokens","values":["budget"]},{"type":"effort","values":["high","HIGH","future","bad/value"]}],
            "experimental":{"modes":{
                "fast":{"provider":{"body":{"service_tier":"priority"}}},
                "ultrafast":{"provider":{"body":{"service_tier":"ultrafast"}}},
                "flex":{"provider":{"body":{"service_tier":"flex"}}},
                "pro":{"provider":{"body":{"reasoning":{"mode":"pro"}}}}
            }}
        }}}}));
        let r = &models["sample"];
        assert_eq!(
            (
                r.total_context,
                r.max_input_tokens,
                r.parameters.max_output_tokens
            ),
            (Some(1050000), Some(922000), Some(128000))
        );
        assert_eq!(r.parameters.context_window, None);
        assert_eq!(
            r.parameters.reasoning_levels.as_deref().unwrap(),
            ["high", "future"]
        );
        assert_eq!(r.service_tiers, ["priority", "ultrafast"]);
    }
}
