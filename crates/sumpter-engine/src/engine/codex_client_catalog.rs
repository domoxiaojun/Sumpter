//! Codex `{models:[...]}` catalog using upstream templates before registry
//! metadata, conservative defaults, and the intersection of effective routes.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};

use serde_json::{Value, json};

use super::LocalModelEntry;
use super::is_codex_chat_model;
use super::supports_extended_reasoning_levels;
use crate::model_catalog::{
    MAX_CODEX_CATALOG_BYTES, MetadataSource, ProviderModelMetadata, parse_provider_model,
};

const CODEX_CLIENT_MODELS_JSON: &str = include_str!("codex_client_models.json");
const DEFAULT_TEMPLATE_SLUG: &str = "gpt-5.5";
const LEGACY_REASONING_LEVELS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh"];

#[derive(Clone)]
pub(crate) struct CodexClientTemplates {
    by_slug: HashMap<String, Value>,
    default_template: Value,
    max_priority: i64,
}

pub(super) fn templates() -> &'static RwLock<CodexClientTemplates> {
    static TEMPLATES: OnceLock<RwLock<CodexClientTemplates>> = OnceLock::new();
    TEMPLATES.get_or_init(|| RwLock::new(load_templates()))
}

impl CodexClientTemplates {
    pub(super) fn lookup(&self, id: &str) -> Option<&Value> {
        let id = id.trim().to_ascii_lowercase();
        self.by_slug.get(&id).or_else(|| {
            id.split_once('/')
                .and_then(|(_, base)| self.by_slug.get(base))
        })
    }

    #[cfg(test)]
    pub(super) fn resolve_metadata(
        &self,
        upstream: &str,
        metadata: ProviderModelMetadata,
    ) -> ProviderModelMetadata {
        crate::model_catalog::complete_metadata(upstream, self.resolve_sparse(upstream, metadata))
    }

    pub(super) fn resolve_sparse(
        &self,
        upstream: &str,
        mut metadata: ProviderModelMetadata,
    ) -> ProviderModelMetadata {
        // Resolve before filling missing registry fields or merging routes:
        // a synthetic default must never override an official template value.
        let template = self
            .lookup(upstream)
            .or_else(|| self.lookup(&metadata.canonical_id));
        if let Some(official) = template.and_then(|value| parse_provider_model("codex", value)) {
            metadata.canonical_id = official.canonical_id;
            metadata.source = MetadataSource::CodexTemplate;
            macro_rules! prefer_template {
                ($($field:ident),+ $(,)?) => {
                    $(metadata.$field = official.$field.or(metadata.$field);)+
                };
            }
            prefer_template!(
                display_name,
                description,
                context_window,
                max_context_window,
                max_output_tokens,
                reasoning_levels,
                default_reasoning_level,
                input_modalities,
                output_modalities,
                supports_search_tool,
                prefer_websockets,
                service_tiers,
            );
        }
        // A known non-Codex provider cannot acquire Codex transport/tool
        // capabilities just by using a model ID that also has a template.
        if !metadata.providers.is_empty() && !is_pure_codex_provider(&metadata) {
            metadata.supports_search_tool = Some(false);
            metadata.prefer_websockets = Some(false);
            metadata.service_tiers = Some(Vec::new());
        }
        metadata
    }
}

fn load_templates() -> CodexClientTemplates {
    let payload: Value = serde_json::from_str(CODEX_CLIENT_MODELS_JSON)
        .expect("embedded Codex client catalog must be valid JSON");
    parse_templates(&payload).expect("embedded Codex client catalog is invalid")
}

