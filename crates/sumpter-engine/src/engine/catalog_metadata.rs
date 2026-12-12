use super::codex_client_catalog::{self, CodexClientTemplates};
use crate::{
    catalog_reference::{self, Models, Reference},
    model_catalog::{
        EndpointCapabilities, MetadataSource, ModelMetadataIndex, ProviderModelMetadata,
        RouteCapabilities, complete_metadata, endpoint_fingerprint, provider_metadata_snapshot,
    },
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use sumpter_core::config::{Endpoint, ModelMapping, ModelParameters};

pub(super) struct Resolver<'a> {
    registry: ModelMetadataIndex,
    specs: std::sync::Arc<Models>,
    templates: &'a CodexClientTemplates,
    ledger: &'a EndpointCapabilities,
}
#[derive(Default)]
pub(super) struct Resolved {
    pub metadata: ProviderModelMetadata,
    sources: BTreeMap<&'static str, &'static str>,
}
impl Resolved {
    fn apply_spec(
        &mut self,
        spec: &Reference,
        route: Option<&RouteCapabilities>,
        template: Option<&ProviderModelMetadata>,
    ) {
        let reported = route.map(|r| &r.parameters);
        self.metadata.total_context = spec.total_context;
        self.metadata.max_input_tokens = spec.max_input_tokens;
        if spec.total_context.is_some() {
            self.sources.insert("totalContext", "models.dev");
        }
        if spec.max_input_tokens.is_some() {
            self.sources.insert("maxInputTokens", "models.dev");
        }
        let mut p = spec.parameters.clone();
        if reported.is_some_and(|r| r.max_output_tokens.is_some()) {
            p.max_output_tokens = None;
        }
        // No template: prefer the deployment's own window, then the public
        // input budget, and only then its total context as a compatibility cap.
        if template.is_none()
            && reported.is_none_or(|r| r.context_window.is_none())
            && route.is_none_or(|r| r.input_limit.is_none())
        {
            p.context_window = spec.max_input_tokens.or(spec.total_context);
            p.max_context_window = reported
                .and_then(|r| r.max_context_window)
                .or(p.context_window);
        }
        let declared = reported.and_then(|r| r.reasoning_levels.as_deref());
        let denied = declared.is_some_and(|l| l.is_empty() || l == ["none"]);
        if denied {
            p.reasoning_levels = None;
        } else if spec.reasoning != Some(false)
            && let Some(levels) = &mut p.reasoning_levels
        {
            for level in template
                .and_then(|t| t.reasoning_levels.as_ref())
                .into_iter()
                .flatten()
            {
                if levels.len() < 32 && !levels.contains(level) {
                    levels.push(level.clone());
                }
            }
        }
        let combined =
            p.reasoning_levels.is_some() && template.is_some() && spec.reasoning != Some(false);
        self.overlay(&p, "models.dev");
        if combined {
            self.sources
                .insert("reasoningLevels", "models.dev + Codex 模板");
            if let Some(default) = template.and_then(|t| t.default_reasoning_level.clone()) {
                self.metadata.default_reasoning_level = Some(default);
                self.sources.insert("defaultReasoningLevel", "Codex 模板");
            }
        }
        if !denied
            && spec.reasoning != Some(false)
            && spec.parameters.reasoning_levels.is_none()
            && let Some(t) = template
            && t.reasoning_levels.is_some()
        {
            self.overlay(
                &ModelParameters {
                    reasoning_levels: t.reasoning_levels.clone(),
                    default_reasoning_level: t.default_reasoning_level.clone(),
                    ..Default::default()
                },
                "Codex 模板",
            );
        }
        if let Some(r) = reported {
            for (key, values, allowed) in [
                (
                    "inputModalities",
                    &mut self.metadata.input_modalities,
                    &r.input_modalities,
                ),
                (
                    "outputModalities",
                    &mut self.metadata.output_modalities,
                    &r.output_modalities,
                ),
            ] {
                if let (Some(values), Some(allowed)) = (values, allowed) {
                    let before = values.len();
                    values.retain(|v| allowed.contains(v));
                    if values.len() != before {
                        self.sources.insert(key, "models.dev + 上游限制");
                    }
                }
            }
        }
    }

