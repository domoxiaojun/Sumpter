//! Shared Provider model catalog discovery.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures_util::StreamExt;
use reqwest::StatusCode;
use serde_json::Value;
use sumpter_core::config::{Endpoint, ModelParameters, ProviderProtocol};
use sumpter_core::config_store::ConfigDir;

use crate::Engine;
#[path = "catalog_claims.rs"]
mod claims;
use crate::engine::catalog::codex_client_catalog;
pub use claims::ClientClaims;
use sumpter_core::model_name::valid_token;

#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCatalogStatus {
    pub enabled: bool,
    pub refresh_on_startup: bool,
    pub interval_minutes: u64,
    pub running: bool,
    pub last_run_at: String,
    pub next_run_at: String,
    pub last_error: String,
    /// Results discarded because the queried endpoint changed while fetching.
    pub stale_endpoints: Vec<String>,
    pub remote_metadata: RemoteMetadataStatus,
    #[serde(skip)]
    last_registry_sync: Option<Instant>,
    #[serde(skip)]
    last_reference_sync: Option<Instant>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteMetadataStatus {
    pub enabled: bool,
    pub models_revision: u64,
    pub codex_revision: u64,
    pub source: String,
    pub updated_at: String,
    pub error: String,
}

const MODELS_PRIMARY: &str =
    "https://raw.githubusercontent.com/router-for-me/models/refs/heads/main/models.json";
const MODELS_MIRROR: &str = "https://models.router-for.me/models.json";
const CODEX_PRIMARY: &str = "https://raw.githubusercontent.com/router-for-me/models/refs/heads/main/codex_client_models.json";
const CODEX_MIRROR: &str = "https://models.router-for.me/codex_client_models.json";
const MAX_METADATA_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_CODEX_CATALOG_BYTES: usize = 1 << 20;
const MAX_METADATA_ITEMS: usize = 20_000;
const MAX_METADATA_STRING_BYTES: usize = 128 * 1024;

