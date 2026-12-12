//! Catalog implementation for the shared engine.

use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{Value, json};

use sumpter_core::config::AppConfig;

use crate::model_catalog::{ProviderModelMetadata, aggregate_metadata};

use super::context::header_value;
use super::http_response::{error_response, json_response};
use super::protocol::{decoded_query_value, strict_percent_decode};

#[path = "catalog_metadata.rs"]
mod catalog_metadata;
#[path = "codex_client_catalog.rs"]
pub(crate) mod codex_client_catalog;

pub(super) fn supports_extended_reasoning_levels(client_version: &str) -> bool {
    client_version_at_least(client_version, (0, 144, 0))
}

pub(super) fn client_version_at_least(client_version: &str, minimum: (u64, u64, u64)) -> bool {
    let version = client_version.trim().trim_start_matches('v');
    if matches!(version, "cpa" | "latest") {
        return true;
    }
    let mut parts = version.split('.');
    let Some(major) = parts.next().and_then(|v| v.parse::<u64>().ok()) else {
        return false;
    };
    let Some(minor) = parts.next().and_then(|v| v.parse::<u64>().ok()) else {
        return false;
    };
    let Ok(patch) = parts.next().unwrap_or("0").parse::<u64>() else {
        return false;
    };
    parts.next().is_none() && (major, minor, patch) >= minimum
}