    fn overlay(&mut self, p: &ModelParameters, source: &'static str) {
        let m = &mut self.metadata;
        macro_rules! field {
            ($field:ident,$key:literal) => {
                if let Some(value) = &p.$field {
                    if m.$field.as_ref().is_some_and(|previous| previous != value) {
                        m.conflicts.push($key.into());
                    }
                    self.sources.insert($key, source);
                    m.$field = Some(value.clone());
                }
            };
        }
        field!(context_window, "contextWindow");
        field!(max_context_window, "maxContextWindow");
        field!(max_output_tokens, "maxOutputTokens");
        field!(reasoning_levels, "reasoningLevels");
        field!(default_reasoning_level, "defaultReasoningLevel");
        field!(input_modalities, "inputModalities");
        field!(output_modalities, "outputModalities");
        // A route-specific window without an extended limit must not inherit a larger public maximum.
        if p.context_window.is_some()
            && p.max_context_window.is_none()
            && matches!(source, "上游" | "手动限制" | "强制覆盖")
        {
            m.max_context_window = p.context_window;
            self.sources.insert("maxContextWindow", source);
        }
    }
}
impl<'a> Resolver<'a> {
    pub(super) fn new(
        templates: &'a CodexClientTemplates,
        ledger: &'a EndpointCapabilities,
    ) -> Self {
        Self {
            registry: provider_metadata_snapshot(),
            specs: catalog_reference::snapshot(),
            templates,
            ledger,
        }
    }
    fn lookup_id(&self, id: &str) -> String {
        let raw = id.trim().to_ascii_lowercase();
        let known = |s: &str| {
            self.registry.lookup(s).is_some()
                || self.templates.lookup(s).is_some()
                || self.specs.contains_key(s)
        };
        if self.registry.models.contains_key(&raw) || self.specs.contains_key(&raw) {
            return raw;
        }
        let base = raw
            .strip_prefix("auto/")
            .or_else(|| raw.strip_prefix("models/"))
            .unwrap_or(&raw);
        if let Some((prefix, name)) = base.split_once('/')
            && matches!(
                prefix,
                "codex" | "openai" | "google" | "anthropic" | "alibaba" | "deepseek" | "xai"
            )
            && self.specs.contains_key(name)
        {
            return name.to_owned();
        }
        if known(base) {
            return base.into();
        }
        // Only strip a known Gemini effort variant when its exact base exists.
        if base.starts_with("gemini-")
            && let Some((model, level)) = base.rsplit_once('-')
            && matches!(
                level,
                "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
            )
            && known(model)
        {
            return model.into();
        }
        raw
    }
    pub(super) fn apply_speeds(
        &self,
        mapping: &ModelMapping,
        upstream: &str,
        caps: &mut RouteCapabilities,
    ) {
        let id = self.lookup_id(mapping.metadata_model.as_deref().unwrap_or(upstream));
        let Some(spec) = self.specs.get(&id) else {
            return;
        };
        if spec.service_tiers.is_empty()
            || caps.service_tiers.as_ref().is_some_and(Vec::is_empty)
            || caps.client.speeds.as_ref().is_some_and(Vec::is_empty)
        {
            return;
        }
        // Fast/Ultrafast come from the public specification; custom tier IDs
        // remain route-owned. Never select a paid tier or copy a vendor body.
        let mut tiers = spec.service_tiers.clone();
        for id in caps.service_tiers.iter().flatten() {
            if !matches!(id.as_str(), "priority" | "ultrafast") && !tiers.contains(id) {
                tiers.push(id.clone());
            }
        }
        let mut speeds = spec
            .service_tiers
            .iter()
            .map(|s| {
                if s == "priority" {
                    "fast".into()
                } else {
                    s.clone()
                }
            })
            .collect::<Vec<String>>();
        for alias in caps
            .client
            .aliases(caps.service_tiers.as_deref().unwrap_or_default())
        {
            if !matches!(alias.as_str(), "fast" | "ultrafast") && !speeds.contains(&alias) {
                speeds.push(alias);
            }
        }
        caps.service_tiers = Some(tiers);
        caps.client.speeds = Some(speeds);
    }