pub const MAX_MODEL_CATALOG_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_MODEL_CATALOG_ITEMS: usize = 5_000;
pub const MODEL_CATALOG_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderCatalogSnapshot {
    pub endpoint_id: String,
    pub endpoint_fingerprint: String,
    pub models: Vec<String>,
    pub source: String,
    pub attempted_at: String,
    pub updated_at: String,
    pub error: Option<String>,
    /// Runtime-only claims from this endpoint's discovery response.
    pub route_capabilities: BTreeMap<String, RouteCapabilities>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RouteCapabilities {
    pub parameters: ModelParameters,
    /// A protocol input budget is not a Codex default or extended window.
    #[serde(default)]
    pub input_limit: Option<u64>,
    #[serde(default)]
    pub client: ClientClaims,
    /// Only CPA's filtered Codex catalog supplied the effort list.
    #[serde(default)]
    pub cpa_filtered_efforts: bool,
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub supports_search_tool: Option<bool>,
    pub supports_web_search: Option<bool>,
    pub prefer_websockets: Option<bool>,
    pub service_tiers: Option<Vec<String>>,
}

pub(crate) type EndpointCapabilities =
    std::collections::HashMap<String, (String, BTreeMap<String, RouteCapabilities>)>;

impl RouteCapabilities {
    pub(crate) fn clear_live_claims(&mut self) {
        self.supports_search_tool = None;
        self.supports_web_search = None;
        self.service_tiers = None;
        self.client = ClientClaims::default();
        self.prefer_websockets = None;
    }
    /// A richer representation of the same discovery response may fill unknown
    /// claims, but it cannot override an explicit denial in the basic catalog.
    fn merge_parameters(&mut self, other: &Self) {
        self.display_name = self
            .display_name
            .take()
            .or_else(|| other.display_name.clone());
        self.description = self
            .description
            .take()
            .or_else(|| other.description.clone());
        self.input_limit = match (self.input_limit, other.input_limit) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let a = &mut self.parameters;
        let b = &other.parameters;
        for (left, right) in [
            (&mut a.context_window, b.context_window),
            (&mut a.max_context_window, b.max_context_window),
            (&mut a.max_output_tokens, b.max_output_tokens),
        ] {
            *left = match (*left, right) {
                (Some(x), Some(y)) => Some(x.min(y)),
                (x, y) => x.or(y),
            };
        }
        for (left, right) in [
            (&mut a.reasoning_levels, &b.reasoning_levels),
            (&mut a.input_modalities, &b.input_modalities),
            (&mut a.output_modalities, &b.output_modalities),
        ] {
            *left = match (left.take(), right) {
                (Some(x), Some(y)) => Some(intersect_strings(&x, y)),
                (x, y) => x.or_else(|| y.clone()),
            };
        }
        a.default_reasoning_level = a
            .default_reasoning_level
            .take()
            .or_else(|| b.default_reasoning_level.clone());
    }

    fn supplement(&mut self, other: &Self) {
        self.cpa_filtered_efforts = match (
            &self.parameters.reasoning_levels,
            &other.parameters.reasoning_levels,
        ) {
            (None, _) => other.cpa_filtered_efforts,
            (_, None) => self.cpa_filtered_efforts,
            _ => self.cpa_filtered_efforts && other.cpa_filtered_efforts,
        };
        self.client.merge(&other.client, false);
        self.merge_parameters(other);
        fn claim(left: Option<bool>, right: Option<bool>) -> Option<bool> {
            match (left, right) {
                (Some(left), Some(right)) => Some(left && right),
                _ => left.or(right),
            }
        }
        self.supports_search_tool = claim(self.supports_search_tool, other.supports_search_tool);
        self.supports_web_search = claim(self.supports_web_search, other.supports_web_search);
        self.prefer_websockets = claim(self.prefer_websockets, other.prefer_websockets);
        self.merge_reported_tiers(other);
    }

    fn merge_reported_tiers(&mut self, other: &Self) {
        self.service_tiers = match (&self.service_tiers, &other.service_tiers) {
            (Some(left), Some(right)) => Some(intersect_strings(left, right)),
            (left, right) => left.as_ref().or(right.as_ref()).cloned(),
        };
    }

    fn intersect_flags(&mut self, other: &Self) {
        self.supports_search_tool = Some(
            self.supports_search_tool == Some(true) && other.supports_search_tool == Some(true),
        );
        self.supports_web_search =
            Some(self.supports_web_search == Some(true) && other.supports_web_search == Some(true));
        self.prefer_websockets =
            Some(self.prefer_websockets == Some(true) && other.prefer_websockets == Some(true));
    }

    // Catalogs of one endpoint may represent the same model in several protocols.
    // A Gemini catalog can list the model without describing Responses service tiers.
    fn merge_catalog_claims(&mut self, other: &Self) {
        self.supplement(other);
    }

    pub(crate) fn intersect(&mut self, other: &Self) {
        self.client.speeds = Some(
            self.client
                .aliases(self.service_tiers.as_deref().unwrap_or_default()),
        );
        let mut rhs = other.client.clone();
        rhs.speeds = Some(rhs.aliases(other.service_tiers.as_deref().unwrap_or_default()));
        self.client.merge(&rhs, true);
        self.intersect_flags(other);
        self.service_tiers = Some(intersect_strings(
            self.service_tiers.as_deref().unwrap_or_default(),
            other.service_tiers.as_deref().unwrap_or_default(),
        ));
    }

    pub(crate) fn apply(&self, metadata: &mut ProviderModelMetadata) {
        metadata.client = self.client.clone();
        metadata.supports_search_tool = Some(self.supports_search_tool == Some(true));
        metadata.supports_web_search = Some(self.supports_web_search == Some(true));
        metadata.prefer_websockets = Some(self.prefer_websockets == Some(true));
        metadata.service_tiers = Some(self.service_tiers.clone().unwrap_or_default());
    }
}

pub(crate) fn extract_route_capabilities(value: &Value) -> BTreeMap<String, RouteCapabilities> {
    fn visit(value: &Value, output: &mut BTreeMap<String, RouteCapabilities>, depth: usize) {
        if depth > 8 || output.len() >= MAX_MODEL_CATALOG_ITEMS {
            return;
        }
        if let Some(values) = value.as_array() {
            for value in values {
                visit(value, output, depth + 1);
            }
        } else if let Some(object) = value.as_object() {
            let mut nested = false;
            for key in ["data", "models", "result", "items", "results"] {
                if let Some(value) = object.get(key) {
                    nested = true;
                    visit(value, output, depth + 1);
                }
            }
            if !nested && let Some(metadata) = parse_provider_model("endpoint", value) {
                let mut tiers = metadata.service_tiers.clone();
                let client = ClientClaims::parse(value, &mut tiers);
                let caps = RouteCapabilities {
                    client,
                    input_limit: json_positive_u64(
                        object,
                        &["max_input_tokens", "inputTokenLimit"],
                    ),
                    parameters: ModelParameters {
                        context_window: json_positive_u64(
                            object,
                            &["context_window", "context_length"],
                        ),
                        ..metadata.parameters()
                    },
                    cpa_filtered_efforts: value["cpa_capabilities"].is_object()
                        && value["supports_reasoning_effort_updates"] == true
                        && value["slug"].is_string(),
                    display_name: metadata.display_name.filter(|s| s.len() <= 256),
                    description: metadata.description.filter(|s| s.len() <= 2048),
                    supports_search_tool: metadata.supports_search_tool,
                    supports_web_search: metadata.supports_web_search,
                    prefer_websockets: metadata.prefer_websockets,
                    service_tiers: tiers,
                };
                output
                    .entry(metadata.id)
                    .and_modify(|prior| prior.merge_catalog_claims(&caps))
                    .or_insert(caps);
            }
        }
    }
    let mut result = BTreeMap::new();
    visit(value, &mut result, 0);
    result
}

/// CPA 的 Claude 目录会把非 Claude 模型编码成
/// `claude-fable-5-dd-` 加字符倒序的别名。这个别名只属于 Claude
/// 目录协议，不是一个新的上游模型；目录合并前恢复成真实 ID，避免
/// auto 探测同时收录 OpenAI 原名和 Anthropic 编码名。
pub fn canonicalize_provider_model_id(id: &str) -> String {
    const CPA_CLAUDE_ALIAS_PREFIX: &str = "claude-fable-5-dd-";
    let Some(encoded) = id.strip_prefix(CPA_CLAUDE_ALIAS_PREFIX) else {
        return id.to_string();
    };
    if encoded.is_empty() {
        return id.to_string();
    }
    let mut chars: Vec<char> = encoded.chars().collect();
    chars.reverse();
    chars.into_iter().collect()
}

fn canonicalize_route_capabilities(
    capabilities: BTreeMap<String, RouteCapabilities>,
) -> BTreeMap<String, RouteCapabilities> {
    let mut canonical = BTreeMap::new();
    for (id, claims) in capabilities {
        let id = canonicalize_provider_model_id(&id);
        canonical
            .entry(id)
            .and_modify(|prior: &mut RouteCapabilities| prior.merge_catalog_claims(&claims))
            .or_insert(claims);
    }
    canonical
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogApplyOutcome {
    Applied,
    Unchanged,
    Stale,
}

/// A non-persisted digest of the exact discovery inputs, including credentials.
/// Debug/status output must never contain the original API key.
pub fn endpoint_fingerprint(endpoint: &Endpoint) -> String {
    use sha2::{Digest, Sha256};
    let input = serde_json::json!([
        endpoint.id,
        endpoint.base_url,
        endpoint.proxy_url,
        endpoint.resolve_ip,
        endpoint.custom_headers,
        endpoint.protocol,
        endpoint.enabled,
        endpoint.api_key,
        endpoint.user_agent
    ]);
    format!("{:x}", Sha256::digest(input.to_string().as_bytes()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum MetadataSource {
    CodexTemplate,
    #[default]
    ProviderRegistry,
    EndpointCatalog,
    Fallback,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ProviderModelMetadata {
    pub(crate) id: String,
    pub(crate) canonical_id: String,
    pub(crate) aliases: BTreeSet<String>,
    pub(crate) providers: BTreeSet<String>,
    pub(crate) source: MetadataSource,
    pub(crate) display_name: Option<String>,
    pub(crate) description: Option<String>,
    // Public model limits are separate from the Codex working windows.
    pub(crate) total_context: Option<u64>,
    pub(crate) max_input_tokens: Option<u64>,
    pub(crate) context_window: Option<u64>,
    pub(crate) max_context_window: Option<u64>,
    pub(crate) max_output_tokens: Option<u64>,
    pub(crate) reasoning_levels: Option<Vec<String>>,
    pub(crate) default_reasoning_level: Option<String>,
    pub(crate) input_modalities: Option<Vec<String>>,
    pub(crate) output_modalities: Option<Vec<String>>,
    pub(crate) supports_search_tool: Option<bool>,
    pub(crate) supports_web_search: Option<bool>,
    pub(crate) prefer_websockets: Option<bool>,
    pub(crate) service_tiers: Option<Vec<String>>,
    pub(crate) conflicts: Vec<String>,
    pub(crate) client: ClientClaims,
    pub(crate) route_names: Vec<String>,
    pub(crate) known: BTreeSet<&'static str>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ModelMetadataIndex {
    pub(crate) models: BTreeMap<String, ProviderModelMetadata>,
    pub(crate) aliases: BTreeMap<String, String>,
}

impl ModelMetadataIndex {
    pub(crate) fn lookup(&self, id: &str) -> Option<&ProviderModelMetadata> {
        let key = normalize_metadata_id(id);
        let base = key.split_once('/').map(|(_, base)| base);
        if let Some(model) = self.models.get(&key) {
            return Some(model);
        }
        if let Some(canonical) = self.aliases.get(&key) {
            return self.models.get(canonical);
        }
        if let Some(model) = base.and_then(|key| self.models.get(key)) {
            return Some(model);
        }
        base.and_then(|base| self.aliases.get(base))
            .and_then(|canonical| self.models.get(canonical))
    }
}

fn metadata_index() -> &'static RwLock<ModelMetadataIndex> {
    static INDEX: OnceLock<RwLock<ModelMetadataIndex>> = OnceLock::new();
    INDEX.get_or_init(|| RwLock::new(ModelMetadataIndex::default()))
}

static METADATA_REVISION: AtomicU64 = AtomicU64::new(1);

pub(crate) fn provider_metadata_snapshot() -> ModelMetadataIndex {
    metadata_index()
        .read()
        .expect("model metadata lock poisoned")
        .clone()
}

pub(crate) fn provider_metadata_revision() -> u64 {
    METADATA_REVISION.load(Ordering::Acquire)
}

pub(crate) fn replace_provider_metadata(value: &Value) -> Result<u64, String> {
    let next = parse_provider_metadata(value)?;
    let mut current = metadata_index()
        .write()
        .map_err(|_| "模型元数据锁已损坏".to_string())?;
    if current.models == next.models {
        return Ok(provider_metadata_revision());
    }
    *current = next;
    Ok(METADATA_REVISION.fetch_add(1, Ordering::AcqRel) + 1)
}

fn normalize_metadata_id(id: &str) -> String {
    id.trim().to_ascii_lowercase()
}

fn metadata_aliases(id: &str) -> Vec<String> {
    let mut aliases = vec![normalize_metadata_id(id)];
    if let Some((_, base)) = id.split_once('/') {
        aliases.push(normalize_metadata_id(base));
    }
    aliases
}

fn valid_model_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 512 && !id.contains(char::is_control)
}
fn json_string(object: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| object.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn json_positive_u64(object: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| {
        object
            .get(*key)
            .and_then(Value::as_u64)
            .filter(|value| *value > 0 && *value <= i32::MAX as u64)
    })
}

fn token_list(value: &Value, key: &str, limit: usize) -> Option<Vec<String>> {
    let values = value.as_array()?;
    let mut seen = BTreeSet::new();
    let list = values
        .iter()
        .filter_map(|item| item.as_str().or_else(|| item.get(key)?.as_str()))
        .map(str::trim)
        .filter(|s| valid_token(s, limit))
        .map(str::to_ascii_lowercase)
        .filter(|s| seen.insert(s.clone()))
        .take(32)
        .collect::<Vec<_>>();
    (values.is_empty() || !list.is_empty()).then_some(list)
}

fn json_string_list(object: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<Vec<String>> {
    keys.iter()
        .filter_map(|k| token_list(object.get(*k)?, "id", 64))
        .reduce(|a, b| intersect_strings(&a, &b))
}

fn json_reasoning_levels(object: &serde_json::Map<String, Value>) -> Option<Vec<String>> {
    if object.get("reasoning").and_then(Value::as_bool) == Some(false) {
        return Some(vec!["none".into()]);
    }
    let mut empty = false;
    let explicit = [
        "supported_reasoning_levels",
        "reasoning_levels",
        "reasoning",
        "thinking",
    ]
    .iter()
    .filter_map(|key| object.get(*key))
    .filter_map(|v| token_list(v.get("levels").unwrap_or(v), "effort", 32))
    .filter(|l| {
        empty |= l.is_empty();
        !l.is_empty()
    })
    .reduce(|a, b| intersect_strings(&a, &b));
    explicit.or_else(|| empty.then(Vec::new))
}

pub(crate) fn parse_provider_model(provider: &str, value: &Value) -> Option<ProviderModelMetadata> {
    let object = value.as_object()?;
    let id = json_string(object, &["id", "slug", "name", "model", "model_id"])
        .filter(|s| valid_model_id(s))?;
    let modalities = |kind: &str| {
        value
            .get("modalities")
            .and_then(Value::as_object)
            .and_then(|o| json_string_list(o, &[kind]))
    };
    let metadata = ProviderModelMetadata {
        id: id.clone(),
        canonical_id: normalize_metadata_id(&id),
        aliases: metadata_aliases(&id).into_iter().collect(),
        providers: [normalize_metadata_id(provider)].into_iter().collect(),
        source: MetadataSource::ProviderRegistry,
        display_name: json_string(object, &["display_name", "displayName"]),
        description: json_string(object, &["description"]),
        total_context: None,
        max_input_tokens: None,
        context_window: json_positive_u64(
            object,
            &[
                "context_window",
                "context_length",
                "inputTokenLimit",
                "max_input_tokens",
            ],
        ),
        max_context_window: json_positive_u64(object, &["max_context_window"]),
        max_output_tokens: json_positive_u64(
            object,
            &[
                "max_completion_tokens",
                "max_output_tokens",
                "max_tokens",
                "outputTokenLimit",
            ],
        ),
        reasoning_levels: json_reasoning_levels(object),
        default_reasoning_level: json_string(object, &["default_reasoning_level"])
            .filter(|s| valid_token(s, 32))
            .map(|s| s.to_ascii_lowercase()),
        input_modalities: json_string_list(
            object,
            &["supportedInputModalities", "input_modalities"],
        )
        .or_else(|| modalities("input")),
        output_modalities: json_string_list(
            object,
            &["supportedOutputModalities", "output_modalities"],
        )
        .or_else(|| modalities("output")),
        supports_search_tool: object.get("supports_search_tool").and_then(Value::as_bool),
        supports_web_search: object
            .get("supports_web_search")
            .and_then(Value::as_bool)
            .or_else(|| {
                object
                    .get("native_capabilities")
                    .and_then(|v| v.get("web_search"))
                    .and_then(Value::as_bool)
            })
            .or_else(|| {
                value
                    .pointer("/cpa_capabilities/web_search")
                    .and_then(Value::as_bool)
            }),
        prefer_websockets: object.get("prefer_websockets").and_then(Value::as_bool),
        service_tiers: json_string_list(object, &["service_tiers"]).map(|mut list| {
            claims::normalize_tiers(&mut list);
            list
        }),
        conflicts: Vec::new(),
        client: ClientClaims::default(),
        route_names: Vec::new(),
        known: Default::default(),
    };
    Some(metadata)
}

impl ProviderModelMetadata {
    pub(crate) fn parameters(&self) -> ModelParameters {
        ModelParameters {
            force: false,
            context_window: self.context_window,
            max_context_window: self.max_context_window,
            max_output_tokens: self.max_output_tokens,
            reasoning_levels: self.reasoning_levels.clone(),
            default_reasoning_level: self.default_reasoning_level.clone(),
            input_modalities: self.input_modalities.clone(),
            output_modalities: self.output_modalities.clone(),
        }
    }
}

fn intersect_strings(left: &[String], right: &[String]) -> Vec<String> {
    left.iter()
        .filter(|value| {
            right
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(value))
        })
        .cloned()
        .collect()
}

pub(crate) fn merge_provider_metadata(
    current: &mut ProviderModelMetadata,
    next: ProviderModelMetadata,
) {
    current.known.retain(|k| next.known.contains(k));
    current.aliases.extend(next.aliases);
    current.providers.extend(next.providers);
    if next.source == MetadataSource::Fallback {
        current.source = MetadataSource::Fallback;
    }
    if current.canonical_id != next.canonical_id {
        current.canonical_id.clear();
        current.conflicts.push("canonical_id".into());
    }
    if current.display_name.is_none() {
        current.display_name = next.display_name.clone();
    } else if next.display_name.is_some() && current.display_name != next.display_name {
        current.conflicts.push("display_name".into());
    }
    if current.description.is_none() {
        current.description = next.description.clone();
    } else if next.description.is_some() && current.description != next.description {
        current.conflicts.push("description".into());
    }
    // Do not publish a reference as common if a failover route has no match.
    current.total_context = current
        .total_context
        .zip(next.total_context)
        .map(|(a, b)| a.min(b));
    current.max_input_tokens = current
        .max_input_tokens
        .zip(next.max_input_tokens)
        .map(|(a, b)| a.min(b));
    current.context_window = match (current.context_window, next.context_window) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (left, right) => left.or(right),
    };
    current.max_context_window = match (current.max_context_window, next.max_context_window) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (left, right) => left.or(right),
    };
    current.max_output_tokens = match (current.max_output_tokens, next.max_output_tokens) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (left, right) => left.or(right),
    };
    current.reasoning_levels = match (&current.reasoning_levels, next.reasoning_levels) {
        (Some(left), Some(right)) => Some(intersect_strings(left, &right)),
        (None, right) => right,
        (left, None) => left.clone(),
    };
    current.input_modalities = match (&current.input_modalities, next.input_modalities) {
        (Some(left), Some(right)) => Some(intersect_strings(left, &right)),
        (None, right) => right,
        (left, None) => left.clone(),
    };
    current.output_modalities = match (&current.output_modalities, next.output_modalities) {
        (Some(left), Some(right)) => Some(intersect_strings(left, &right)),
        (None, right) => right,
        (left, None) => left.clone(),
    };
    let (left, right) = (current.supports_search_tool, next.supports_search_tool);
    current.supports_search_tool = Some(left.unwrap_or(false) && right.unwrap_or(false));
    let (left, right) = (current.supports_web_search, next.supports_web_search);
    current.supports_web_search = Some(left.unwrap_or(false) && right.unwrap_or(false));
    let (left, right) = (current.prefer_websockets, next.prefer_websockets);
    current.prefer_websockets = Some(left.unwrap_or(false) && right.unwrap_or(false));
    current.service_tiers = match (&current.service_tiers, next.service_tiers) {
        (Some(left), Some(right)) => Some(intersect_strings(left, &right)),
        _ => Some(Vec::new()),
    };
    if let Some(levels) = &current.reasoning_levels {
        let default = current
            .default_reasoning_level
            .as_ref()
            .filter(|default| {
                levels
                    .iter()
                    .any(|level| level.eq_ignore_ascii_case(default))
            })
            .cloned()
            .or_else(|| {
                levels
                    .iter()
                    .find(|level| level.eq_ignore_ascii_case("low"))
                    .cloned()
            })
            .or_else(|| levels.first().cloned());
        current.default_reasoning_level = default;
    }
    current.conflicts.extend(next.conflicts);
}

pub(crate) fn fallback_metadata(id: &str) -> ProviderModelMetadata {
    ProviderModelMetadata {
        id: id.trim().to_string(),
        canonical_id: normalize_metadata_id(id),
        aliases: metadata_aliases(id).into_iter().collect(),
        providers: BTreeSet::new(),
        source: MetadataSource::Fallback,
        display_name: Some(id.trim().to_string()),
        description: Some(id.trim().to_string()),
        total_context: None,
        max_input_tokens: None,
        context_window: Some(128_000),
        max_context_window: Some(128_000),
        max_output_tokens: Some(16_384),
        reasoning_levels: Some(vec!["none".into()]),
        default_reasoning_level: Some("none".into()),
        input_modalities: Some(vec!["text".into()]),
        output_modalities: Some(vec!["text".into()]),
        supports_search_tool: Some(false),
        supports_web_search: Some(false),
        prefer_websockets: Some(false),
        service_tiers: Some(Vec::new()),
        conflicts: Vec::new(),
        client: ClientClaims::default(),
        route_names: Vec::new(),
        known: Default::default(),
    }
}

pub(crate) fn aggregate_metadata(
    id: &str,
    candidates: impl IntoIterator<Item = ProviderModelMetadata>,
) -> ProviderModelMetadata {
    let mut candidates = candidates.into_iter();
    let Some(mut aggregate) = candidates.next() else {
        return fallback_metadata(id);
    };
    for candidate in candidates {
        merge_provider_metadata(&mut aggregate, candidate);
    }
    aggregate.id = id.trim().to_string();
    aggregate.aliases.extend(metadata_aliases(id));
    if aggregate
        .reasoning_levels
        .as_ref()
        .is_some_and(Vec::is_empty)
    {
        aggregate.conflicts.push("reasoningLevels".into());
        aggregate.default_reasoning_level = None;
        aggregate.known.remove("defaultReasoningLevel");
    }
    if let (Some(context), Some(max_context)) =
        (aggregate.context_window, aggregate.max_context_window)
        && context > max_context
    {
        aggregate.context_window = Some(max_context);
        aggregate.conflicts.push("context_window".into());
    }
    aggregate
}

pub(crate) fn complete_metadata(
    id: &str,
    mut metadata: ProviderModelMetadata,
) -> ProviderModelMetadata {
    let defaults = fallback_metadata(id);
    if metadata.display_name.is_none() {
        metadata.display_name = defaults.display_name;
    }
    if metadata.description.is_none() {
        metadata.description = defaults.description;
    }
    if metadata.context_window.is_none() {
        metadata.context_window = Some(
            defaults
                .context_window
                .unwrap_or(128_000)
                .min(metadata.max_context_window.unwrap_or(u64::MAX)),
        );
    }
    if metadata.max_context_window.is_none() {
        metadata.max_context_window = metadata.context_window;
    }
    if let (Some(context), Some(max_context)) =
        (metadata.context_window, metadata.max_context_window)
        && context > max_context
    {
        metadata.context_window = Some(max_context);
        metadata.conflicts.push("context_window".into());
    }
    if metadata.max_output_tokens.is_none() {
        metadata.max_output_tokens = defaults.max_output_tokens;
    }
    if metadata.reasoning_levels.is_none() {
        metadata.reasoning_levels = defaults.reasoning_levels;
    }
    if metadata.default_reasoning_level.is_none() {
        metadata.default_reasoning_level = metadata
            .reasoning_levels
            .as_ref()
            .and_then(|levels| levels.first().cloned());
    }
    if metadata.input_modalities.is_none() {
        metadata.input_modalities = defaults.input_modalities;
    }
    if metadata.output_modalities.is_none() {
        metadata.output_modalities = defaults.output_modalities;
    }
    if metadata.supports_search_tool.is_none() {
        metadata.supports_search_tool = defaults.supports_search_tool;
    }
    if metadata.supports_web_search.is_none() {
        metadata.supports_web_search = defaults.supports_web_search;
    }
    if metadata.prefer_websockets.is_none() {
        metadata.prefer_websockets = defaults.prefer_websockets;
    }
    if metadata.service_tiers.is_none() {
        metadata.service_tiers = defaults.service_tiers;
    }
    metadata
}

pub(crate) fn parse_provider_metadata(value: &Value) -> Result<ModelMetadataIndex, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "models.json 顶层必须是对象".to_string())?;
    let mut index = ModelMetadataIndex::default();
    for (provider, section) in object {
        let Some(models) = section.as_array() else {
            continue;
        };
        for model in models {
            let Some(metadata) = parse_provider_model(provider, model) else {
                continue;
            };
            let key = normalize_metadata_id(&metadata.id);
            if let Some(current) = index.models.get_mut(&key) {
                merge_provider_metadata(current, metadata);
            } else {
                index.models.insert(key.clone(), metadata);
            }
        }
    }
    for (key, model) in &index.models {
        for alias in &model.aliases {
            index
                .aliases
                .entry(alias.clone())
                .and_modify(|old| {
                    if old != key {
                        old.clear();
                    }
                })
                .or_insert_with(|| key.clone());
        }
    }
    if index.models.is_empty() {
        return Err("models.json 没有可用模型".into());
    }
    Ok(index)
}