fn parse_templates(payload: &Value) -> Result<CodexClientTemplates, String> {
    let models = payload
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| "models 必须是非空数组".to_string())?;
    if models.is_empty() {
        return Err("models 必须是非空数组".into());
    }
    let mut by_slug = HashMap::new();
    let mut default_template = None;
    let mut max_priority = 0_i64;
    for model in models {
        let slug = model
            .get("slug")
            .and_then(Value::as_str)
            .ok_or_else(|| "模型缺少 slug".to_string())?;
        let slug = slug.trim();
        if slug.is_empty() {
            return Err("模型 slug 不能为空".into());
        }
        if by_slug.contains_key(slug) {
            return Err(format!("模型 slug 重复: {slug}"));
        }
        let context = model
            .get("context_window")
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("{slug} 缺少 context_window"))?;
        let max_context = model
            .get("max_context_window")
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("{slug} 缺少 max_context_window"))?;
        if context == 0 || max_context == 0 || context > max_context {
            return Err(format!("{slug} context_window 无效"));
        }
        let levels = model
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("{slug} 缺少 supported_reasoning_levels"))?;
        if levels.is_empty() {
            return Err(format!("{slug} reasoning levels 不能为空"));
        }
        let default = model
            .get("default_reasoning_level")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{slug} 缺少 default_reasoning_level"))?;
        if !levels.iter().any(|level| {
            level
                .get("effort")
                .and_then(Value::as_str)
                .is_some_and(|effort| effort == default)
        }) {
            return Err(format!("{slug} default_reasoning_level 不在支持列表中"));
        }
        max_priority = max_priority.max(json_priority(model));
        if default_template.is_none() || slug == DEFAULT_TEMPLATE_SLUG {
            default_template = Some(model.clone());
        }
        by_slug.insert(slug.to_string(), model.clone());
    }
    let default_template = default_template.expect("validated nonempty models");
    Ok(CodexClientTemplates {
        by_slug,
        default_template,
        max_priority,
    })
}

pub(crate) fn replace_templates(payload: &Value) -> Result<u64, String> {
    let next = parse_templates(payload)?;
    let current = templates().read().map_err(|_| "模板锁已损坏".to_string())?;
    if current.by_slug == next.by_slug && current.default_template == next.default_template {
        return Ok(template_revision());
    }
    drop(current);
    *templates()
        .write()
        .map_err(|_| "模板锁已损坏".to_string())? = next;
    Ok(TEMPLATE_REVISION.fetch_add(1, Ordering::AcqRel) + 1)
}

static TEMPLATE_REVISION: AtomicU64 = AtomicU64::new(1);

pub(crate) fn template_revision() -> u64 {
    TEMPLATE_REVISION.load(Ordering::Acquire)
}

pub(super) fn codex_models_payload(models: &[LocalModelEntry], client_version: &str) -> Value {
    let mut entries = build_codex_models(models, client_version);
    let payload = json!({ "models": entries });
    if serde_json::to_vec(&payload)
        .map(|bytes| bytes.len() <= MAX_CODEX_CATALOG_BYTES)
        .unwrap_or(false)
    {
        return payload;
    }
    entries = compact_catalog_entries(entries);
    json!({ "models": entries })
}

const FALLBACK_INSTRUCTIONS: &str =
    "You are Codex, a coding agent. You and the user share one workspace.";

fn compact_catalog_entries(mut entries: Vec<Value>) -> Vec<Value> {
    for entry in &mut entries {
        let Some(object) = entry.as_object_mut() else {
            continue;
        };
        object.insert("base_instructions".into(), json!(FALLBACK_INSTRUCTIONS));
        object.insert(
            "model_messages".into(),
            json!({
                "instructions_template": FALLBACK_INSTRUCTIONS,
                "instructions_variables": null,
                "approvals": null,
                "collaboration_modes": null,
                "auto_review": null,
                "permissions": null,
                "multi_agent": null
            }),
        );
    }
    entries
}

fn build_codex_models(models: &[LocalModelEntry], client_version: &str) -> Vec<Value> {
    let templates = templates()
        .read()
        .expect("Codex client catalog lock poisoned");
    build_codex_models_with_templates(models, client_version, &templates)
}

fn build_codex_models_with_templates(
    models: &[LocalModelEntry],
    client_version: &str,
    templates: &CodexClientTemplates,
) -> Vec<Value> {
    let mut result = Vec::with_capacity(models.len());
    let mut extra_indexes = Vec::new();
    for model in models {
        if model.id.is_empty() || model.id.contains('*') {
            continue;
        }
        // The client alias is not evidence of an upstream model's identity.
        let template = templates.lookup(&model.metadata.canonical_id);
        let (mut entry, from_template) = if let Some(template) = template {
            (template.clone(), true)
        } else {
            (
                compact_fallback_template(&templates.default_template),
                false,
            )
        };
        apply_metadata_overrides(&mut entry, &model.metadata, from_template);
        if let Some(object) = entry.as_object_mut() {
            object.insert("slug".into(), json!(model.id));
            object.remove("cpa_capabilities");
            // API availability describes the local route. A template can describe
            // a ChatGPT-only model even when Sumpter exposes it through Responses.
            if !is_codex_chat_model(&model.capabilities) {
                object.insert("visibility".into(), json!("hide"));
                object.insert("supported_in_api".into(), json!(false));
            } else if !from_template || object.get("visibility").is_none_or(|v| v == "list") {
                object.insert("visibility".into(), json!("list"));
                object.insert("supported_in_api".into(), json!(true));
            }
            if !from_template {
                if model.metadata.canonical_id == "gpt-6.3-astra" {
                    // Match the CPA template's priority while our template feed lacks this model.
                    object.insert("priority".into(), json!(1));
                } else {
                    extra_indexes.push(result.len());
                }
            }
            if client_version == "cpa" {
                object.insert(
                    "cpa_capabilities".into(),
                    json!({"web_search": model.metadata.supports_web_search == Some(true)}),
                );
            }
        }
        sanitize_reasoning_levels(&mut entry, client_version);
        result.push(entry);
    }

    extra_indexes.sort_by_key(|&index| extra_display_name(&result[index]));
    for (rank, index) in extra_indexes.into_iter().enumerate() {
        if let Some(object) = result[index].as_object_mut() {
            object.insert(
                "priority".into(),
                json!(templates.max_priority + 100 * (rank as i64 + 1)),
            );
        }
    }

    result.sort_by_key(json_priority);
    disambiguate_display_names(&mut result);
    result
}