    pub(super) fn claims(
        &self,
        endpoint: &Endpoint,
    ) -> Option<&BTreeMap<String, RouteCapabilities>> {
        self.ledger
            .get(&endpoint.id)
            .filter(|(fp, _)| *fp == endpoint_fingerprint(endpoint))
            .map(|(_, claims)| claims)
    }
    pub(super) fn resolve(
        &self,
        endpoint: &Endpoint,
        mapping: &ModelMapping,
        upstream: &str,
    ) -> Resolved {
        let id = self.lookup_id(mapping.metadata_model.as_deref().unwrap_or(upstream));
        let mut result = Resolved::default();
        let registry = self.registry.lookup(&id);
        let mut base = registry.cloned().unwrap_or_else(|| ProviderModelMetadata {
            id: id.clone(),
            canonical_id: id.clone(),
            source: MetadataSource::Fallback,
            ..Default::default()
        });
        let spec = self.specs.get(&id);
        let route = self
            .claims(endpoint)
            .and_then(|claims| claims.get(upstream));
        let template = self
            .templates
            .lookup(&id)
            .or_else(|| self.templates.lookup(&base.canonical_id))
            .and_then(|v| crate::model_catalog::parse_provider_model("codex", v));
        if base.display_name.is_none() {
            base.display_name = spec.and_then(|r| r.name.clone());
        }
        let mut base = self.templates.resolve_sparse(&id, base);
        // Record sources for fallback fields first. Do not use models.dev total
        // context or max input as a substitute for a Codex template window.
        if let Some(registry) = registry {
            result.overlay(&registry.parameters(), "公共目录");
        }
        if let Some(t) = &template {
            result.overlay(&t.parameters(), "Codex 模板");
        }
        base.conflicts.append(&mut result.metadata.conflicts);
        result.metadata = base;
        if let Some(route) = route {
            result.overlay(&route.parameters, "上游");
            if template.is_none()
                && route.parameters.context_window.is_none()
                && let Some(input) = route.input_limit
            {
                result.overlay(
                    &ModelParameters {
                        context_window: Some(input),
                        max_context_window: route.parameters.max_context_window.or(Some(input)),
                        ..Default::default()
                    },
                    "上游输入上限",
                );
            }
            let m = &mut result.metadata;
            m.source = MetadataSource::EndpointCatalog;
            if let Some(name) = &route.display_name {
                m.display_name = Some(name.clone());
            }
            if let Some(description) = &route.description {
                m.description = Some(description.clone());
            }
        }
        if let Some(spec) = spec {
            result.apply_spec(spec, route, template.as_ref());
        }
        if let Some(t) = &template {
            // max_input_tokens and inputTokenLimit from sibling protocols are
            // not Codex defaults. Only a real upper bound can cap the template.
            let deployment_max = route.and_then(|r| {
                r.parameters.max_context_window.or({
                    // A generic custom deployment may report a hard context_length
                    // without a separate extended cap. CPA's default is not one.
                    if r.cpa_filtered_efforts {
                        None
                    } else {
                        r.parameters.context_window
                    }
                })
            });
            let mut max = t.max_context_window;
            if let Some(limit) = deployment_max {
                max = Some(max.unwrap_or(limit).min(limit));
            }
            result.overlay(
                &ModelParameters {
                    context_window: t.context_window.map(|n| n.min(max.unwrap_or(n))),
                    max_context_window: max,
                    ..Default::default()
                },
                "Codex 模板",
            );
            if max != t.max_context_window {
                result.sources.insert("maxContextWindow", "上游上限");
            }
            if result.metadata.context_window != t.context_window {
                result.sources.insert("contextWindow", "上游上限");
            }
        }
        // Older CPA builds filter the last known Codex effort. Keep this
        // compatibility case even when the public feed is unavailable.
        if let (Some(route), Some(t)) = (route, template.as_ref())
            && route.cpa_filtered_efforts
            && matches!(
                endpoint.protocol,
                sumpter_core::config::EndpointProtocolMode::Auto
                    | sumpter_core::config::EndpointProtocolMode::OpenAIResponses
            )
            && t.canonical_id.eq_ignore_ascii_case(upstream)
            && let Some((last, rest)) = t
                .reasoning_levels
                .as_deref()
                .and_then(|levels| levels.split_last())
            && last == "persistent"
            && rest.last().is_some_and(|s| s == "ultra")
            && route.parameters.reasoning_levels.as_deref() == Some(rest)
            && let Some(levels) = &mut result.metadata.reasoning_levels
            && !levels.contains(last)
            && levels.len() < 32
        {
            levels.push(last.clone());
            result
                .sources
                .insert("reasoningLevels", "上游 + Codex 推断");
        }
        if let Some(p) = &mapping.metadata_overrides {
            let mut manual = p.clone();
            if let Some(levels) = &mut manual.reasoning_levels {
                for level in levels {
                    level.make_ascii_lowercase();
                }
            }
            if let Some(level) = &mut manual.default_reasoning_level {
                level.make_ascii_lowercase();
            }
            if !p.force
                && let Some(route) = route
            {
                let mut limits = route.parameters.clone();
                if template.is_some() {
                    limits.context_window = result.metadata.max_context_window;
                    limits.max_context_window = result.metadata.max_context_window;
                }
                if template.is_none() && limits.context_window.is_none() {
                    limits.context_window = route.input_limit;
                }
                let max = limits.max_context_window.or(limits.context_window);
                for (field, requested, limit) in [
                    (
                        "contextWindow",
                        &mut manual.context_window,
                        limits.context_window.or(max),
                    ),
                    ("maxContextWindow", &mut manual.max_context_window, max),
                    (
                        "maxOutputTokens",
                        &mut manual.max_output_tokens,
                        limits.max_output_tokens,
                    ),
                ] {
                    if let (Some(value), Some(limit)) = (*requested, limit)
                        && value > limit
                    {
                        *requested = None;
                        result
                            .metadata
                            .conflicts
                            .push(format!("{field} 超过上游限制，未应用"));
                    }
                }
                for (field, requested, allowed) in [
                    (
                        "reasoningLevels",
                        &mut manual.reasoning_levels,
                        &limits.reasoning_levels,
                    ),
                    (
                        "inputModalities",
                        &mut manual.input_modalities,
                        &limits.input_modalities,
                    ),
                    (
                        "outputModalities",
                        &mut manual.output_modalities,
                        &limits.output_modalities,
                    ),
                ] {
                    if let (Some(values), Some(allowed)) = (requested.as_mut(), allowed) {
                        let before = values.len();
                        values.retain(|s| allowed.contains(s));
                        if values.len() != before {
                            result
                                .metadata
                                .conflicts
                                .push(format!("{field} 已按上游限制收窄"));
                        }
                        if values.is_empty() {
                            *requested = None;
                        }
                    }
                }
            }
            result.overlay(
                &manual,
                if p.force {
                    "强制覆盖"
                } else {
                    "手动限制"
                },
            );
        }
        let m = &mut result.metadata;
        if let Some(levels) = &mut m.reasoning_levels {
            levels.retain(|s| sumpter_core::model_name::valid_token(s, 32));
            if !m
                .default_reasoning_level
                .as_ref()
                .is_some_and(|s| levels.contains(s))
            {
                m.default_reasoning_level = levels.first().cloned();
                if levels.is_empty() {
                    result.sources.remove("defaultReasoningLevel");
                } else {
                    result.sources.insert("defaultReasoningLevel", "按档位推导");
                }
            }
        } else {
            m.default_reasoning_level = None;
            result.sources.remove("defaultReasoningLevel");
        }
        if m.max_context_window.is_none()
            && let Some(&source) = result.sources.get("contextWindow")
        {
            result.sources.insert("maxContextWindow", source);
        }
        if m.context_window
            .zip(m.max_context_window)
            .is_some_and(|(ctx, max)| ctx > max)
        {
            result.sources.insert("contextWindow", "按上限收窄");
        }
        m.known.extend(result.sources.keys().copied());
        m.conflicts.sort();
        m.conflicts.dedup();
        let display_id = if mapping.client_pattern.contains('*') {
            upstream
        } else {
            &mapping.client_pattern
        };
        result.metadata = complete_metadata(display_id, std::mem::take(m));
        result
    }
}