pub struct ProviderCatalogFetcher;

#[cfg(test)]
#[path = "model_catalog_cache_tests.rs"]
mod cache_tests;

#[derive(Clone)]
struct ConditionalCatalog {
    validator: (reqwest::header::HeaderName, reqwest::header::HeaderValue),
    body: Bytes,
    at: Instant,
}

fn conditional_catalogs() -> &'static std::sync::Mutex<BTreeMap<String, ConditionalCatalog>> {
    static CACHE: OnceLock<std::sync::Mutex<BTreeMap<String, ConditionalCatalog>>> =
        OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn sanitize_catalog_error(error: reqwest::Error) -> String {
    sumpter_core::config::redact_url_userinfo_in_text(&error.without_url().to_string())
}

/// Scope by transport identity as well as the exact URL and header bytes.
pub(crate) async fn send_catalog_request(
    client: &reqwest::Client,
    request: reqwest::RequestBuilder,
    scope: &str,
) -> Result<reqwest::Response, String> {
    use sha2::{Digest, Sha256};
    let mut request = request.build().map_err(sanitize_catalog_error)?;
    let mut digest = Sha256::new();
    for bytes in [scope.as_bytes(), request.url().as_str().as_bytes()] {
        digest.update(bytes.len().to_be_bytes());
        digest.update(bytes);
    }
    let mut headers = request
        .headers()
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_bytes()))
        .collect::<Vec<_>>();
    headers.sort_unstable();
    for (name, value) in headers {
        for bytes in [name.as_bytes(), value] {
            digest.update(bytes.len().to_be_bytes());
            digest.update(bytes);
        }
    }
    let key = format!("{:x}", digest.finalize());
    let cached = conditional_catalogs()
        .lock()
        .unwrap()
        .get(&key)
        .filter(|entry| entry.at.elapsed() < Duration::from_secs(25 * 3600))
        .cloned();
    if let Some(entry) = &cached {
        request
            .headers_mut()
            .insert(entry.validator.0.clone(), entry.validator.1.clone());
    }
    let response = client
        .execute(request)
        .await
        .map_err(sanitize_catalog_error)?;
    if response.status() == StatusCode::NOT_MODIFIED {
        let cached = cached.ok_or_else(|| "目录返回 304 但没有匹配的缓存".to_string())?;
        if let Some(entry) = conditional_catalogs().lock().unwrap().get_mut(&key) {
            entry.at = Instant::now();
        }
        return Ok(http::Response::builder()
            .status(200)
            .body(cached.body)
            .map_err(|e| e.to_string())?
            .into());
    }
    if response.status() != StatusCode::OK {
        return Ok(response);
    }
    use reqwest::header::{ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED};
    let validator = [(ETAG, IF_NONE_MATCH), (LAST_MODIFIED, IF_MODIFIED_SINCE)]
        .into_iter()
        .find_map(|(from, to)| {
            response
                .headers()
                .get(from)
                .filter(|v| v.as_bytes().len() <= 1024)
                .map(|v| (to, v.clone()))
        });
    let headers = response.headers().clone();
    let body = read_limited(
        response,
        if scope == "public-pricing" {
            12 * 1024 * 1024
        } else if scope == "public-metadata" {
            MAX_METADATA_BYTES
        } else {
            MAX_MODEL_CATALOG_BYTES
        },
    )
    .await?;
    if let Some(validator) = validator
        && serde_json::from_slice::<serde::de::IgnoredAny>(&body).is_ok()
    {
        let mut cache = conditional_catalogs().lock().unwrap();
        cache.retain(|_, entry| entry.at.elapsed() < Duration::from_secs(25 * 3600));
        while cache.len() >= 32
            || cache.values().map(|e| e.body.len()).sum::<usize>() + body.len() > 16 * 1024 * 1024
        {
            let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, e)| e.at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            cache.remove(&oldest);
        }
        cache.insert(
            key,
            ConditionalCatalog {
                validator,
                body: body.clone(),
                at: Instant::now(),
            },
        );
    } else {
        conditional_catalogs().lock().unwrap().remove(&key);
    }
    let mut rebuilt = http::Response::builder()
        .status(200)
        .body(body)
        .map_err(|e| e.to_string())?;
    *rebuilt.headers_mut() = headers;
    Ok(rebuilt.into())
}