/// A remote template can retain a stale display name while its slug has been
/// changed or added as an alias. The slug is the routing identity, so duplicate
/// display names make the client picker show two indistinguishable choices and
/// can send a request to a model the user did not intend to select.
fn disambiguate_display_names(entries: &mut [Value]) {
    let original_names = entries
        .iter()
        .filter_map(|entry| entry.get("display_name").and_then(Value::as_str))
        .map(|name| name.to_ascii_lowercase())
        .collect::<std::collections::HashSet<_>>();
    let mut seen = std::collections::HashSet::new();
    for entry in entries {
        let Some(object) = entry.as_object_mut() else {
            continue;
        };
        let Some(display_name) = object.get("display_name").and_then(Value::as_str) else {
            continue;
        };
        if seen.insert(display_name.to_ascii_lowercase()) {
            continue;
        }
        let slug = object
            .get("slug")
            .and_then(Value::as_str)
            .filter(|slug| !slug.trim().is_empty())
            .map(ToString::to_string);
        let display_name = display_name.to_string();
        let mut suffix = 1;
        let mut fallback = slug
            .as_deref()
            .map(|slug| slug.to_string())
            .unwrap_or_else(|| format!("{display_name} #2"));
        let mut normalized = fallback.to_ascii_lowercase();
        while seen.contains(&normalized) || original_names.contains(&normalized) {
            fallback = match slug.as_deref() {
                Some(slug) if suffix == 1 => format!("{display_name} ({slug})"),
                Some(slug) => format!("{display_name} ({slug}) #{suffix}"),
                None => format!("{display_name} #{suffix}"),
            };
            normalized = fallback.to_ascii_lowercase();
            suffix += 1;
        }
        object.insert("display_name".into(), json!(fallback));
        seen.insert(normalized);
    }
}

fn compact_fallback_template(template: &Value) -> Value {
    let mut entry = template.clone();
    let Some(object) = entry.as_object_mut() else {
        return entry;
    };
    // These restrictions belong to the donor model, not to unrelated routes.
    for field in [
        "available_in_plans",
        "available_access_programs",
        "allow_only_chatgpt_workspace_executor",
        "allow_only_codex_cloud_agent_orchestrator",
        "minimal_client_version",
    ] {
        object.remove(field);
    }
    object.insert("base_instructions".into(), json!(FALLBACK_INSTRUCTIONS));
    object.insert(
        "model_messages".into(),
        json!({
            "instructions_template": FALLBACK_INSTRUCTIONS,
            "instructions_variables": null,
            "approvals": null,
            "collaboration_modes": null,
            "auto_review": null,
            "permissions": null,
            "multi_agent": null
        }),
    );
    object.insert("supports_search_tool".into(), json!(false));
    clear_model_specific_capabilities(object);
    object.insert("prefer_websockets".into(), json!(false));
    object.insert("service_tiers".into(), json!([]));
    object.insert("apply_patch_tool_type".into(), Value::Null);
    object.insert("upgrade".into(), Value::Null);
    object.insert("availability_nux".into(), Value::Null);
    entry
}

fn clear_model_specific_capabilities(object: &mut serde_json::Map<String, Value>) {
    object.insert("use_responses_lite".into(), json!(false));
    object.insert("supports_experimental_context".into(), json!(false));
    object.insert("supports_reasoning_effort_updates".into(), json!(false));
    object.insert("experimental_supported_tools".into(), json!([]));
    object.insert("web_search_tool_type".into(), json!("text"));
    object.insert("tool_mode".into(), json!("direct"));
    object.insert("default_service_tier".into(), Value::Null);
}