/// Explain actual fallback restrictions without exposing endpoint names in /v1/models.
pub(super) fn route_notes(
    rows: &[ProviderModelMetadata],
    selected: &[(String, bool, Option<Vec<String>>)],
) -> Vec<String> {
    if selected.is_empty()
        || rows.len() < 2 && !selected.iter().any(|(_, translated, _)| *translated)
    {
        return Vec::new();
    }
    let mut notes = Vec::new();
    for (i, (row, (name, translated, tiers))) in rows.iter().zip(selected).enumerate() {
        let mut reasons = Vec::new();
        if *translated {
            reasons.push("跨协议，不能声明原生速度和专用档位".to_owned());
        }
        macro_rules! limit {
            ($field:ident, $key:literal, $label:literal) => {
                if rows.iter().any(|other| other.$field > row.$field) {
                    let reason = if row.known.contains($key) {
                        ""
                    } else {
                        "（兼容默认）"
                    };
                    reasons.push(format!(
                        "{} {}{}",
                        $label,
                        row.$field.unwrap_or_default(),
                        reason
                    ));
                }
            };
        }
        limit!(context_window, "contextWindow", "上下文");
        limit!(max_context_window, "maxContextWindow", "最大上下文");
        limit!(max_output_tokens, "maxOutputTokens", "最大输出");
        macro_rules! restricted {
            ($field:ident, $label:literal) => {
                let values = row.$field.as_deref().unwrap_or_default();
                if rows
                    .iter()
                    .any(|other| other.$field.iter().flatten().any(|v| !values.contains(v)))
                {
                    let text = if values.is_empty() {
                        "无共同项".into()
                    } else {
                        values.join(",")
                    };
                    reasons.push(format!("{} {}", $label, text));
                }
            };
        }
        restricted!(reasoning_levels, "推理档位");
        restricted!(input_modalities, "输入模态");
        restricted!(output_modalities, "输出模态");
        if !translated
            && selected.iter().enumerate().any(|(j, (_, _, other))| {
                i != j
                    && other
                        .as_deref()
                        .unwrap_or_default()
                        .iter()
                        .any(|id| !tiers.as_deref().unwrap_or_default().contains(id))
            })
        {
            reasons.push(if tiers.is_none() {
                "速度未知".into()
            } else {
                "速度档位受限".into()
            });
        }
        if !reasons.is_empty() {
            notes.push(format!("{name}：{}", reasons.join("；")));
        }
    }
    notes
}