type CatalogFlight = Arc<tokio::sync::Mutex<Option<(Instant, ProviderCatalogSnapshot)>>>;
fn catalog_flights() -> &'static std::sync::Mutex<BTreeMap<String, CatalogFlight>> {
    static FLIGHTS: OnceLock<std::sync::Mutex<BTreeMap<String, CatalogFlight>>> = OnceLock::new();
    FLIGHTS.get_or_init(Default::default)
}

#[derive(Clone)]
pub struct ModelCatalogScheduler {
    engine: Engine,
    status: Arc<RwLock<ModelCatalogStatus>>,
}

impl ModelCatalogScheduler {
    pub fn new(engine: Engine) -> Self {
        let status = engine.model_catalog_status_store();
        if engine.claim_catalog_hydration()
            && let Some(dir) = engine.config_dir()
        {
            crate::catalog_reference::hydrate(&dir);
            engine.hydrate_route_metadata(&dir);
            if let Ok(bytes) = dir.load_model_catalog("codex_client_models.json")
                && bytes.len() <= MAX_METADATA_BYTES
                && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
                && validate_codex_metadata(&value).is_ok()
                && let Ok(revision) = codex_client_catalog::replace_templates(&value)
                && let Ok(mut current) = status.write()
            {
                current.remote_metadata.codex_revision = revision;
                current.remote_metadata.models_revision =
                    revision_for(&dir, "models.json").unwrap_or(1);
                if current.remote_metadata.source.is_empty() {
                    current.remote_metadata.source = "cache".into();
                }
            }
            if let Ok(bytes) = dir.load_model_catalog("models.json")
                && bytes.len() <= MAX_METADATA_BYTES
                && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
                && validate_models_metadata(&value).is_ok()
                && replace_provider_metadata(&value).is_ok()
                && let Ok(mut current) = status.write()
            {
                current.remote_metadata.models_revision =
                    revision_for(&dir, "models.json").unwrap_or(1);
                if current.remote_metadata.source.is_empty() {
                    current.remote_metadata.source = "cache".into();
                }
            }
            if let Some(cached) = crate::official_pricing_sync::load_cached_official_pricing(&dir) {
                let _ = engine.runtime_sync_official_pricing(
                    sumpter_runtime::OfficialPricingSyncUpdate {
                        source: cached.source,
                        prices: cached.models,
                        sync_error: None,
                    },
                );
            }
        }
        Self { engine, status }
    }

    pub fn start(self) -> tokio::task::JoinHandle<()> {
        let task_guard = self.engine.track_background_task();
        tokio::spawn(async move {
            let _task_guard = task_guard;
            let shutdown = self.engine.shutdown_token();
            let mut notices = self.engine.subscribe();
            let mut startup = true;
            loop {
                if shutdown.is_cancelled() {
                    return;
                }
                let settings = self.engine.config().model_catalog.clone();
                let fingerprint = || {
                    self.engine
                        .config()
                        .endpoints
                        .iter()
                        .filter(|e| e.enabled)
                        .map(endpoint_fingerprint)
                        .collect::<BTreeSet<_>>()
                };
                let mut observed_endpoints = fingerprint();
                let mut observed_settings = (
                    settings.auto_refresh,
                    settings.refresh_interval_minutes,
                    settings.remote_metadata_enabled,
                );
                if startup
                    && settings.refresh_on_startup
                    && (settings.auto_refresh || settings.remote_metadata_enabled)
                {
                    tokio::select! {
                        _ = shutdown.cancelled() => return,
                        _ = self.refresh(false) => {}
                    }
                }
                startup = false;

                let sleep = tokio::time::sleep(Duration::from_secs(
                    settings.refresh_interval_minutes.saturating_mul(60),
                ));
                tokio::pin!(sleep);
                loop {
                    tokio::select! {
                        _ = shutdown.cancelled() => return,
                        _ = &mut sleep => break,
                        received = notices.recv() => {
                            let should_check = match received {
                                Ok(crate::EngineNotice::ConfigReloaded { .. })
                                | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => true,
                                Ok(_) => false,
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                            };
                            if should_check {
                                let next = self.engine.config().model_catalog.clone();
                                let current = fingerprint();
                                if next.auto_refresh && current != observed_endpoints {
                                    tokio::select! {
                                        _ = shutdown.cancelled() => return,
                                        _ = self.refresh_changed(&observed_endpoints) => {}
                                    }
                                }
                                observed_endpoints = current;
                                let next_key = (
                                    next.auto_refresh,
                                    next.refresh_interval_minutes,
                                    next.remote_metadata_enabled,
                                );
                                if next_key != observed_settings {
                                    let was_active = observed_settings.0 || observed_settings.2;
                                    let now_active = next_key.0 || next_key.2;
                                    observed_settings = next_key;
                                    if !was_active && now_active {
                                        break;
                                    }
                                    sleep.as_mut().reset(
                                        tokio::time::Instant::now()
                                            + Duration::from_secs(next.refresh_interval_minutes.saturating_mul(60)),
                                    );
                                }
                            }
                        }
                    }
                }
                if shutdown.is_cancelled() {
                    return;
                }
                let settings = self.engine.config().model_catalog.clone();
                if settings.auto_refresh || settings.remote_metadata_enabled {
                    tokio::select! {
                        _ = shutdown.cancelled() => return,
                        _ = self.refresh(false) => {}
                    }
                }
            }
        })
    }