fn is_pure_codex_provider(metadata: &ProviderModelMetadata) -> bool {
    !metadata.providers.is_empty()
        && metadata
            .providers
            .iter()
            .all(|provider| provider.contains("codex") || provider == "openai")
}

fn apply_metadata_overrides(
    entry: &mut Value,
    metadata: &ProviderModelMetadata,
    from_template: bool,
) {
    let Some(object) = entry.as_object_mut() else {
        return;
    };
    if !from_template || metadata.source == MetadataSource::EndpointCatalog {
        object.insert(
            "display_name".into(),
            json!(metadata.display_name.as_deref().unwrap_or(&metadata.id)),
        );
        object.insert(
            "description".into(),
            json!(metadata.description.as_deref().unwrap_or(&metadata.id)),
        );
    }
    if let Some(context) = metadata.context_window {
        object.insert("context_window".into(), json!(context));
    }
    if let Some(max_context) = metadata.max_context_window {
        object.insert("max_context_window".into(), json!(max_context));
    }
    if let Some(max_output) = metadata.max_output_tokens {
        object.insert("max_tokens".into(), json!(max_output));
    }
    if let Some(levels) = &metadata.reasoning_levels {
        // Retain official descriptions for levels that survive aggregation.
        let template_levels = object
            .get("supported_reasoning_levels")
            .and_then(Value::as_array);
        let levels = levels
            .iter()
            .map(|effort| {
                template_levels
                    .and_then(|levels| levels.iter().find(|level| level["effort"] == *effort))
                    .cloned()
                    .unwrap_or_else(|| json!({ "effort": effort, "description": reasoning_description(effort) }))
            })
            .collect::<Vec<_>>();
        if !levels.is_empty() {
            object.insert("supported_reasoning_levels".into(), json!(levels));
            let default = metadata
                .default_reasoning_level
                .as_deref()
                .filter(|level| levels.iter().any(|entry| entry["effort"] == *level))
                .unwrap_or_else(|| levels[0]["effort"].as_str().unwrap_or("none"));
            object.insert("default_reasoning_level".into(), json!(default));
        } else {
            object.insert("supported_reasoning_levels".into(), json!([]));
            object.remove("default_reasoning_level");
        }
    }
    if let Some(modalities) = &metadata.input_modalities {
        let modalities = modalities
            .iter()
            .map(|modality| modality.to_ascii_lowercase())
            .filter(|modality| modality == "text" || modality == "image")
            .collect::<Vec<_>>();
        let has_image = modalities.iter().any(|modality| modality == "image");
        object.insert("input_modalities".into(), json!(modalities));
        if !has_image {
            object.remove("supports_image_detail_original");
        }
    }
    let should_clear_capabilities =
        !from_template || (!metadata.providers.is_empty() && !is_pure_codex_provider(metadata));
    object.insert(
        "supports_search_tool".into(),
        json!(metadata.supports_search_tool == Some(true)),
    );
    object.insert("prefer_websockets".into(), json!(false));
    if should_clear_capabilities {
        clear_model_specific_capabilities(object);
        object.insert("apply_patch_tool_type".into(), Value::Null);
        object.insert("upgrade".into(), Value::Null);
        object.insert("availability_nux".into(), Value::Null);
    }
    // Do not grant a tool just because an unrelated client template lists it.
    let client = &metadata.client;
    object.insert(
        "supports_parallel_tool_calls".into(),
        json!(client.parallel == Some(true)),
    );
    if client.updates == Some(false) {
        object.insert("supports_reasoning_effort_updates".into(), json!(false));
    }
    if let Some(tools) = object
        .get_mut("experimental_supported_tools")
        .and_then(Value::as_array_mut)
    {
        tools.retain(|tool| {
            tool.as_str().is_some_and(|id| {
                client
                    .tools
                    .as_ref()
                    .is_some_and(|list| list.iter().any(|s| s == id))
            })
        });
    }
    let tier_ids = metadata.service_tiers.as_deref().unwrap_or_default();
    let template_tiers = object.get("service_tiers").and_then(Value::as_array);
    let tiers: Vec<_> = tier_ids
        .iter()
        .map(|id| {
            if let Some(label)=client.labels.get(id) && (label.name.is_some() || label.description.is_some()){
                return json!({"id":id,"name":label.name.as_deref().unwrap_or(if id=="priority" {"Fast"}else{id}),"description":label.description.as_deref().unwrap_or("")});
            }
            template_tiers
                .and_then(|tiers| tiers.iter().find(|tier| tier["id"] == *id))
                .cloned()
                .unwrap_or_else(|| {
                    let name = if id == "priority" { "Fast" } else { id };
                    json!({
                        "id": id,
                        "name": name,
                        "description": "Service tier supported by the configured routes"
                    })
                })
        })
        .collect();
    let speeds = client.aliases(tier_ids);
    let default = client
        .default_tier
        .as_ref()
        .filter(|id| tier_ids.contains(id));
    object.insert("default_service_tier".into(), json!(default));
    object.insert("service_tiers".into(), json!(tiers));
    object.insert("additional_speed_tiers".into(), json!(speeds));
}