impl crate::Engine {
    pub fn catalog_details(&self) -> Value {
        let config = self.config();
        let ledger = self.inner.endpoint_capabilities.read().unwrap();
        let effective = super::collect_local_models(
            &config,
            None,
            None,
            &ledger,
            sumpter_core::config::ProviderProtocol::OpenAIResponses,
            true,
        )
        .into_iter()
        .map(|row| (row.id, row.metadata))
        .collect::<BTreeMap<_, _>>();
        let templates = codex_client_catalog::templates().read().unwrap();
        let resolver = Resolver::new(&templates, &ledger);
        let mut details = Vec::new();
        for endpoint in &config.endpoints {
            let catalog = endpoint.catalog.as_ref();
            for mapping in &endpoint.mappings {
                let upstream = mapping.upstream_model_for(&mapping.client_pattern);
                let resolved = resolver.resolve(endpoint, mapping, &upstream);
                let id = &resolved.metadata.canonical_id;
                let spec_id =
                    resolver.lookup_id(mapping.metadata_model.as_deref().unwrap_or(&upstream));
                let reference = resolver
                    .specs
                    .get(&spec_id)
                    .map(|r| json!({"source":"models.dev","spec":r}));
                let claims = resolver.claims(endpoint);
                let status = if !endpoint.enabled {
                    "未启用"
                } else if catalog.is_some_and(|c| !c.error.is_empty()) {
                    if claims.is_some() {
                        "历史缓存"
                    } else {
                        "获取失败"
                    }
                } else if upstream.contains('*') {
                    "通配映射"
                } else if endpoint.enabled
                    && self
                        .inner
                        .catalog_attempted_at
                        .read()
                        .unwrap()
                        .get(&endpoint.id)
                        .is_none()
                    && claims.is_some()
                {
                    "历史缓存"
                } else if let Some(claims) = claims {
                    if claims.contains_key(&upstream) {
                        "上游已列出"
                    } else {
                        "上游未列出"
                    }
                } else if catalog.is_some_and(|c| !c.models.is_empty()) {
                    "历史缓存"
                } else {
                    "待刷新"
                };
                let active = effective.get(&mapping.client_pattern);
                let reported = claims.and_then(|list| list.get(&upstream));
                details.push(json!({
                    "endpointID":endpoint.id,"clientPattern":mapping.client_pattern,"upstream":upstream,
                    "canonical":id,"status":status,"sources":resolved.sources,"parameters":resolved.metadata.parameters(),
                    "conflicts":resolved.metadata.conflicts,"reference":reference,
                    "serviceTiers":reported.and_then(|r|r.service_tiers.as_ref()),
                    "effectiveTiers":active.and_then(|m|m.service_tiers.as_ref()),
                    "effectiveParameters":active.map(|m|m.parameters()),
                    "effectiveEfforts":active.filter(|m|m.known.contains("reasoningLevels")).and_then(|m|m.reasoning_levels.as_ref()),
                    "routeNotes":active.map(|m|&m.route_names)
                }));
            }
        }
        Value::Array(details)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_catalog::{extract_route_capabilities, parse_provider_metadata};
    #[test]
    fn catalog_gemini_variant_and_explicit_denial_are_distinct_from_unknown() {
        let endpoint:Endpoint=serde_json::from_value(json!({"id":"e","enabled":true,"baseURL":"https://example.invalid","protocol":"auto","mappings":[{"clientPattern":"alias","upstreamModel":"gemini-test-flash-high"}]})).unwrap();
        let mapping = &endpoint.mappings[0];
        let templates = codex_client_catalog::templates().read().unwrap();
        let registry=parse_provider_metadata(&json!({"gemini":[{"id":"gemini-test-flash","inputTokenLimit":1048576,"outputTokenLimit":65536,"thinking":{"levels":["low","high"]}}]})).unwrap();
        let claims = extract_route_capabilities(
            &json!({"data":[{"id":"gemini-test-flash-high","reasoning":false}]}),
        );
        let ledger =
            EndpointCapabilities::from([("e".into(), (endpoint_fingerprint(&endpoint), claims))]);
        let resolver = Resolver {
            registry,
            specs: Default::default(),
            templates: &templates,
            ledger: &ledger,
        };
        let r = resolver.resolve(&endpoint, mapping, &mapping.upstream_model);
        assert_eq!(r.metadata.context_window, Some(1048576));
        assert_eq!(r.metadata.max_output_tokens, Some(65536));
        assert_eq!(r.metadata.reasoning_levels, Some(vec!["none".into()]));
        assert_eq!(r.sources["reasoningLevels"], "上游");
        assert!(!r.sources.contains_key("inputModalities"));
        assert!(r.metadata.conflicts.contains(&"reasoningLevels".into()));
    }
}