    pub async fn status(&self) -> ModelCatalogStatus {
        self.status
            .read()
            .expect("model catalog status lock poisoned")
            .clone()
    }

    async fn refresh_changed(&self, previous: &BTreeSet<String>) {
        let changed = self
            .engine
            .config()
            .endpoints
            .iter()
            .filter(|ep| ep.enabled && !previous.contains(&endpoint_fingerprint(ep)))
            .cloned()
            .collect::<Vec<_>>();
        let mut probes = futures_util::stream::iter(changed)
            .map(|ep| async move { ProviderCatalogFetcher::fetch(&ep).await })
            .buffer_unordered(4);
        while let Some(snapshot) = probes.next().await {
            if let Err(error) = self.engine.apply_provider_catalog_snapshot(&snapshot).await {
                tracing::warn!(%error,"刷新变更入口失败");
            }
        }
    }

    pub async fn refresh_once(&self) {
        self.refresh(true).await;
    }

    async fn refresh(&self, manual: bool) {
        let config = self.engine.config();
        let (registry_due, reference_due) = {
            let mut status = self
                .status
                .write()
                .expect("model catalog status lock poisoned");
            status.running = true;
            status.last_error.clear();
            status.last_run_at = unix_timestamp();
            let due = |last: Option<Instant>, hours| {
                config.model_catalog.remote_metadata_enabled
                    && (manual
                        || last.is_none_or(|t| t.elapsed() >= Duration::from_secs(hours * 3600u64)))
            };
            (
                due(status.last_registry_sync, 3u64),
                due(status.last_reference_sync, 12u64),
            )
        };
        // Both public specifications share the pricing downloads. A manual refresh
        // bypasses the cadence, but never the remote metadata opt-out.
        let (metadata, pricing_sync) = tokio::join!(
            async {
                if registry_due {
                    Some(refresh_remote_metadata(self.engine.config_dir()).await)
                } else {
                    None
                }
            },
            async {
                if reference_due {
                    Some(self.engine.runtime_sync_official_pricing_async().await)
                } else {
                    None
                }
            }
        );
        let mut tasks =
            futures_util::stream::iter(if manual || config.model_catalog.auto_refresh {
                config
                    .endpoints
                    .iter()
                    .filter(|endpoint| endpoint.enabled)
                    .cloned()
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            })
            .map(|endpoint| async move { ProviderCatalogFetcher::fetch(&endpoint).await })
            .buffer_unordered(4);

        let mut failures = Vec::new();
        let mut stale_endpoints = Vec::new();
        while let Some(snapshot) = tasks.next().await {
            match self.engine.apply_provider_catalog_snapshot(&snapshot).await {
                Ok(CatalogApplyOutcome::Stale) => stale_endpoints.push(snapshot.endpoint_id),
                Ok(_) => {
                    if let Some(error) = snapshot.error.as_deref() {
                        failures.push(format!("{}: {error}", snapshot.endpoint_id));
                    }
                }
                Err(error) => failures.push(format!("{}: 保存失败: {error}", snapshot.endpoint_id)),
            }
        }
        let previous_metadata = self
            .status
            .read()
            .expect("model catalog status lock poisoned")
            .remote_metadata
            .clone();
        let mut status = self
            .status
            .write()
            .expect("model catalog status lock poisoned");
        status.running = false;
        match pricing_sync {
            Some(Ok(_)) => status.last_reference_sync = Some(Instant::now()),
            Some(Err(error)) => failures.push(format!("公共参数与定价：{error}")),
            None => {}
        }
        status.last_error = failures.join("；");
        status.stale_endpoints = stale_endpoints;
        let minutes = self.engine.config().model_catalog.refresh_interval_minutes;
        status.next_run_at = unix_timestamp_after(minutes.saturating_mul(60));
        if let Some(metadata) = metadata {
            if metadata.error.is_empty() {
                status.last_registry_sync = Some(Instant::now());
            }
            status.remote_metadata = metadata;
            if status.remote_metadata.models_revision != previous_metadata.models_revision {
                let _ =
                    self.engine
                        .notice_sender()
                        .send(crate::EngineNotice::ModelMetadataUpdated {
                            catalog: "models.json".into(),
                            revision: status.remote_metadata.models_revision,
                        });
            }
            if status.remote_metadata.codex_revision != previous_metadata.codex_revision {
                let _ =
                    self.engine
                        .notice_sender()
                        .send(crate::EngineNotice::ModelMetadataUpdated {
                            catalog: "codex_client_models.json".into(),
                            revision: status.remote_metadata.codex_revision,
                        });
            }
        }
    }
}

impl ModelCatalogStatus {
    pub fn for_config(config: &sumpter_core::config::AppConfig) -> Self {
        Self {
            enabled: config.model_catalog.auto_refresh,
            refresh_on_startup: config.model_catalog.refresh_on_startup,
            interval_minutes: config.model_catalog.refresh_interval_minutes,
            remote_metadata: RemoteMetadataStatus {
                enabled: config.model_catalog.remote_metadata_enabled,
                models_revision: 1,
                codex_revision: codex_client_catalog::template_revision(),
                ..RemoteMetadataStatus::default()
            },
            ..Self::default()
        }
    }
}

async fn refresh_remote_metadata(dir: Option<ConfigDir>) -> RemoteMetadataStatus {
    let mut status = RemoteMetadataStatus {
        enabled: true,
        models_revision: 1,
        codex_revision: codex_client_catalog::template_revision(),
        ..RemoteMetadataStatus::default()
    };
    let client = match reqwest::Client::builder()
        .use_rustls_tls()
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(12))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            status.error = error.to_string();
            return status;
        }
    };
    let (models, codex) = tokio::join!(
        fetch_metadata(&client, &[MODELS_PRIMARY, MODELS_MIRROR]),
        fetch_metadata(&client, &[CODEX_PRIMARY, CODEX_MIRROR])
    );
    let mut errors = Vec::new();
    if let Ok((payload, source)) = models {
        if let Err(error) = validate_models_metadata(&payload) {
            errors.push(format!("models.json: {error}"));
        } else if parse_provider_metadata(&payload)
            .is_ok_and(|new| new.models.len() * 2 < provider_metadata_snapshot().models.len())
        {
            errors.push("公共模型数量异常减少，保留上次结果".into());
        } else if let Err(error) = replace_provider_metadata(&payload) {
            errors.push(format!("models.json: {error}"));
        } else {
            status.source = source;
            status.updated_at = unix_timestamp();
            if let Some(dir) = &dir {
                if let Err(error) = persist_metadata(dir, "models.json", &payload).await {
                    errors.push(format!("models.json 缓存失败: {error}"));
                } else {
                    status.models_revision = revision_for(dir, "models.json").unwrap_or(1);
                }
            } else {
                status.models_revision = status.models_revision.max(1);
            }
        }
    } else if let Err(error) = models {
        errors.push(format!("models.json: {error}"));
    }
    if let Ok((payload, _source)) = codex {
        if let Err(error) = validate_codex_metadata(&payload) {
            errors.push(format!("codex_client_models.json: {error}"));
        } else {
            match codex_client_catalog::replace_templates(&payload) {
                Ok(revision) => {
                    status.codex_revision = revision;
                    if let Some(dir) = &dir
                        && let Err(error) =
                            persist_metadata(dir, "codex_client_models.json", &payload).await
                    {
                        errors.push(format!("Codex 模板缓存失败: {error}"));
                    }
                }
                Err(error) => errors.push(format!("codex_client_models.json: {error}")),
            }
        }
    } else if let Err(error) = codex {
        errors.push(format!("codex_client_models.json: {error}"));
    }
    status.error = errors.join("；");
    status
}

async fn fetch_metadata(
    client: &reqwest::Client,
    urls: &[&str],
) -> Result<(Value, String), String> {
    let mut errors = Vec::new();
    for url in urls {
        match send_catalog_request(client, client.get(*url), "public-metadata").await {
            Ok(response) if response.status() == StatusCode::OK => {
                match read_body(response).await {
                    Ok(body) => match serde_json::from_slice::<Value>(&body) {
                        Ok(value) => return Ok((value, (*url).to_string())),
                        Err(error) => errors.push(format!("{url}: JSON {error}")),
                    },
                    Err(error) => errors.push(format!("{url}: {error}")),
                }
            }
            Ok(response) => errors.push(format!("{url}: HTTP {}", response.status())),
            Err(error) => errors.push(format!("{url}: {error}")),
        }
    }
    Err(errors.join("；"))
}