pub(super) fn is_gemini_models_tree(path: &str) -> bool {
    ["/v1beta/models", "/v1alpha/models"].iter().any(|root| {
        path.strip_prefix(root)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

pub(super) fn is_local_models_path(path: &str) -> bool {
    if [
        "/v1/models",
        "/models",
        "/openai/v1/models",
        "/backend-api/codex/models",
        "/v1beta/models",
        "/v1alpha/models",
    ]
    .contains(&path)
    {
        return true;
    }
    local_model_id_from_path(path).is_some()
}

pub(super) fn local_model_id_from_path(path: &str) -> Option<String> {
    [
        "/v1/models/",
        "/models/",
        "/openai/v1/models/",
        "/backend-api/codex/models/",
        "/v1beta/models/",
        "/v1alpha/models/",
    ]
    .iter()
    .find_map(|prefix| path.strip_prefix(prefix))
    .and_then(|id| strict_percent_decode(id, false))
    .filter(|id| {
        !id.chars()
            .any(|ch| ch.is_control() || matches!(ch, '?' | '#' | '\\' | '%'))
            && id
                .split('/')
                .all(|segment| !segment.is_empty() && !matches!(segment, "." | ".."))
            && (!is_gemini_models_tree(path)
                || (!id.starts_with("models/") && crate::request_build::valid_gemini_model(id)))
    })
}

#[derive(Clone)]
pub(super) struct LocalModelEntry {
    pub(super) compatibility: sumpter_core::request_policy::CompatibilityProfile,
    pub(super) id: String,
    pub(super) capabilities: Vec<sumpter_core::capability::ModelCapability>,
    pub(super) metadata: ProviderModelMetadata,
}

/// Resolve an extension suffix only when the base is authorized and all
/// native routes advertise it. An actual model containing parentheses wins.
pub(super) fn extension_suffix(
    config: &AppConfig,
    model: &str,
    ledger: &crate::model_catalog::EndpointCapabilities,
    source: sumpter_core::config::ProviderProtocol,
) -> Option<(String, sumpter_core::model_name::ReasoningEffort)> {
    use sumpter_core::model_name::ReasoningEffort;
    let (base, token) = model.strip_suffix(')')?.rsplit_once('(')?;
    let effort @ ReasoningEffort::Other(_) = ReasoningEffort::from_wire(token.trim())? else {
        return None;
    };
    let base = base.trim();
    if base.is_empty()
        || config.routing_endpoints().iter().any(|s| {
            s.endpoint.enabled
                && (s
                    .endpoint
                    .mappings
                    .iter()
                    .any(|m| m.client_pattern == model)
                    || s.endpoint
                        .catalog
                        .as_ref()
                        .is_some_and(|c| c.models.iter().any(|id| id == model)))
        })
    {
        return None;
    }
    let rows = collect_local_models(config, None, Some(base), ledger, source, false);
    rows.iter()
        .any(|row| {
            row.metadata.known.contains("reasoningLevels")
                && row
                    .metadata
                    .reasoning_levels
                    .as_ref()
                    .is_some_and(|levels| levels.iter().any(|s| s == effort.as_str()))
        })
        .then(|| (base.to_owned(), effort))
}

fn collect_local_models(
    config: &AppConfig,
    requested_capability: Option<sumpter_core::capability::ModelCapability>,
    requested_id: Option<&str>,
    ledger: &crate::model_catalog::EndpointCapabilities,
    source: sumpter_core::config::ProviderProtocol,
    explain: bool,
) -> Vec<LocalModelEntry> {
    let templates = codex_client_catalog::templates()
        .read()
        .expect("Codex client catalog lock poisoned");
    let resolver = catalog_metadata::Resolver::new(&templates, ledger);
    let mut models = std::collections::BTreeMap::<
        String,
        (
            Vec<sumpter_core::capability::ModelCapability>,
            Vec<ProviderModelMetadata>,
        ),
    >::new();
    let scoped_endpoints = config.routing_endpoints();
    for scoped in scoped_endpoints.iter().filter(|e| e.endpoint.enabled) {
        let endpoint = &scoped.endpoint;
        // Endpoint-level native capabilities are intentionally absent from
        // this model catalog. The upstream may omit private/Realtime IDs;
        // capability routing must not fabricate model rows.
        let mut concrete_models = std::collections::BTreeSet::new();
        for mapping in &endpoint.mappings {
            let pattern = mapping.client_pattern.trim();
            let cleaned_pattern = sumpter_core::model_name::clean(pattern);
            if cleaned_pattern.contains('*') {
                for model in endpoint
                    .catalog
                    .as_ref()
                    .into_iter()
                    .flat_map(|catalog| catalog.models.iter())
                    .map(|model| sumpter_core::model_name::clean(model))
                    .filter(|model| {
                        !model.is_empty()
                            && !model.contains('*')
                            && sumpter_core::model_name::pattern_matches(&cleaned_pattern, model)
                    })
                {
                    concrete_models.insert(model);
                }
            } else {
                let model = sumpter_core::capability::canonical_model_from_pattern(pattern);
                if !model.is_empty() && !model.contains('*') {
                    concrete_models.insert(model);
                }
            }
        }

        for model in concrete_models {
            if requested_id.is_some_and(|id| id != model) {
                continue;
            }
            // Directory classification must use the same capability-aware
            // precedence as the planner.  A precise text mapping must not
            // hide a broader image/video/live mapping for the same logical
            // model, and a mapping can intentionally advertise more than one
            // capability.  Resolve each capability independently, then union
            // only the capabilities that are actually routable.
            let wanted_capabilities = requested_capability
                .map(|wanted| vec![wanted])
                .unwrap_or_else(|| {
                    vec![
                        sumpter_core::capability::ModelCapability::Text,
                        sumpter_core::capability::ModelCapability::Image,
                        sumpter_core::capability::ModelCapability::Video,
                        sumpter_core::capability::ModelCapability::Audio,
                        sumpter_core::capability::ModelCapability::Live,
                        sumpter_core::capability::ModelCapability::Files,
                    ]
                });
            let mut resolved_capabilities = Vec::new();
            for wanted in wanted_capabilities {
                let Some(mapping) = endpoint.mapping_for_capability(&model, wanted) else {
                    continue;
                };
                let capabilities = sumpter_core::capability::capabilities_for_model(
                    &mapping.capabilities,
                    &mapping.client_pattern,
                    &model,
                );
                for capability in capabilities {
                    if !resolved_capabilities.contains(&capability) {
                        resolved_capabilities.push(capability);
                    }
                }
            }
            if !resolved_capabilities.is_empty() {
                let entry = models.entry(model.clone()).or_default();
                for capability in resolved_capabilities {
                    if !entry.0.contains(&capability) {
                        entry.0.push(capability);
                    }
                }
                // Text metadata is resolved below using the exact plan, including
                // wildcard fallbacks whose own catalog may omit this concrete ID.
                if entry
                    .0
                    .contains(&sumpter_core::capability::ModelCapability::Text)
                {
                    continue;
                }
                let mut upstream_candidates = std::collections::BTreeMap::new();
                for wanted in [
                    sumpter_core::capability::ModelCapability::Text,
                    sumpter_core::capability::ModelCapability::Image,
                    sumpter_core::capability::ModelCapability::Video,
                    sumpter_core::capability::ModelCapability::Audio,
                    sumpter_core::capability::ModelCapability::Live,
                    sumpter_core::capability::ModelCapability::Files,
                ] {
                    if let Some(mapping) = endpoint.mapping_for_capability(&model, wanted) {
                        let upstream = mapping.upstream_model_for(&model);
                        upstream_candidates
                            .entry(upstream.clone())
                            .or_insert_with(|| {
                                resolver.resolve(endpoint, mapping, &upstream).metadata
                            });
                    }
                }
                entry.1.extend(upstream_candidates.into_values());
            }
        }
    }
    models
        .into_iter()
        .map(|(id, (mut capabilities, metadata))| {
            capabilities.sort_by_key(|capability| capability.as_str());
            let mut candidates = metadata;
            let mut selected = Vec::new();
            // Use the same native-first candidate set as Responses dispatch.
            // Templates describe model semantics; only endpoint discovery can
            // assert transport/tool capabilities of an actual route.
            let request =
                sumpter_core::routing::RoutingRequest::from_value(&json!({"model": id})).unwrap();
            let mut effective: Option<crate::model_catalog::RouteCapabilities> = None;
            let mut compatibility: Option<sumpter_core::request_policy::CompatibilityProfile> =
                None;
            if let Ok(plan) =
                sumpter_core::routing::RoutePlanner::plan_for_source(&request, config, source)
            {
                if capabilities.contains(&sumpter_core::capability::ModelCapability::Text) {
                    candidates.clear();
                }
                for route in plan.endpoints {
                    let native = route.route_mode == sumpter_core::routing::RouteMode::Native;
                    let mut caps = config
                        .endpoint(&route.endpoint_id)
                        .filter(|_| native)
                        .and_then(|ep| resolver.claims(ep))
                        .and_then(|models| models.get(&route.upstream_model))
                        .cloned()
                        .unwrap_or_default();
                    if capabilities.contains(&sumpter_core::capability::ModelCapability::Text)
                        && let Some(scoped) = scoped_endpoints.iter().find(|s| {
                            s.endpoint.id == route.endpoint_id && s.group_id == route.model_group_id
                        })
                        && let Some(mapping) = scoped.endpoint.mapping_for(&route.routed_model)
                    {
                        if native {
                            resolver.apply_speeds(mapping, &route.upstream_model, &mut caps);
                        }
                        let mut row = resolver
                            .resolve(&scoped.endpoint, mapping, &route.upstream_model)
                            .metadata;
                        if route.route_mode != sumpter_core::routing::RouteMode::Native {
                            if let Some(levels) = &mut row.reasoning_levels {
                                levels.retain(|s| {
                                    sumpter_core::model_name::ReasoningEffort::parse(s).is_some_and(
                                        |e| {
                                            e!=sumpter_core::model_name::ReasoningEffort::Persistent
                                        },
                                    )
                                });
                            }
                            row.default_reasoning_level = row.default_reasoning_level.filter(|v| {
                                row.reasoning_levels
                                    .as_ref()
                                    .is_some_and(|levels| levels.contains(v))
                            });
                        }
                        if explain {
                            let translated =
                                route.route_mode != sumpter_core::routing::RouteMode::Native;
                            selected.push((
                                route.endpoint_name.clone(),
                                translated,
                                caps.service_tiers.clone(),
                            ));
                        }
                        candidates.push(row);
                    }
                    let profile = config
                        .request_policy
                        .profile(&route.endpoint_id, &route.upstream_model, route.protocol)
                        .cloned()
                        .unwrap_or_default();
                    match &mut compatibility {
                        Some(current) => current.intersect(&profile),
                        None => compatibility = Some(profile),
                    }
                    match &mut effective {
                        Some(current) => current.intersect(&caps),
                        None => effective = Some(caps),
                    }
                }
            }
            let notes = catalog_metadata::route_notes(&candidates, &selected);
            let mut metadata = aggregate_metadata(&id, candidates);
            metadata.route_names = notes;
            effective.unwrap_or_default().apply(&mut metadata);
            LocalModelEntry {
                compatibility: compatibility.unwrap_or_default(),
                metadata,
                id,
                capabilities,
            }
        })
        .collect()
}

pub(super) fn openai_model_object(model: &LocalModelEntry) -> Value {
    let mut object = json!({
        "id": model.id,
        "object": "model",
        "created": 0,
        "owned_by": "sumpter",
        "sumpter_compatibility": model.compatibility,
        "capabilities": model.capabilities.iter().map(|capability| capability.as_str()).collect::<Vec<_>>(),
    });
    let m = &model.metadata;
    if let Some(total) = m.total_context {
        object["context_length"] = json!(total);
    }
    if let Some(input) = m.max_input_tokens {
        object["max_input_tokens"] = json!(input);
    }
    for (key, wire, value) in [
        ("contextWindow", "context_window", json!(m.context_window)),
        (
            "maxContextWindow",
            "max_context_window",
            json!(m.max_context_window),
        ),
        (
            "maxOutputTokens",
            "max_output_tokens",
            json!(m.max_output_tokens),
        ),
        (
            "reasoningLevels",
            "reasoning_levels",
            json!(m.reasoning_levels),
        ),
        (
            "defaultReasoningLevel",
            "default_reasoning_level",
            json!(m.default_reasoning_level),
        ),
        (
            "inputModalities",
            "input_modalities",
            json!(m.input_modalities),
        ),
        (
            "outputModalities",
            "output_modalities",
            json!(m.output_modalities),
        ),
    ] {
        if m.known.contains(key) {
            object[wire] = value;
        }
    }
    object
}

pub(super) fn is_media_only_conversation_model(model: &str) -> bool {
    let capabilities = sumpter_core::capability::inferred_capabilities(model);
    let media = capabilities.iter().any(|capability| {
        matches!(
            capability,
            sumpter_core::capability::ModelCapability::Image
                | sumpter_core::capability::ModelCapability::Audio
                | sumpter_core::capability::ModelCapability::Video
        )
    });
    media && !capabilities.contains(&sumpter_core::capability::ModelCapability::Text)
}

pub(super) fn is_codex_chat_model(
    capabilities: &[sumpter_core::capability::ModelCapability],
) -> bool {
    capabilities.contains(&sumpter_core::capability::ModelCapability::Text)
        && !capabilities.iter().any(|capability| {
            matches!(
                capability,
                sumpter_core::capability::ModelCapability::Image
                    | sumpter_core::capability::ModelCapability::Audio
                    | sumpter_core::capability::ModelCapability::Video
                    | sumpter_core::capability::ModelCapability::Live
            )
        })
}

pub(super) fn grok_model_object(model: &LocalModelEntry) -> Value {
    json!({
        "id": model.id,
        "model": model.id,
        "name": model.id,
        "capabilities": model.capabilities.iter().map(|capability| capability.as_str()).collect::<Vec<_>>(),
        "api_backend": if is_codex_chat_model(&model.capabilities) {
            "responses"
        } else {
            "chat"
        },
    })
}

pub(super) fn anthropic_model_object(model: &LocalModelEntry) -> Value {
    json!({
        "id": model.id,
        "type": "model",
        "display_name": model.id,
        "capabilities": model.capabilities.iter().map(|capability| capability.as_str()).collect::<Vec<_>>(),
    })
}

fn gemini_model_object(model: &LocalModelEntry) -> Value {
    let mut object = json!({
        "name": format!("models/{}", model.id),
        "baseModelId": model.id,
        "displayName": model.id,
        "supportedGenerationMethods": ["generateContent", "streamGenerateContent"],
    });
    if let Some(input) = model.metadata.max_input_tokens {
        object["inputTokenLimit"] = json!(input);
    } else if model.metadata.known.contains("contextWindow") {
        object["inputTokenLimit"] = json!(model.metadata.context_window);
    }
    if model.metadata.known.contains("maxOutputTokens") {
        object["outputTokenLimit"] = json!(model.metadata.max_output_tokens);
    }
    object
}

#[cfg(test)]
pub(super) fn local_models_json(
    config: &AppConfig,
    path: &str,
    query: Option<&str>,
    headers: &[(String, String)],
) -> Result<Value, StatusCode> {
    local_models_json_with_capabilities(config, path, query, headers, &Default::default())
}

pub(super) fn local_models_json_with_capabilities(
    config: &AppConfig,
    path: &str,
    query: Option<&str>,
    headers: &[(String, String)],
    ledger: &crate::model_catalog::EndpointCapabilities,
) -> Result<Value, StatusCode> {
    let requested_capability = query
        .and_then(|query| decoded_query_value(query, "capability"))
        .and_then(|value| match value.to_ascii_lowercase().as_str() {
            "text" => Some(sumpter_core::capability::ModelCapability::Text),
            "image" => Some(sumpter_core::capability::ModelCapability::Image),
            "audio" => Some(sumpter_core::capability::ModelCapability::Audio),
            "video" => Some(sumpter_core::capability::ModelCapability::Video),
            "live" | "realtime" => Some(sumpter_core::capability::ModelCapability::Live),
            "files" => Some(sumpter_core::capability::ModelCapability::Files),
            _ => None,
        });
    let requested_id = local_model_id_from_path(path);
    let gemini = is_gemini_models_tree(path);
    let user_agent = header_value(headers, "user-agent").unwrap_or("");
    let grok_shell = user_agent.to_ascii_lowercase().contains("grok-shell");
    let claude_cli = user_agent.starts_with("claude-cli/")
        || header_value(headers, "anthropic-version").is_some();
    use sumpter_core::config::ProviderProtocol;
    let source = if gemini {
        ProviderProtocol::Gemini
    } else if claude_cli {
        ProviderProtocol::Anthropic
    } else {
        ProviderProtocol::OpenAIResponses
    };
    let mut models = collect_local_models(
        config,
        requested_capability,
        requested_id.as_deref(),
        ledger,
        source,
        false,
    );
    if gemini {
        models.retain(|model| {
            model
                .capabilities
                .contains(&sumpter_core::capability::ModelCapability::Text)
                && !model.id.starts_with("models/")
                && crate::request_build::valid_gemini_model(&model.id)
        });
    }
    if let Some(id) = requested_id {
        let Some(model) = models.iter().find(|model| model.id == id) else {
            return Err(StatusCode::NOT_FOUND);
        };
        return Ok(if gemini {
            gemini_model_object(model)
        } else if grok_shell {
            grok_model_object(model)
        } else if claude_cli {
            anthropic_model_object(model)
        } else {
            openai_model_object(model)
        });
    }
    if gemini {
        return Ok(json!({"models": models.iter().map(gemini_model_object).collect::<Vec<_>>()}));
    }
    if let Some(client_version) =
        query.and_then(|query| decoded_query_value(query, "client_version"))
    {
        let payload = codex_client_catalog::codex_models_payload(&models, &client_version);
        let bytes = serde_json::to_vec(&payload).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if bytes.len() > crate::model_catalog::MAX_CODEX_CATALOG_BYTES {
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
        return Ok(payload);
    }
    if grok_shell {
        return Ok(json!({
            "object": "list",
            "data": models.iter().map(grok_model_object).collect::<Vec<_>>(),
        }));
    }
    if claude_cli {
        let data = models
            .iter()
            .map(anthropic_model_object)
            .collect::<Vec<_>>();
        let first_id = data.first().and_then(|value| value["id"].as_str());
        let last_id = data.last().and_then(|value| value["id"].as_str());
        return Ok(json!({
            "data": data,
            "has_more": false,
            "first_id": first_id,
            "last_id": last_id,
        }));
    }
    Ok(json!({
        "object": "list",
        "data": models.iter().map(openai_model_object).collect::<Vec<_>>(),
    }))
}

pub(super) fn local_models_response(
    config: &AppConfig,
    path: &str,
    query: Option<&str>,
    headers: &[(String, String)],
    ledger: &crate::model_catalog::EndpointCapabilities,
) -> Response {
    match local_models_json_with_capabilities(config, path, query, headers, ledger) {
        Ok(body) => json_response(StatusCode::OK, &body),
        Err(StatusCode::NOT_FOUND) => {
            error_response(StatusCode::NOT_FOUND, &[("error", "model_not_found")])
        }
        Err(status) => error_response(status, &[("error", "model_not_found")]),
    }
}