fn reasoning_description(level: &str) -> &'static str {
    match level {
        "none" => "No reasoning",
        "minimal" => "Fastest responses with minimal reasoning",
        "low" => "Fast responses with lighter reasoning",
        "medium" => "Balances speed and reasoning depth for everyday tasks",
        "high" => "Greater reasoning depth for complex problems",
        "xhigh" => "Extra high reasoning depth for complex problems",
        "max" => "Maximum available reasoning depth for complex problems",
        "persistent" => "Keep working on long-running tasks",
        _ => "Reasoning effort supported by this model",
    }
}

fn extra_display_name(entry: &Value) -> String {
    entry
        .get("display_name")
        .and_then(Value::as_str)
        .or_else(|| entry.get("slug").and_then(Value::as_str))
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn json_priority(entry: &Value) -> i64 {
    entry
        .get("priority")
        .and_then(Value::as_i64)
        .or_else(|| {
            entry
                .get("priority")
                .and_then(Value::as_u64)
                .map(|value| value as i64)
        })
        .unwrap_or(100)
}

fn sanitize_reasoning_levels(entry: &mut Value, client_version: &str) {
    let extended = supports_extended_reasoning_levels(client_version);
    if super::client_version_at_least(client_version, (0, 177, 0)) {
        return;
    }
    let Some(levels) = entry
        .get_mut("supported_reasoning_levels")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    levels.retain(|level| {
        level
            .get("effort")
            .and_then(Value::as_str)
            .is_some_and(|effort| {
                LEGACY_REASONING_LEVELS.contains(&effort)
                    || (extended && matches!(effort, "max" | "ultra"))
            })
    });
    let allowed: Vec<String> = levels
        .iter()
        .filter_map(|level| {
            level
                .get("effort")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .collect();
    if allowed.is_empty() {
        if let Some(object) = entry.as_object_mut() {
            object.remove("supported_reasoning_levels");
            object.remove("default_reasoning_level");
        }
        return;
    }
    let default = entry
        .get("default_reasoning_level")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !allowed.iter().any(|effort| effort == default)
        && let Some(object) = entry.as_object_mut()
    {
        object.insert("default_reasoning_level".into(), json!(allowed[0]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_catalog::{aggregate_metadata, fallback_metadata, parse_provider_metadata};
    use sumpter_core::capability::ModelCapability;

    fn render(
        templates: &CodexClientTemplates,
        id: &str,
        routes: Vec<ProviderModelMetadata>,
    ) -> Value {
        let model = LocalModelEntry {
            compatibility: Default::default(),
            id: id.into(),
            capabilities: vec![ModelCapability::Text],
            metadata: aggregate_metadata(id, routes),
        };
        build_codex_models_with_templates(&[model], "0.156.1", templates).remove(0)
    }

    #[test]
    fn persistent_restores_only_the_missing_cpa_tail_and_respects_route_limits() {
        use super::super::catalog_metadata::Resolver;
        use crate::model_catalog::{
            EndpointCapabilities, endpoint_fingerprint, extract_route_capabilities,
        };
        use sumpter_core::config::Endpoint;
        let id = "gpt-6.3-astra";
        let mut ep: Endpoint = serde_json::from_value(json!({
            "id":"ep","baseURL":"https://test.invalid","protocol":"auto","enabled":true,
            "mappings":[{"clientPattern":"alias","upstreamModel":id}]
        }))
        .unwrap();
        let mut entry = json!({
            "slug":id, "context_window":272000, "max_context_window":872000,
            "default_reasoning_level":"medium", "supports_reasoning_effort_updates":true,
            "supported_reasoning_levels":[{"effort":"low"},{"effort":"medium"},{"effort":"high"},
                {"effort":"xhigh"},{"effort":"max"},{"effort":"ultra"},{"effort":"persistent"}]
        });
        let templates = parse_templates(&json!({"models":[entry]})).unwrap();
        entry["supported_reasoning_levels"]
            .as_array_mut()
            .unwrap()
            .pop();
        let resolve = |endpoint: &Endpoint, row: &Value| {
            let claims = extract_route_capabilities(&json!({"models":[row]}));
            let ledger = EndpointCapabilities::from([(
                "ep".into(),
                (endpoint_fingerprint(endpoint), claims),
            )]);
            Resolver::new(&templates, &ledger)
                .resolve(endpoint, &endpoint.mappings[0], id)
                .metadata
        };
        let ordinary = resolve(&ep, &entry);
        entry["cpa_capabilities"] = json!({"web_search":true});
        let cpa = resolve(&ep, &entry);
        let show = |routes, version| {
            let model = LocalModelEntry {
                compatibility: Default::default(),
                id: "alias".into(),
                capabilities: vec![ModelCapability::Text],
                metadata: aggregate_metadata("alias", routes),
            };
            let result = build_codex_models_with_templates(&[model], version, &templates);
            assert_eq!(result[0]["slug"], "alias");
            result[0]["supported_reasoning_levels"]
                .as_array()
                .unwrap()
                .last()
                .unwrap()["effort"]
                .clone()
        };
        assert_eq!(show(vec![cpa.clone()], "0.177.1"), "persistent");
        assert_eq!(show(vec![cpa.clone()], "0.176.0"), "ultra");
        assert_eq!(show(vec![cpa.clone(), ordinary], "0.177.1"), "ultra");
        ep.mappings[0].metadata_overrides =
            Some(serde_json::from_value(json!({"reasoningLevels":["low","high"]})).unwrap());
        assert_eq!(show(vec![resolve(&ep, &entry)], "0.177.1"), "high");
        ep.mappings[0].metadata_overrides = None;
        entry["reasoning"] = json!(false);
        assert_eq!(show(vec![resolve(&ep, &entry)], "0.177.1"), "none");
    }

    #[test]
    fn official_template_wins_over_sparse_or_conflicting_registry_fields() {
        let templates = load_templates();
        for slug in ["gpt-6.1-sol", "gpt-6-sol", "gpt-6-luna"] {
            for fields in [
                json!({"id": slug, "context_length": 272000}),
                json!({
                    "id": slug, "context_length": 128000, "max_context_window": 128000,
                    "thinking": {"levels": ["none"]}, "default_reasoning_level": "none",
                    "input_modalities": ["text"], "supports_web_search": false,
                    "prefer_websockets": false, "service_tiers": [],
                    "max_completion_tokens": 64000
                }),
            ] {
                // The real registry repeats the same sparse model across plans.
                let index = parse_provider_metadata(&json!({
                    "codex-team": [fields.clone()], "codex-plus": [fields.clone()], "codex-pro": [fields]
                })).unwrap();
                let metadata =
                    templates.resolve_metadata(slug, index.lookup(slug).unwrap().clone());
                assert_eq!(metadata.source, MetadataSource::CodexTemplate);
                let entry = render(&templates, slug, vec![metadata]);
                let official = &templates.by_slug[slug];
                for field in [
                    "context_window",
                    "max_context_window",
                    "input_modalities",
                    "supported_reasoning_levels",
                    "default_reasoning_level",
                    "supports_search_tool",
                    "service_tiers",
                    "base_instructions",
                    "model_messages",
                    "supports_image_detail_original",
                ] {
                    assert_eq!(entry[field], official[field], "{slug}: {field}");
                }
                // Upstream templates cannot enable an unsupported inbound transport.
                assert_eq!(entry["prefer_websockets"], false);
                assert_eq!(
                    entry["context_window"],
                    if slug == "gpt-6.1-sol" {
                        500000
                    } else {
                        272000
                    }
                );
                assert_eq!(entry["max_context_window"], 872000);
                if index.lookup(slug).unwrap().max_output_tokens.is_some() {
                    // Registry fields still fill gaps in the official template.
                    assert_eq!(entry["max_tokens"], 64000);
                }
            }
        }
    }

    #[test]
    fn upstream_template_survives_client_alias_and_absent_registry() {
        let templates = load_templates();
        let upstream = "codex-team/gpt-6.1-sol";
        let metadata = templates.resolve_metadata(upstream, fallback_metadata(upstream));
        let entry = render(&templates, "my-coding-model", vec![metadata]);
        assert_eq!(entry["slug"], "my-coding-model");
        assert_eq!(entry["display_name"], "GPT-6.1-Sol");
        assert_eq!(entry["max_context_window"], 872000);
        assert_eq!(entry["supports_search_tool"], true);

        // A client alias resembling an official model must not select its template.
        let metadata =
            templates.resolve_metadata("custom-upstream", fallback_metadata("custom-upstream"));
        let entry = render(&templates, "gpt-6.1-sol", vec![metadata]);
        assert_eq!(entry["slug"], "gpt-6.1-sol");
        assert_eq!(entry["context_window"], 128000);
        assert_eq!(entry["max_context_window"], 128000);
        assert_eq!(entry["input_modalities"], json!(["text"]));
        assert_eq!(entry["supports_search_tool"], false);
        assert_eq!(entry["prefer_websockets"], false);
        assert_eq!(entry["service_tiers"], json!([]));
    }

    #[test]
    fn duplicate_template_display_names_use_their_real_slugs() {
        let mut payload: Value = serde_json::from_str(CODEX_CLIENT_MODELS_JSON).unwrap();
        let models = payload["models"].as_array_mut().unwrap();
        let mut stale = models[0].clone();
        stale["slug"] = json!("gpt-5.5");
        models.push(stale);
        let templates = parse_templates(&payload).unwrap();
        let entries = build_codex_models_with_templates(
            &[
                LocalModelEntry {
                    compatibility: Default::default(),
                    id: "gpt-6.1-sol".into(),
                    capabilities: vec![ModelCapability::Text],
                    metadata: aggregate_metadata(
                        "gpt-6.1-sol",
                        vec![fallback_metadata("gpt-6.1-sol")],
                    ),
                },
                LocalModelEntry {
                    compatibility: Default::default(),
                    id: "gpt-5.5".into(),
                    capabilities: vec![ModelCapability::Text],
                    metadata: aggregate_metadata("gpt-5.5", vec![fallback_metadata("gpt-5.5")]),
                },
            ],
            "0.156.1",
            &templates,
        );
        assert_eq!(entries[0]["display_name"], "GPT-6.1-Sol");
        assert_eq!(entries[1]["display_name"], "gpt-5.5");
        assert_ne!(entries[0]["display_name"], entries[1]["display_name"]);
    }

    #[test]
    fn display_name_disambiguation_keeps_names_unique_and_descriptions_intact() {
        let mut entries = vec![
            json!({"display_name": "Model", "description": "first", "slug": "first"}),
            json!({"display_name": "Model", "description": "second", "slug": "other"}),
            json!({"display_name": "Model", "description": "third", "slug": "other"}),
            json!({"display_name": "other", "description": "fourth", "slug": "fourth"}),
        ];

        disambiguate_display_names(&mut entries);

        let names = entries
            .iter()
            .map(|entry| entry["display_name"].as_str().unwrap().to_ascii_lowercase())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(names.len(), entries.len());
        assert_eq!(entries[0]["display_name"], "Model");
        assert_eq!(entries[1]["display_name"], "Model (other)");
        assert_eq!(entries[2]["display_name"], "Model (other) #2");
        assert_eq!(entries[3]["display_name"], "other");
        assert_eq!(entries[1]["description"], "second");
        assert_eq!(entries[2]["description"], "third");
    }

    #[test]
    fn routes_intersect_after_template_resolution() {
        let templates = load_templates();
        let official = templates.resolve_metadata("gpt-6.1-sol", fallback_metadata("gpt-6.1-sol"));
        let index = parse_provider_metadata(&json!({"provider-b": [{
            "id": "limited-upstream", "context_length": 64000,
            "thinking": {"levels": ["low"]}, "input_modalities": ["text"]
        }]}))
        .unwrap();
        let limited = templates.resolve_metadata(
            "limited-upstream",
            index.lookup("limited-upstream").unwrap().clone(),
        );
        for routes in [
            vec![official.clone(), limited.clone()],
            vec![limited, official],
        ] {
            let entry = render(&templates, "gpt-6.1-sol", routes);
            assert_eq!(entry["context_window"], 64000);
            assert_eq!(entry["max_context_window"], 64000);
            assert_eq!(entry["input_modalities"], json!(["text"]));
            assert_eq!(
                entry["supported_reasoning_levels"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(entry["default_reasoning_level"], "low");
            assert_eq!(entry["supports_search_tool"], false);
            assert_eq!(entry["prefer_websockets"], false);
            assert_eq!(entry["service_tiers"], json!([]));
        }
    }

    #[test]
    fn non_codex_provider_keeps_template_windows_without_codex_capabilities() {
        let templates = load_templates();
        let index =
            parse_provider_metadata(&json!({"provider-b": [{"id": "gpt-6.1-sol"}]})).unwrap();
        let metadata =
            templates.resolve_metadata("gpt-6.1-sol", index.lookup("gpt-6.1-sol").unwrap().clone());
        let entry = render(&templates, "shared", vec![metadata]);
        assert_eq!(entry["context_window"], 500000);
        assert_eq!(entry["max_context_window"], 872000);
        assert_eq!(entry["supports_search_tool"], false);
        assert_eq!(entry["prefer_websockets"], false);
        assert_eq!(entry["service_tiers"], json!([]));
        assert_eq!(entry.get("apply_patch_tool_type"), Some(&Value::Null));
    }

    #[test]
    fn templates_without_legacy_default_use_payload_order_and_clear_fallback_capabilities() {
        let mut payload: Value = serde_json::from_str(CODEX_CLIENT_MODELS_JSON).unwrap();
        payload["models"]
            .as_array_mut()
            .unwrap()
            .retain(|model| model["slug"] != DEFAULT_TEMPLATE_SLUG);
        crate::model_catalog::validate_codex_metadata(&payload).unwrap();
        let templates = parse_templates(&payload).unwrap();
        assert_eq!(
            templates.default_template["slug"],
            payload["models"][0]["slug"]
        );
        let metadata = templates.resolve_metadata("custom", fallback_metadata("custom"));
        let entry = render(&templates, "custom", vec![metadata]);
        for field in [
            "use_responses_lite",
            "supports_experimental_context",
            "supports_search_tool",
            "prefer_websockets",
            "supports_reasoning_effort_updates",
        ] {
            assert_eq!(entry[field], false, "{field}");
        }
        assert_eq!(entry["experimental_supported_tools"], json!([]));
        assert_eq!(entry["additional_speed_tiers"], json!([]));
        assert_eq!(entry["tool_mode"], "direct");

        let mut legacy = payload["models"][1].clone();
        legacy["slug"] = json!(DEFAULT_TEMPLATE_SLUG);
        payload["models"].as_array_mut().unwrap().push(legacy);
        assert_eq!(
            parse_templates(&payload).unwrap().default_template["slug"],
            DEFAULT_TEMPLATE_SLUG
        );
    }

    #[test]
    fn fallback_chat_routes_do_not_inherit_template_access_restrictions() {
        let mut donor = load_templates().default_template;
        donor["slug"] = json!(DEFAULT_TEMPLATE_SLUG);
        donor["visibility"] = json!("hide");
        donor["supported_in_api"] = json!(false);
        donor["available_in_plans"] = json!(["pro"]);
        donor["available_access_programs"] = json!({"cyber": ["standard"]});
        donor["minimal_client_version"] = json!("9.0.0");
        donor["allow_only_chatgpt_workspace_executor"] = json!(true);
        donor["allow_only_codex_cloud_agent_orchestrator"] = json!(true);
        let templates = parse_templates(&json!({"models": [donor]})).unwrap();
        let entry = render(&templates, "custom", vec![fallback_metadata("custom")]);
        assert_eq!(entry["visibility"], "list");
        assert_eq!(entry["supported_in_api"], true);
        for field in [
            "available_in_plans",
            "available_access_programs",
            "minimal_client_version",
            "allow_only_chatgpt_workspace_executor",
            "allow_only_codex_cloud_agent_orchestrator",
        ] {
            assert!(entry.get(field).is_none(), "{field}");
        }

        let exact = render(
            &templates,
            DEFAULT_TEMPLATE_SLUG,
            vec![fallback_metadata(DEFAULT_TEMPLATE_SLUG)],
        );
        assert_eq!(exact["visibility"], "hide");
        assert_eq!(exact["supported_in_api"], false);
        assert_eq!(exact["available_in_plans"], json!(["pro"]));
    }

    #[test]
    fn invalid_template_update_preserves_active_templates_and_revision() {
        let before = templates().read().unwrap().by_slug.clone();
        let revision = template_revision();
        for payload in [
            json!({"models": []}),
            json!({"models": [{"slug":"broken"}]}),
        ] {
            assert!(replace_templates(&payload).is_err());
            assert_eq!(templates().read().unwrap().by_slug, before);
            assert_eq!(template_revision(), revision);
        }
    }
}