fn validate_models_metadata(value: &Value) -> Result<(), String> {
    let object = value
        .as_object()
        .ok_or_else(|| "顶层必须是对象".to_string())?;
    if !object.keys().any(|key| {
        matches!(
            key.as_str(),
            "openai" | "anthropic" | "claude" | "gemini" | "google" | "codex" | "providers"
        )
    }) {
        return Err("缺少已知 provider section".into());
    }
    for section in object.values().filter_map(Value::as_array) {
        for model in section {
            let object = model
                .as_object()
                .ok_or_else(|| "provider section 必须包含模型对象".to_string())?;
            let id = object
                .get("id")
                .or_else(|| object.get("slug"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| "模型 ID 不能为空".to_string())?;
            for field in [
                "context_length",
                "context_window",
                "max_completion_tokens",
                "max_output_tokens",
            ] {
                if let Some(value) = object.get(field) {
                    let number = value
                        .as_u64()
                        .ok_or_else(|| format!("{id}.{field} 必须是正整数"))?;
                    if number == 0 {
                        return Err(format!("{id}.{field} 必须是正整数"));
                    }
                }
            }
        }
    }
    if object
        .values()
        .filter_map(Value::as_array)
        .map(Vec::len)
        .sum::<usize>()
        > MAX_METADATA_ITEMS
    {
        return Err("模型数量超限".into());
    }
    parse_provider_metadata(value)?;
    validate_json_strings(value, 0)?;
    Ok(())
}

fn validate_json_strings(value: &Value, count: usize) -> Result<(), String> {
    if count > 64 {
        return Err("元数据嵌套过深".into());
    }
    match value {
        Value::String(text) => {
            if text
                .bytes()
                .any(|byte| byte == 0 || (byte < 0x20 && !matches!(byte, b'\n' | b'\r' | b'\t')))
                || text.len() > MAX_METADATA_STRING_BYTES
            {
                return Err("字符串包含控制字符或长度超限".into());
            }
        }
        Value::Array(values) => {
            for value in values {
                validate_json_strings(value, count + 1)?;
            }
        }
        Value::Object(values) => {
            for value in values.values() {
                validate_json_strings(value, count + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(crate) fn validate_codex_metadata(value: &Value) -> Result<(), String> {
    let models = value
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| "models 必须是非空数组".to_string())?;
    if models.is_empty() || models.len() > MAX_METADATA_ITEMS {
        return Err("models 数量无效".into());
    }
    let mut slugs = BTreeSet::new();
    for model in models {
        let object = model
            .as_object()
            .ok_or_else(|| "Codex 模型必须是对象".to_string())?;
        let slug = object
            .get("slug")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|slug| !slug.is_empty())
            .ok_or_else(|| "Codex 模型缺少 slug".to_string())?;
        if !valid_model_id(slug) || !slugs.insert(slug.to_ascii_lowercase()) {
            return Err(format!("Codex 模型 slug 重复: {slug}"));
        }
        let context = object
            .get("context_window")
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("{slug} 缺少 context_window"))?;
        let max_context = object
            .get("max_context_window")
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("{slug} 缺少 max_context_window"))?;
        if context == 0 || max_context == 0 || context > max_context {
            return Err(format!("{slug} context_window 无效"));
        }
        let levels = object
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .filter(|levels| !levels.is_empty())
            .ok_or_else(|| format!("{slug} reasoning levels 不能为空"))?;
        if levels.len() > 32
            || levels
                .iter()
                .any(|l| !l["effort"].as_str().is_some_and(|s| valid_token(s, 32)))
        {
            return Err(format!("{slug} 推理档位格式无效"));
        }
        let default = object
            .get("default_reasoning_level")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{slug} 缺少 default_reasoning_level"))?;
        if !levels.iter().any(|level| {
            level
                .get("effort")
                .and_then(Value::as_str)
                .is_some_and(|effort| effort == default)
        }) {
            return Err(format!("{slug} default_reasoning_level 无效"));
        }
    }
    validate_json_strings(value, 0)?;
    Ok(())
}

async fn persist_metadata(dir: &ConfigDir, name: &str, value: &Value) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
    if bytes.len() > MAX_METADATA_BYTES {
        return Err("响应过大".into());
    }
    dir.save_model_catalog(name, &bytes)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn revision_for(dir: &ConfigDir, name: &str) -> Option<u64> {
    use md5::Digest;
    let bytes = std::fs::read(dir.model_catalog_path(name)).ok()?;
    let digest = md5::Md5::digest(bytes);
    Some(u64::from_be_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ]))
}

impl ProviderCatalogFetcher {
    pub async fn fetch(endpoint: &Endpoint) -> ProviderCatalogSnapshot {
        let started = Instant::now();
        let key = endpoint_fingerprint(endpoint);
        let flight = {
            let mut flights = catalog_flights().lock().unwrap();
            if flights.len() >= 64 {
                flights.retain(|_, entry| Arc::strong_count(entry) > 1);
            }
            if flights.len() >= 64 && !flights.contains_key(&key) {
                Arc::default()
            } else {
                flights.entry(key).or_default().clone()
            }
        };
        let mut cached = flight.lock().await;
        if let Some((finished, snapshot)) = &*cached
            && *finished >= started
        {
            return snapshot.clone();
        }
        let snapshot = Self::fetch_uncached(endpoint).await;
        *cached = Some((Instant::now(), snapshot.clone()));
        snapshot
    }

    async fn fetch_uncached(endpoint: &Endpoint) -> ProviderCatalogSnapshot {
        let attempted_at = unix_timestamp();
        match tokio::time::timeout(MODEL_CATALOG_TIMEOUT, fetch_inner(endpoint)).await {
            Ok(Ok((models, source, route_capabilities))) => ProviderCatalogSnapshot {
                endpoint_id: endpoint.id.clone(),
                endpoint_fingerprint: endpoint_fingerprint(endpoint),
                models,
                source,
                attempted_at: attempted_at.clone(),
                updated_at: attempted_at,
                error: None,
                route_capabilities,
            },
            Ok(Err(error)) => ProviderCatalogSnapshot {
                endpoint_id: endpoint.id.clone(),
                endpoint_fingerprint: endpoint_fingerprint(endpoint),
                models: Vec::new(),
                source: String::new(),
                attempted_at,
                updated_at: String::new(),
                error: Some(error),
                route_capabilities: BTreeMap::new(),
            },
            Err(_) => ProviderCatalogSnapshot {
                endpoint_id: endpoint.id.clone(),
                endpoint_fingerprint: endpoint_fingerprint(endpoint),
                models: Vec::new(),
                source: String::new(),
                attempted_at,
                updated_at: String::new(),
                error: Some("获取模型整体超时（12 秒）".into()),
                route_capabilities: BTreeMap::new(),
            },
        }
    }
}

async fn fetch_inner(
    endpoint: &Endpoint,
) -> Result<(Vec<String>, String, BTreeMap<String, RouteCapabilities>), String> {
    let key = endpoint.api_key.trim();
    let base = reqwest::Url::parse(endpoint.base_url.trim_end_matches('/'))
        .map_err(|_| "baseURL 无效".to_string())?;
    if !matches!(base.scheme(), "http" | "https")
        || base.host_str().is_none()
        || !base.username().is_empty()
        || base.password().is_some()
        || base.query().is_some()
        || base.fragment().is_some()
    {
        return Err("baseURL 仅支持不带凭据、query 或 fragment 的 HTTP(S) 地址".into());
    }

    let mut builder = reqwest::Client::builder()
        .use_rustls_tls()
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .tcp_nodelay(true)
        .pool_max_idle_per_host(0)
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(3));
    if !endpoint.proxy_url.trim().is_empty() {
        let proxy = reqwest::Proxy::all(endpoint.proxy_url.trim())
            .map_err(|_| "proxyURL 无效".to_string())?;
        builder = builder.proxy(proxy);
    } else {
        builder = builder.no_proxy();
    }
    if !endpoint.resolve_ip.trim().is_empty() {
        let ip = endpoint
            .resolve_ip
            .trim()
            .parse()
            .map_err(|_| format!("resolveIP 无效: {}", endpoint.resolve_ip))?;
        let host = base
            .host_str()
            .ok_or_else(|| "baseURL 缺少主机名".to_string())?;
        let port = base
            .port_or_known_default()
            .ok_or_else(|| "baseURL 缺少有效端口".to_string())?;
        builder = builder.resolve(host, std::net::SocketAddr::new(ip, port));
    }
    let client = builder.build().map_err(sanitize_catalog_error)?;
    let cache_scope = endpoint_fingerprint(endpoint);
    let probes =
        crate::request_build::model_catalog_probes(endpoint.protocol, &endpoint.user_agent);
    let deadline = Instant::now() + Duration::from_millis(11_500);
    let mut errors = Vec::new();
    let mut discovered = BTreeSet::new();
    let mut route_capabilities = BTreeMap::<String, RouteCapabilities>::new();
    let mut source = None;

    'probes: for (index, probe) in probes.iter().enumerate() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let probe_deadline = Instant::now() + remaining / (probes.len() - index) as u32;
        for auth in auth_sets(key, probe.protocol) {
            for path in model_catalog_paths_for_protocol(&base, probe.protocol) {
                let remaining = probe_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    errors.push("目录身份探测超时，继续其它身份".into());
                    continue 'probes;
                }
                let mut url = base.clone();
                url.set_path(&path);
                url.set_query(None);
                url.set_fragment(None);
                if probe.protocol == ProviderProtocol::Gemini {
                    url.query_pairs_mut().append_pair("pageSize", "1000");
                }
                let mut request = client.get(url.clone());
                request = request.headers(build_catalog_headers(
                    probe,
                    &auth,
                    &endpoint.custom_headers,
                ));
                request = request.timeout(remaining.min(Duration::from_secs(3)));
                match send_catalog_request(&client, request, &cache_scope).await {
                    Ok(response) if response.status() == StatusCode::OK => {
                        if response
                            .content_length()
                            .is_some_and(|length| length > MAX_MODEL_CATALOG_BYTES as u64)
                        {
                            errors.push(format!(
                                "{}: 响应过大(>{} KiB)",
                                url.path(),
                                MAX_MODEL_CATALOG_BYTES / 1024
                            ));
                            continue;
                        }
                        match read_body(response).await {
                            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                                Ok(value) => {
                                    let value = match read_catalog_pages(
                                        &client,
                                        &url,
                                        &auth,
                                        &endpoint.custom_headers,
                                        probe,
                                        &cache_scope,
                                        probe_deadline,
                                        value,
                                    )
                                    .await
                                    {
                                        Ok(value) => value,
                                        Err(error) => {
                                            errors.push(format!("{}: {error}", url.path()));
                                            continue;
                                        }
                                    };
                                    let models = extract_models(&value)
                                        .into_iter()
                                        .map(|id| {
                                            if probe.protocol == ProviderProtocol::Gemini {
                                                id.strip_prefix("models/")
                                                    .unwrap_or(&id)
                                                    .to_string()
                                            } else {
                                                id
                                            }
                                        })
                                        .map(|id| canonicalize_provider_model_id(&id))
                                        .collect::<BTreeSet<_>>();
                                    if !models.is_empty() {
                                        source.get_or_insert_with(|| url.to_string());
                                        let mut claims = extract_route_capabilities(&value);
                                        if probe.protocol == ProviderProtocol::Gemini {
                                            claims = claims
                                                .into_iter()
                                                .map(|(id, claim)| {
                                                    (
                                                        id.strip_prefix("models/")
                                                            .unwrap_or(&id)
                                                            .to_string(),
                                                        claim,
                                                    )
                                                })
                                                .collect();
                                        }
                                        for model in &models {
                                            claims.entry(model.clone()).or_default();
                                        }
                                        let mut claims = canonicalize_route_capabilities(claims);
                                        // CPA exposes route-level claims through this optional
                                        // catalog. It never expands the discovered/authorized IDs.
                                        if matches!(endpoint.protocol, sumpter_core::config::EndpointProtocolMode::Auto | sumpter_core::config::EndpointProtocolMode::OpenAIResponses | sumpter_core::config::EndpointProtocolMode::OpenAI) {
                                            let mut capability_url = url.clone();
                                            capability_url.set_query(Some("client_version=cpa"));
                                            let budget = probe_deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(3));
                                            let request = client
                                                .get(capability_url)
                                                .timeout(budget)
                                                .headers(build_catalog_headers(
                                                    probe,
                                                    &auth,
                                                    &endpoint.custom_headers,
                                                ));
                                            let enrichment = async {
                                                let response = send_catalog_request(&client, request, &cache_scope).await.ok()?;
                                                if response.status() != StatusCode::OK { return None; }
                                                let bytes = read_body(response).await.ok()?;
                                                serde_json::from_slice::<Value>(&bytes).ok()
                                            };
                                            if let Ok(Some(value)) = tokio::time::timeout(budget, enrichment).await {
                                                for (id, extra) in extract_route_capabilities(&value) {
                                                    let id = canonicalize_provider_model_id(&id);
                                                    if let Some(claim) = claims.get_mut(&id) { claim.supplement(&extra); }
                                                }
                                            }
                                        }
                                        discovered.extend(models);
                                        for (id, claim) in claims {
                                            route_capabilities
                                                .entry(id)
                                                .and_modify(|prior| {
                                                    prior.merge_catalog_claims(&claim)
                                                })
                                                .or_insert(claim);
                                        }
                                        continue 'probes;
                                    }
                                    errors.push(format!("{}: 响应中没有模型", url.path()));
                                }
                                Err(error) => errors.push(format!("{}: JSON {error}", url.path())),
                            },
                            Err(error) => errors.push(format!("{}: {error}", url.path())),
                        }
                    }
                    Ok(response) => {
                        errors.push(format!("{}: HTTP {}", url.path(), response.status()))
                    }
                    Err(error) => errors.push(format!("{}: {error}", url.path())),
                }
            }
        }
    }

    if let Some(source) = source {
        return Ok((
            discovered
                .into_iter()
                .take(MAX_MODEL_CATALOG_ITEMS)
                .collect(),
            source,
            route_capabilities,
        ));
    }
    errors.dedup();
    Err(errors.into_iter().take(4).collect::<Vec<_>>().join("；"))
}

async fn read_body(response: reqwest::Response) -> Result<Bytes, String> {
    read_limited(response, MAX_MODEL_CATALOG_BYTES).await
}
async fn read_limited(response: reqwest::Response, limit: usize) -> Result<Bytes, String> {
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|error| format!("读取响应失败 {}", sanitize_catalog_error(error)))?;
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(format!("响应过大(>{} KiB)", limit / 1024));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(body))
}

pub fn model_catalog_paths(base: &reqwest::Url) -> Vec<String> {
    let prefix = base.path().trim_end_matches('/');
    let mut paths = Vec::new();
    for candidate in ["/v1/models", "/models", "/v1/model/list"] {
        let path = if prefix.is_empty() {
            candidate.to_string()
        } else if prefix.ends_with("/v1") && candidate.starts_with("/v1/") {
            format!("{}{}", prefix, &candidate[3..])
        } else {
            format!("{prefix}{candidate}")
        };
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    if prefix.is_empty() {
        paths.push("/api/v1/models".into());
    }
    paths
}

pub fn model_catalog_paths_for_protocol(
    base: &reqwest::Url,
    protocol: ProviderProtocol,
) -> Vec<String> {
    if protocol == ProviderProtocol::Gemini {
        return vec![crate::request_build::gemini_resource_path(
            base.path(),
            "/v1beta/models",
        )];
    }
    model_catalog_paths(base)
}

// Page tokens are opaque values, never URLs. Keep the same endpoint, headers,
// deadline and response/item bounds for every page; never return a partial list.
fn build_catalog_headers(
    probe: &crate::request_build::ModelCatalogProbe,
    auth: &[(&'static str, String)],
    custom_headers: &std::collections::BTreeMap<String, String>,
) -> reqwest::header::HeaderMap {
    let mut map = reqwest::header::HeaderMap::new();
    for (name, value) in crate::request_build::model_catalog_probe_headers(probe) {
        if let (Ok(k), Ok(v)) = (
            reqwest::header::HeaderName::from_bytes(name.as_bytes()),
            reqwest::header::HeaderValue::from_str(&value),
        ) {
            map.insert(k, v);
        }
    }
    for (name, value) in custom_headers {
        let key = name.trim();
        let val = value.trim();
        if !sumpter_core::config::is_valid_http_header_name(key)
            || !sumpter_core::config::is_valid_http_header_value(val)
            || sumpter_core::config::is_forbidden_custom_header(key)
        {
            continue;
        }
        if let (Ok(k), Ok(v)) = (
            reqwest::header::HeaderName::from_bytes(key.as_bytes()),
            reqwest::header::HeaderValue::from_str(val),
        ) {
            map.insert(k, v);
        }
    }
    for (name, value) in auth {
        if let (Ok(k), Ok(v)) = (
            reqwest::header::HeaderName::from_bytes(name.as_bytes()),
            reqwest::header::HeaderValue::from_str(value),
        ) {
            map.insert(k, v);
        }
    }
    map
}

#[allow(clippy::too_many_arguments)]
async fn read_catalog_pages(
    client: &reqwest::Client,
    url: &reqwest::Url,
    auth: &[(&'static str, String)],
    custom_headers: &std::collections::BTreeMap<String, String>,
    probe: &crate::request_build::ModelCatalogProbe,
    cache_scope: &str,
    deadline: Instant,
    mut value: Value,
) -> Result<Value, String> {
    if probe.protocol != ProviderProtocol::Gemini {
        return Ok(value);
    }
    if value
        .get("models")
        .and_then(Value::as_array)
        .is_some_and(|models| models.len() > MAX_MODEL_CATALOG_ITEMS)
    {
        return Err("Gemini 模型目录数量超限".into());
    }
    let mut seen = BTreeSet::new();
    let mut bytes = value.to_string().len();
    loop {
        let token = match value.get("nextPageToken") {
            None | Some(Value::Null) => break,
            Some(Value::String(token)) if token.is_empty() => break,
            Some(Value::String(token)) => token.clone(),
            _ => return Err("Gemini nextPageToken 必须是字符串".into()),
        };
        if !seen.insert(token.clone()) || seen.len() > 100 {
            return Err("Gemini 模型目录分页重复或超限".into());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("Gemini 模型目录分页超时".into());
        }
        let mut next_url = url.clone();
        next_url.query_pairs_mut().append_pair("pageToken", &token);
        let request = client
            .get(next_url)
            .timeout(remaining.min(Duration::from_secs(3)))
            .headers(build_catalog_headers(probe, auth, custom_headers));
        let response = send_catalog_request(client, request, cache_scope)
            .await
            .map_err(|_| "Gemini 模型目录分页请求失败".to_string())?;
        if response.status() != StatusCode::OK {
            return Err(format!("Gemini 模型目录分页 HTTP {}", response.status()));
        }
        let body = read_body(response).await?;
        bytes = bytes.saturating_add(body.len());
        if bytes > MAX_MODEL_CATALOG_BYTES {
            return Err("Gemini 模型目录分页总响应过大".into());
        }
        let page: Value = serde_json::from_slice(&body)
            .map_err(|_| "Gemini 模型目录分页 JSON 无效".to_string())?;
        let items = page
            .get("models")
            .and_then(Value::as_array)
            .ok_or_else(|| "Gemini 模型目录分页缺少 models 数组".to_string())?;
        let models = value
            .get_mut("models")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| "Gemini 模型目录缺少 models 数组".to_string())?;
        if models.len().saturating_add(items.len()) > MAX_MODEL_CATALOG_ITEMS {
            return Err("Gemini 模型目录数量超限".into());
        }
        models.extend(items.iter().cloned());
        value["nextPageToken"] = page.get("nextPageToken").cloned().unwrap_or(Value::Null);
    }
    Ok(value)
}

fn auth_sets(key: &str, protocol: ProviderProtocol) -> Vec<Vec<(&'static str, String)>> {
    if protocol == ProviderProtocol::Gemini {
        return vec![crate::request_build::auth_headers_for_target(
            key, protocol, None,
        )];
    }
    if key.is_empty() {
        return vec![Vec::new()];
    }
    vec![
        crate::request_build::provider_auth_headers(key),
        vec![("x-api-key", key.to_string())],
        vec![("authorization", format!("Bearer {key}"))],
        vec![("authorization", format!("x-api-key {key}"))],
    ]
}

pub fn extract_models(value: &Value) -> Vec<String> {
    fn visit(value: &Value, models: &mut Vec<String>, depth: usize) {
        if depth > 8 || models.len() >= MAX_MODEL_CATALOG_ITEMS {
            return;
        }
        if let Some(model) = value.as_str() {
            let model = model.trim();
            if valid_model_id(model) {
                models.push(model.to_string());
            }
            return;
        }
        if let Some(items) = value.as_array() {
            for item in items {
                visit(item, models, depth + 1);
            }
            return;
        }
        let Some(object) = value.as_object() else {
            return;
        };
        let before = models.len();
        for key in ["data", "models", "result", "items", "results"] {
            if let Some(child) = object.get(key) {
                visit(child, models, depth + 1);
            }
        }
        if models.len() == before {
            for key in ["id", "slug", "name", "model", "model_id"] {
                if let Some(model) = object.get(key).and_then(Value::as_str) {
                    visit(&Value::String(model.to_string()), models, depth + 1);
                    break;
                }
            }
        }
        if models.len() == before
            && let Some(Value::Object(entries)) = object.get("models")
        {
            for key in entries.keys() {
                models.push(key.clone());
            }
        }
        if models.len() == before
            && !object.is_empty()
            && ["data", "models", "result", "items", "results"]
                .iter()
                .all(|key| !object.contains_key(*key))
            && object
                .values()
                .all(|value| value.is_object() || value.is_null())
        {
            models.extend(object.keys().cloned());
        }
    }

    let mut models = Vec::new();
    visit(value, &mut models, 0);
    models.retain(|s| valid_model_id(s));
    models.sort();
    models.dedup();
    models.truncate(MAX_MODEL_CATALOG_ITEMS);
    models
}

fn unix_timestamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs().to_string())
        .unwrap_or_default()
}

fn unix_timestamp_after(seconds: u64) -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs().saturating_add(seconds).to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extracts_common_catalog_shapes() {
        assert_eq!(
            extract_models(&json!({"data": [{"id": "m1"}, {"model": "m2"}]})),
            vec!["m1", "m2"]
        );
        assert_eq!(
            extract_models(&json!({"models": {"m3": {}, "m4": {}}})),
            vec!["m3", "m4"]
        );
    }

    #[test]
    fn canonicalizes_cpa_reversed_claude_aliases() {
        assert_eq!(
            canonicalize_provider_model_id("claude-fable-5-dd-los-1.6-tpg"),
            "gpt-6.1-sol"
        );
        assert_eq!(
            canonicalize_provider_model_id("claude-fable-5"),
            "claude-fable-5"
        );
    }

    #[test]
    fn preserves_custom_base_path_without_duplicate_v1() {
        let base = reqwest::Url::parse("https://example.invalid/apps/v1").unwrap();
        assert_eq!(
            model_catalog_paths(&base),
            vec!["/apps/v1/models", "/apps/v1/model/list"]
        );
    }

    #[test]
    fn provider_metadata_accepts_multiline_templates_and_normalizes_fields() {
        let value = json!({
            "codex": [{
                "id": "metadata-test-model",
                "display_name": "Metadata Test",
                "context_length": 272000,
                "max_completion_tokens": 64000,
                "thinking": {"levels": ["low", "high"]},
                "supportedInputModalities": ["text", "image"],
                "native_capabilities": {"web_search": true},
                "description": "line one\nline two"
            }]
        });
        validate_models_metadata(&value).expect("provider metadata");
        let index = parse_provider_metadata(&value).expect("index");
        let model = index
            .lookup("provider-a/metadata-test-model")
            .expect("provider alias");
        assert_eq!(model.context_window, Some(272000));
        assert_eq!(model.max_output_tokens, Some(64000));
        assert_eq!(
            model.reasoning_levels,
            Some(vec!["low".into(), "high".into()])
        );
        assert_eq!(
            model.input_modalities,
            Some(vec!["text".into(), "image".into()])
        );
        assert_eq!(model.supports_search_tool, None);
        assert_eq!(model.supports_web_search, Some(true));
    }

    #[test]
    fn sparse_metadata_fallback_keeps_context_windows_consistent() {
        for (fields, context, max_context) in [
            (
                json!({"id": "custom", "context_length": 272000}),
                272000,
                272000,
            ),
            (
                json!({"id": "custom", "max_context_window": 32000}),
                32000,
                32000,
            ),
            (
                json!({"id": "custom", "context_length": 272000, "max_context_window": 128000}),
                128000,
                128000,
            ),
            (json!({"id": "custom"}), 128000, 128000),
        ] {
            let metadata =
                complete_metadata("custom", parse_provider_model("custom", &fields).unwrap());
            assert_eq!(metadata.context_window, Some(context));
            assert_eq!(metadata.max_context_window, Some(max_context));
        }
    }

    #[test]
    fn web_search_never_implies_tool_search_and_routes_intersect_independently() {
        for fields in [
            json!({"id":"custom", "supports_web_search":true}),
            json!({"id":"custom", "native_capabilities":{"web_search":true}}),
            json!({"id":"custom", "cpa_capabilities":{"web_search":true}}),
        ] {
            let web = complete_metadata("custom", parse_provider_model("custom", &fields).unwrap());
            assert_eq!(web.supports_web_search, Some(true));
            assert_eq!(web.supports_search_tool, Some(false));
            let tool = complete_metadata(
                "custom",
                parse_provider_model(
                    "custom",
                    &json!({
                        "id":"custom", "supports_search_tool":true, "supports_web_search":false
                    }),
                )
                .unwrap(),
            );
            assert_eq!(tool.supports_search_tool, Some(true));
            assert_eq!(tool.supports_web_search, Some(false));
            for routes in [vec![web.clone(), tool.clone()], vec![tool, web]] {
                let merged = aggregate_metadata("custom", routes);
                assert_eq!(merged.supports_search_tool, Some(false));
                assert_eq!(merged.supports_web_search, Some(false));
            }
        }
    }

    #[test]
    fn aggregate_metadata_never_emits_an_invalid_context_window_pair() {
        let left = complete_metadata(
            "left",
            parse_provider_model(
                "provider-a",
                &json!({"id": "left", "context_length": 272000, "max_context_window": 872000}),
            )
            .unwrap(),
        );
        let right = complete_metadata(
            "right",
            parse_provider_model(
                "provider-b",
                &json!({"id": "right", "context_length": 128000, "max_context_window": 64000}),
            )
            .unwrap(),
        );
        let aggregate = aggregate_metadata("shared", [left, right]);
        assert_eq!(aggregate.context_window, Some(64000));
        assert_eq!(aggregate.max_context_window, Some(64000));
    }

    #[test]
    fn codex_metadata_validation_rejects_duplicate_and_invalid_models() {
        let duplicate = json!({
            "models": [
                {"slug":"gpt-5.5","context_window":1,"max_context_window":1,"supported_reasoning_levels":[{"effort":"none"}],"default_reasoning_level":"none"},
                {"slug":"gpt-5.5","context_window":1,"max_context_window":1,"supported_reasoning_levels":[{"effort":"none"}],"default_reasoning_level":"none"}
            ]
        });
        assert!(validate_codex_metadata(&duplicate).is_err());

        let invalid_context = json!({
            "models": [
                {"slug":"gpt-5.5","context_window":2,"max_context_window":1,"supported_reasoning_levels":[{"effort":"none"}],"default_reasoning_level":"none"}
            ]
        });
        assert!(validate_codex_metadata(&invalid_context).is_err());
    }
}
