//! Shared runtime statistics query, mutation, export, and SSE notice handlers.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{HeaderName, HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::response::sse::Event as SseEvent;
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{Value, json};
use sumpter_engine::engine::{Engine, EngineNotice, json_response};
use sumpter_engine::runtime_query::{
    DimensionKind, DimensionPageQuery, DimensionSort, ErrorPageQuery, EventPageQuery, ExportFormat,
    ExportPrivacy, ExportQuery, ExportScope, RuntimeFilter, RuntimeQueryError, SortOrder,
    TrendGranularity, TrendQuery, decorate_runtime_change_value, merge_range_lower_bound,
};
use sumpter_engine::runtime_store::{
    AnalyticsFilter, RuntimeModelPriceInput, RuntimePricingUpdate, RuntimeRetentionUpdate,
};

use crate::http::{
    JsonPayload, api_error, deserialize_optional_bool, deserialize_optional_f64, json_ok,
    require_json,
};

pub async fn runtime_summary(engine: &Engine) -> Response {
    json_ok(&engine.runtime_summary_value())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeEventsQuery {
    pub view: Option<String>,
    pub page: Option<usize>,
    #[serde(rename = "pageSize", alias = "page_size")]
    pub page_size: Option<usize>,
    #[serde(rename = "snapshotSeq", alias = "snapshot_seq")]
    pub snapshot_seq: Option<i64>,
    #[serde(rename = "snapshotChangeSeq", alias = "snapshot_change_seq")]
    pub snapshot_change_seq: Option<i64>,
    #[serde(rename = "historyGeneration", alias = "history_generation")]
    pub history_generation: Option<i64>,
    pub before_seq: Option<i64>,
    pub after_change_seq: Option<i64>,
    pub limit: Option<usize>,
    pub kind: Option<String>,
    #[serde(rename = "requestID", alias = "requestId")]
    pub request_id: Option<String>,
    pub outcome: Option<String>,
    #[serde(rename = "clientKind", alias = "client_kind")]
    pub client_kind: Option<String>,
    #[serde(rename = "requestKind", alias = "request_kind")]
    pub request_kind: Option<String>,
    #[serde(rename = "inboundTokenID", alias = "inbound_token_id")]
    pub inbound_token_id: Option<String>,
    #[serde(rename = "clientVariant", alias = "client_variant")]
    pub client_variant: Option<String>,
    #[serde(rename = "agentRole", alias = "agent_role")]
    pub agent_role: Option<String>,
    #[serde(rename = "agentName", alias = "agent_name")]
    pub agent_name: Option<String>,
    #[serde(
        rename = "parentThreadID",
        alias = "parent_thread_id",
        alias = "parentThreadId"
    )]
    pub parent_thread_id: Option<String>,
    #[serde(
        rename = "parentTurnID",
        alias = "parent_turn_id",
        alias = "parentTurnId"
    )]
    pub parent_turn_id: Option<String>,
    #[serde(rename = "rootTurnID", alias = "root_turn_id", alias = "rootTurnId")]
    pub root_turn_id: Option<String>,
    #[serde(rename = "requestPurpose", alias = "request_purpose")]
    pub request_purpose: Option<String>,
    #[serde(rename = "endpointID", alias = "endpoint_id")]
    pub endpoint_id: Option<String>,
    pub model: Option<String>,
    #[serde(rename = "projectID", alias = "project_id")]
    pub project_id: Option<String>,
    /// Human-readable project name filter. Keep projectID/project_id as the
    /// stable identity filter; `project` is an additive compatibility alias
    /// used by the WebUI selector.
    pub project: Option<String>,
    #[serde(rename = "sessionID", alias = "session_id")]
    pub session_id: Option<String>,
    #[serde(rename = "failureKind", alias = "failure_kind")]
    pub failure_kind: Option<String>,
    #[serde(rename = "failurePhase", alias = "failure_phase")]
    pub failure_phase: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_f64")]
    pub from: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_optional_f64")]
    pub to: Option<f64>,
}

pub async fn runtime_events(engine: &Engine, query: RuntimeEventsQuery) -> Response {
    if query.view.as_deref() == Some("page") {
        if query.before_seq.is_some() || query.after_change_seq.is_some() {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_runtime_query",
                "view=page 不能与 beforeSeq/afterChangeSeq 同时使用",
            );
        }
        let request = EventPageQuery {
            page: query.page.unwrap_or(1),
            page_size: query.page_size.unwrap_or(10),
            snapshot_seq: query.snapshot_seq,
            snapshot_change_seq: query.snapshot_change_seq,
            history_generation: query.history_generation,
            filter: runtime_filter_from_events_query(&query),
        };
        return match engine.runtime_events_page_async(&request).await {
            Ok(value) => json_ok(&value),
            Err(error) => runtime_query_error_response(error),
        };
    }
    if query.view.is_some() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_runtime_query",
            "view 只支持 page",
        );
    }
    match engine
        .runtime_events_async(
            query.before_seq,
            query.after_change_seq,
            query.limit.unwrap_or(10),
            query.kind.as_deref(),
            query.request_id.as_deref(),
            query.outcome.as_deref(),
            query.from,
            query.to,
        )
        .await
    {
        Ok(value) => json_ok(&value),
        Err(message) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "runtime_query_failed",
            &message,
        ),
    }
}

pub fn runtime_filter_from_events_query(query: &RuntimeEventsQuery) -> RuntimeFilter {
    RuntimeFilter {
        reporting_aliases: Default::default(),
        kind: query.kind.clone(),
        outcome: query.outcome.clone(),
        client_kind: query.client_kind.clone(),
        request_kind: query.request_kind.clone(),
        inbound_token_id: query.inbound_token_id.clone(),
        client_variant: query.client_variant.clone(),
        agent_role: query.agent_role.clone(),
        agent_name: query.agent_name.clone(),
        parent_thread_id: query.parent_thread_id.clone(),
        parent_turn_id: query.parent_turn_id.clone(),
        root_turn_id: query.root_turn_id.clone(),
        request_purpose: query.request_purpose.clone(),
        request_id: query.request_id.clone(),
        endpoint_id: query.endpoint_id.clone(),
        model: query.model.clone(),
        project_id: query.project_id.clone(),
        project_name: query.project.clone(),
        session_id: query.session_id.clone(),
        failure_kind: query.failure_kind.clone(),
        failure_phase: query.failure_phase.clone(),
        from: query.from,
        to: query.to,
    }
}

pub async fn runtime_event_detail(engine: &Engine, id: &str) -> Response {
    match engine.runtime_event_async(id).await {
        Ok(Some(value)) => json_ok(&value),
        Ok(None) => api_error(
            StatusCode::NOT_FOUND,
            "runtime_event_not_found",
            "运行事件不存在",
        ),
        Err(message) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "runtime_query_failed",
            &message,
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct RuntimeRequestChainQuery {
    #[serde(rename = "requestID", alias = "requestId")]
    request_id: Option<String>,
}

pub async fn runtime_request_chain(engine: &Engine, query: RuntimeRequestChainQuery) -> Response {
    let Some(request_id) = query
        .request_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "request_id_required",
            "必须提供 requestID",
        );
    };
    match engine.runtime_request_chain_async(request_id).await {
        Ok(value) => json_ok(&value),
        Err(error) => runtime_query_error_response(error),
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeFilterQuery {
    pub kind: Option<String>,
    pub outcome: Option<String>,
    pub client_kind: Option<String>,
    #[serde(rename = "requestKind", alias = "request_kind")]
    pub request_kind: Option<String>,
    #[serde(rename = "inboundTokenID", alias = "inbound_token_id")]
    pub inbound_token_id: Option<String>,
    #[serde(rename = "clientVariant", alias = "client_variant")]
    pub client_variant: Option<String>,
    #[serde(rename = "agentRole", alias = "agent_role")]
    pub agent_role: Option<String>,
    #[serde(rename = "agentName", alias = "agent_name")]
    pub agent_name: Option<String>,
    #[serde(
        rename = "parentThreadID",
        alias = "parent_thread_id",
        alias = "parentThreadId"
    )]
    pub parent_thread_id: Option<String>,
    #[serde(
        rename = "parentTurnID",
        alias = "parent_turn_id",
        alias = "parentTurnId"
    )]
    pub parent_turn_id: Option<String>,
    #[serde(rename = "rootTurnID", alias = "root_turn_id", alias = "rootTurnId")]
    pub root_turn_id: Option<String>,
    pub request_purpose: Option<String>,
    #[serde(rename = "requestID", alias = "requestId")]
    pub request_id: Option<String>,
    #[serde(rename = "endpointID", alias = "endpointId")]
    pub endpoint_id: Option<String>,
    pub model: Option<String>,
    #[serde(rename = "projectID", alias = "projectId")]
    pub project_id: Option<String>,
    /// Human-readable project name filter; projectID remains the stable ID.
    pub project: Option<String>,
    #[serde(rename = "sessionID", alias = "sessionId")]
    pub session_id: Option<String>,
    pub failure_kind: Option<String>,
    pub failure_phase: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_f64")]
    pub from: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_optional_f64")]
    pub to: Option<f64>,
}

impl From<RuntimeFilterQuery> for RuntimeFilter {
    fn from(query: RuntimeFilterQuery) -> Self {
        Self {
            reporting_aliases: Default::default(),
            kind: query.kind,
            outcome: query.outcome,
            client_kind: query.client_kind,
            request_kind: query.request_kind,
            inbound_token_id: query.inbound_token_id,
            client_variant: query.client_variant,
            agent_role: query.agent_role,
            agent_name: query.agent_name,
            parent_thread_id: query.parent_thread_id,
            parent_turn_id: query.parent_turn_id,
            root_turn_id: query.root_turn_id,
            request_purpose: query.request_purpose,
            request_id: query.request_id,
            endpoint_id: query.endpoint_id,
            model: query.model,
            project_id: query.project_id,
            project_name: query.project,
            session_id: query.session_id,
            failure_kind: query.failure_kind,
            failure_phase: query.failure_phase,
            from: query.from,
            to: query.to,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeTrendQuery {
    range: Option<String>,
    granularity: Option<String>,
    snapshot_seq: Option<i64>,
    #[serde(rename = "snapshotChangeSeq", alias = "snapshot_change_seq")]
    snapshot_change_seq: Option<i64>,
    history_generation: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_optional_bool")]
    rolling: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_optional_bool")]
    refresh: Option<bool>,
    #[serde(flatten)]
    filters: RuntimeFilterQuery,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeFacetsQuery {
    range: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_bool")]
    rolling: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_optional_bool")]
    refresh: Option<bool>,
    #[serde(flatten)]
    filters: RuntimeFilterQuery,
}

fn is_rolling_range_window(
    range: &str,
    explicit_rolling: Option<bool>,
    raw_from: Option<f64>,
    raw_to: Option<f64>,
) -> bool {
    match explicit_rolling {
        Some(false) => false,
        Some(true) => raw_to.is_none() && (raw_from.is_none() || range == "today"),
        None => raw_to.is_none() && (raw_from.is_none() || range == "today"),
    }
}

pub async fn runtime_facets(engine: &Engine, query: RuntimeFacetsQuery) -> Response {
    let now = admin_apple_timestamp();
    let range = query.range.as_deref().unwrap_or("24h");
    let range_from = match range {
        "1h" => Some(now - 3_600.0),
        "24h" => Some(now - 86_400.0),
        // The UI supplies the user's local midnight as `from`. The UTC
        // fallback keeps API callers deterministic instead of silently
        // treating an omitted boundary as "all".
        "today" => Some(utc_today_start(now)),
        "7d" => Some(now - 7.0 * 86_400.0),
        "30d" => Some(now - 30.0 * 86_400.0),
        "all" => None,
        _ => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_range",
                "range 必须是 today、1h、24h、7d、30d 或 all",
            );
        }
    };
    let rolling =
        is_rolling_range_window(range, query.rolling, query.filters.from, query.filters.to);
    let force_refresh = query.refresh == Some(true);
    let mut filter: RuntimeFilter = query.filters.into();
    filter.from = merge_range_lower_bound(range, filter.from, range_from);
    filter.to = Some(filter.to.map_or(now, |value| value.min(now)));
    match engine
        .runtime_facets_cached_async(range, &filter, rolling, force_refresh)
        .await
    {
        Ok(value) => json_ok(&value),
        Err(error) => runtime_query_error_response(error),
    }
}

pub async fn runtime_trends(engine: &Engine, query: RuntimeTrendQuery) -> Response {
    let now = admin_apple_timestamp();
    let range_str = query.range.as_deref().unwrap_or("24h");
    let (default_from, default_to) = match range_str {
        "1h" => (now - 3_600.0, now),
        "24h" => (now - 86_400.0, now),
        // The client-provided local midnight wins when present; otherwise use
        // a deterministic UTC calendar-day fallback.
        "today" => (utc_today_start(now), now),
        "7d" => (now - 7.0 * 86_400.0, now),
        "30d" => (now - 30.0 * 86_400.0, now),
        "all" => (0.0, now),
        _ => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_range",
                "range 必须是 today、1h、24h、7d、30d 或 all",
            );
        }
    };
    let granularity_str = query.granularity.as_deref().unwrap_or("auto");
    let granularity = match granularity_str {
        "auto" => TrendGranularity::Auto,
        "hour" => TrendGranularity::Hour,
        "day" => TrendGranularity::Day,
        _ => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_granularity",
                "granularity 必须是 auto、hour 或 day",
            );
        }
    };
    let rolling = is_rolling_range_window(
        range_str,
        query.rolling,
        query.filters.from,
        query.filters.to,
    );
    let force_refresh = query.refresh == Some(true);
    let filters = RuntimeFilter::from(query.filters);
    let request = TrendQuery {
        from: filters.from.unwrap_or(default_from),
        to: filters.to.unwrap_or(default_to),
        granularity,
        snapshot_seq: query.snapshot_seq,
        snapshot_change_seq: query.snapshot_change_seq,
        history_generation: query.history_generation,
        filter: filters,
    };
    match engine
        .runtime_trends_cached_async(range_str, granularity_str, &request, rolling, force_refresh)
        .await
    {
        Ok(value) => json_ok(&value),
        Err(error) => runtime_query_error_response(error),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimePagedQuery {
    page: Option<usize>,
    page_size: Option<usize>,
    snapshot_seq: Option<i64>,
    #[serde(rename = "snapshotChangeSeq", alias = "snapshot_change_seq")]
    snapshot_change_seq: Option<i64>,
    history_generation: Option<i64>,
    search: Option<String>,
    sort: Option<String>,
    order: Option<String>,
    #[serde(flatten)]
    filters: RuntimeFilterQuery,
}

pub async fn runtime_errors(engine: &Engine, query: RuntimePagedQuery) -> Response {
    let request = ErrorPageQuery {
        page: query.page.unwrap_or(1),
        page_size: query.page_size.unwrap_or(10),
        snapshot_seq: query.snapshot_seq,
        snapshot_change_seq: query.snapshot_change_seq,
        history_generation: query.history_generation,
        filter: query.filters.into(),
    };
    match engine.runtime_error_groups_async(&request).await {
        Ok(value) => json_ok(&value),
        Err(error) => runtime_query_error_response(error),
    }
}

pub async fn runtime_projects(engine: &Engine, query: RuntimePagedQuery) -> Response {
    runtime_dimension_response(engine, DimensionKind::Project, query).await
}

pub async fn runtime_sessions(engine: &Engine, query: RuntimePagedQuery) -> Response {
    runtime_dimension_response(engine, DimensionKind::Session, query).await
}

pub async fn runtime_dimensions(engine: &Engine, mut query: RuntimePagedQuery) -> Response {
    let Some(kind) = parse_dimension_kind(query.filters.kind.as_deref()) else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_dimension_kind",
            "kind 必须是 endpoint、model、clientKind、requestKind、clientVariant、agentRole、agentName、parentThread、parentTurn、rootTurn、purpose、failureKind、failurePhase、protocol、streamTerminal、project 或 session",
        );
    };
    query.filters.kind = None;
    runtime_dimension_response(engine, kind, query).await
}

pub fn parse_dimension_kind(value: Option<&str>) -> Option<DimensionKind> {
    match value? {
        "endpoint" => Some(DimensionKind::Endpoint),
        "model" => Some(DimensionKind::Model),
        "clientKind" | "client_kind" => Some(DimensionKind::ClientKind),
        "requestKind" | "request_kind" => Some(DimensionKind::RequestKind),
        "clientVariant" | "client_variant" => Some(DimensionKind::ClientVariant),
        "agentRole" | "agent_role" => Some(DimensionKind::AgentRole),
        "agentName" | "agent_name" => Some(DimensionKind::AgentName),
        "parentThread" | "parent_thread_id" => Some(DimensionKind::ParentThread),
        "parentTurn" | "parent_turn_id" => Some(DimensionKind::ParentTurn),
        "rootTurn" | "root_turn_id" => Some(DimensionKind::RootTurn),
        "purpose" | "requestPurpose" | "request_purpose" => Some(DimensionKind::Purpose),
        "failureKind" | "failure_kind" => Some(DimensionKind::FailureKind),
        "failurePhase" | "failure_phase" => Some(DimensionKind::FailurePhase),
        "protocol" => Some(DimensionKind::Protocol),
        "streamTerminal" | "stream_terminal" => Some(DimensionKind::StreamTerminal),
        "project" => Some(DimensionKind::Project),
        "session" => Some(DimensionKind::Session),
        _ => None,
    }
}

pub async fn runtime_dimension_response(
    engine: &Engine,
    kind: DimensionKind,
    query: RuntimePagedQuery,
) -> Response {
    let sort = match query.sort.as_deref().unwrap_or("last_seen") {
        "name" => DimensionSort::Name,
        "requests" => DimensionSort::Requests,
        "success_rate" | "successRate" => DimensionSort::SuccessRate,
        "failures" => DimensionSort::Failures,
        "input_tokens" | "inputTokens" => DimensionSort::InputTokens,
        "output_tokens" | "outputTokens" => DimensionSort::OutputTokens,
        "cache_read" | "cacheRead" => DimensionSort::CacheReadTokens,
        "cache_write" | "cacheWrite" => DimensionSort::CacheWriteTokens,
        "tokens" => DimensionSort::Tokens,
        "average_duration" | "averageDuration" => DimensionSort::AverageDuration,
        "output_tokens_per_second" | "outputTokensPerSecond" => {
            DimensionSort::OutputTokensPerSecond
        }
        "last_seen" | "lastSeen" => DimensionSort::LastSeen,
        _ => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_sort",
                "sort 必须是 name、requests、success_rate、failures、input_tokens、output_tokens、cache_read、cache_write、tokens、average_duration、output_tokens_per_second 或 last_seen",
            );
        }
    };
    let order = match query.order.as_deref().unwrap_or("desc") {
        "asc" => SortOrder::Asc,
        "desc" => SortOrder::Desc,
        _ => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_order",
                "order 必须是 asc 或 desc",
            );
        }
    };
    let request = DimensionPageQuery {
        page: query.page.unwrap_or(1),
        page_size: query.page_size.unwrap_or(10),
        search: query.search,
        sort,
        order,
        snapshot_seq: query.snapshot_seq,
        snapshot_change_seq: query.snapshot_change_seq,
        history_generation: query.history_generation,
        filter: query.filters.into(),
    };
    match engine.runtime_dimension_page_async(kind, &request).await {
        Ok(value) => json_ok(&value),
        Err(error) => runtime_query_error_response(error),
    }
}

pub async fn runtime_storage(engine: &Engine) -> Response {
    match engine.runtime_storage_details_async().await {
        Ok(value) => json_ok(&value),
        Err(error) => runtime_query_error_response(error),
    }
}

pub async fn runtime_retention(engine: &Engine) -> Response {
    match engine.runtime_storage_details_async().await {
        Ok(value) => json_ok(&value["retention"]),
        Err(error) => runtime_query_error_response(error),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RuntimeRetentionPayload {
    expected_revision: i64,
    #[serde(default)]
    max_age_days: Option<i64>,
    #[serde(default)]
    storage_limit_bytes: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RuntimeCleanupPayload {
    /// Apple reference-date seconds; rows strictly older than this cutoff
    /// are eligible when their complete request group is also old.
    older_than: f64,
}

pub async fn runtime_cleanup_preview(
    engine: &Engine,
    payload: JsonPayload<RuntimeCleanupPayload>,
) -> Response {
    let payload = match require_json(payload) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    match engine
        .runtime_cleanup_preview_async(payload.older_than)
        .await
    {
        Ok(value) => json_ok(&value),
        Err(message) if message.contains("olderThan") => {
            api_error(StatusCode::BAD_REQUEST, "invalid_cleanup", &message)
        }
        Err(message) => api_error(StatusCode::CONFLICT, "runtime_cleanup_failed", &message),
    }
}

pub async fn runtime_cleanup(
    engine: &Engine,
    payload: JsonPayload<RuntimeCleanupPayload>,
) -> Response {
    let payload = match require_json(payload) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    match engine.runtime_cleanup_async(payload.older_than).await {
        Ok(value) => json_ok(&value),
        Err(message) if message.contains("olderThan") => {
            api_error(StatusCode::BAD_REQUEST, "invalid_cleanup", &message)
        }
        Err(message) => api_error(StatusCode::CONFLICT, "runtime_cleanup_failed", &message),
    }
}

pub async fn runtime_retention_update(
    engine: &Engine,
    payload: JsonPayload<RuntimeRetentionPayload>,
) -> Response {
    let payload = match require_json(payload) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    match engine
        .runtime_set_retention_async(RuntimeRetentionUpdate {
            expected_revision: payload.expected_revision,
            max_age_days: payload.max_age_days,
            storage_limit_bytes: payload.storage_limit_bytes,
        })
        .await
    {
        Ok(value) => json_ok(&value),
        Err(message) if message.contains("revision") => {
            api_error(StatusCode::CONFLICT, "runtime_revision_conflict", &message)
        }
        Err(message) if message.contains("必须") || message.contains("must") => {
            api_error(StatusCode::BAD_REQUEST, "invalid_retention", &message)
        }
        Err(message) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "runtime_retention_failed",
            &message,
        ),
    }
}

pub async fn runtime_pricing(engine: &Engine) -> Response {
    match engine.runtime_pricing_async().await {
        Ok(value) => json_ok(&value),
        Err(error) => runtime_query_error_response(error),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeModelPricePayload {
    #[serde(default, alias = "endpointID")]
    endpoint_id: Option<String>,
    model_key: String,
    effective_from: f64,
    effective_to: Option<f64>,
    input_per_million_micros: Option<i64>,
    output_per_million_micros: Option<i64>,
    cache_read_per_million_micros: Option<i64>,
    cache_creation_per_million_micros: Option<i64>,
    #[serde(default)]
    tiers: Vec<sumpter_engine::runtime::ModelPriceTier>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimePricingPayload {
    expected_revision: i64,
    currency: String,
    prices: Vec<RuntimeModelPricePayload>,
}

pub async fn runtime_pricing_update(
    engine: &Engine,
    payload: JsonPayload<RuntimePricingPayload>,
) -> Response {
    let payload = match require_json(payload) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let prices = payload
        .prices
        .into_iter()
        .map(|price| RuntimeModelPriceInput {
            endpoint_id: price.endpoint_id,
            model_key: price.model_key,
            effective_from: price.effective_from,
            effective_to: price.effective_to,
            input_per_million_micros: price.input_per_million_micros,
            output_per_million_micros: price.output_per_million_micros,
            cache_read_per_million_micros: price.cache_read_per_million_micros,
            cache_creation_per_million_micros: price.cache_creation_per_million_micros,
            tiers: price.tiers,
        })
        .collect();
    match engine
        .runtime_replace_pricing_async(RuntimePricingUpdate {
            expected_revision: payload.expected_revision,
            currency: payload.currency,
            prices,
        })
        .await
    {
        Ok(value) => json_ok(&value),
        Err(message) if message.contains("revision") => {
            api_error(StatusCode::CONFLICT, "runtime_revision_conflict", &message)
        }
        Err(message) if message.contains("必须") || message.contains("must") => {
            api_error(StatusCode::BAD_REQUEST, "invalid_pricing", &message)
        }
        Err(message) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "runtime_pricing_failed",
            &message,
        ),
    }
}

pub async fn runtime_pricing_sync(engine: &Engine) -> Response {
    match engine.runtime_sync_official_pricing_async().await {
        Ok(value) => json_ok(&value),
        Err(message) => api_error(
            StatusCode::BAD_GATEWAY,
            "official_pricing_sync_failed",
            &message,
        ),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeExportQuery {
    scope: Option<String>,
    format: Option<String>,
    privacy: Option<String>,
    confirm_stored: Option<bool>,
    snapshot_seq: Option<i64>,
    #[serde(rename = "snapshotChangeSeq", alias = "snapshot_change_seq")]
    snapshot_change_seq: Option<i64>,
    history_generation: Option<i64>,
    #[serde(flatten)]
    filters: RuntimeFilterQuery,
}

#[allow(clippy::result_large_err)]
pub fn parse_runtime_export_query(query: RuntimeExportQuery) -> Result<ExportQuery, Response> {
    let scope = match query.scope.as_deref().unwrap_or("events") {
        "events" => ExportScope::Events,
        "projects" => ExportScope::Projects,
        "sessions" => ExportScope::Sessions,
        _ => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "invalid_export_scope",
                "scope 必须是 events、projects 或 sessions",
            ));
        }
    };
    let format = match query.format.as_deref().unwrap_or("jsonl") {
        "csv" => ExportFormat::Csv,
        "jsonl" => ExportFormat::Jsonl,
        _ => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "invalid_export_format",
                "format 必须是 csv 或 jsonl",
            ));
        }
    };
    let privacy = match query.privacy.as_deref().unwrap_or("stored") {
        "redacted" => ExportPrivacy::Redacted,
        "stored" => ExportPrivacy::Stored,
        _ => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "invalid_export_privacy",
                "privacy 必须是 redacted 或 stored",
            ));
        }
    };
    Ok(ExportQuery {
        scope,
        format,
        privacy,
        confirm_stored: query.confirm_stored == Some(true),
        snapshot_seq: query.snapshot_seq,
        snapshot_change_seq: query.snapshot_change_seq,
        history_generation: query.history_generation,
        filter: query.filters.into(),
    })
}

pub async fn runtime_export_estimate(engine: &Engine, query: RuntimeExportQuery) -> Response {
    let query = match parse_runtime_export_query(query) {
        Ok(query) => query,
        Err(response) => return response,
    };
    match engine.runtime_export_estimate_async(&query).await {
        Ok(value) => json_ok(&value),
        Err(error) => runtime_query_error_response(error),
    }
}

pub async fn runtime_export(engine: &Engine, query: RuntimeExportQuery) -> Response {
    let query = match parse_runtime_export_query(query) {
        Ok(query) => query,
        Err(response) => return response,
    };
    if query.privacy == ExportPrivacy::Stored && !query.confirm_stored {
        return api_error(
            StatusCode::BAD_REQUEST,
            "stored_export_confirmation_required",
            "privacy=stored 必须同时提供 confirmStored=true",
        );
    }
    let estimate = match engine.runtime_export_estimate_async(&query).await {
        Ok(value) => value,
        Err(error) => return runtime_query_error_response(error),
    };
    let snapshot_seq = estimate["snapshotSeq"].as_i64().unwrap_or(0);
    let snapshot_change_seq = estimate["snapshotChangeSeq"].as_i64().unwrap_or(0);
    let history_generation = estimate["historyGeneration"].as_i64().unwrap_or(0);
    let row_count = estimate["rowCount"].as_i64().unwrap_or(0);
    let mut stream_query = query.clone();
    stream_query.snapshot_seq = Some(snapshot_seq);
    stream_query.snapshot_change_seq = Some(snapshot_change_seq);
    stream_query.history_generation = Some(history_generation);

    let (sender, receiver) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(8);
    let engine = engine.clone();
    tokio::spawn(async move {
        let worker_sender = sender.clone();
        let result = tokio::select! {
            biased;
            _ = sender.closed() => return,
            result = engine.runtime_stream_export_async(&stream_query, move |chunk| {
                worker_sender.blocking_send(Ok(Bytes::from(chunk)))
                    .map_err(|_| "export client disconnected".to_string())
            }) => result,
        };
        if let Err(error) = result {
            let _ = sender
                .send(Err(std::io::Error::other(error.to_string())))
                .await;
        }
    });
    let stream = futures_util::stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|item| (item, receiver))
    });
    let filename = format!(
        "sumpter-runtime-{}-{}.{}",
        match query.scope {
            ExportScope::Events => "events",
            ExportScope::Projects => "projects",
            ExportScope::Sessions => "sessions",
        },
        match query.privacy {
            ExportPrivacy::Redacted => "redacted",
            ExportPrivacy::Stored => "stored",
        },
        query.format.extension(),
    );
    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(query.format.content_type()),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
            .unwrap_or_else(|_| HeaderValue::from_static("attachment")),
    );
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    for (name, value) in [
        ("x-sumpter-snapshot-seq", snapshot_seq.to_string()),
        (
            "x-sumpter-snapshot-change-seq",
            snapshot_change_seq.to_string(),
        ),
        (
            "x-sumpter-history-generation",
            history_generation.to_string(),
        ),
        ("x-sumpter-row-count", row_count.to_string()),
        (
            "x-sumpter-privacy",
            match query.privacy {
                ExportPrivacy::Redacted => "redacted".into(),
                ExportPrivacy::Stored => "stored".into(),
            },
        ),
    ] {
        if let Ok(value) = HeaderValue::from_str(&value) {
            headers.insert(HeaderName::from_static(name), value);
        }
    }
    response
}

pub fn admin_apple_timestamp() -> f64 {
    const APPLE_EPOCH_OFFSET_SECS: f64 = 978_307_200.0;
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64() - APPLE_EPOCH_OFFSET_SECS)
        .unwrap_or(0.0)
}

pub fn utc_today_start(now: f64) -> f64 {
    const APPLE_EPOCH_OFFSET_SECS: f64 = 978_307_200.0;
    const DAY_SECS: f64 = 86_400.0;
    let unix = now + APPLE_EPOCH_OFFSET_SECS;
    unix - unix.rem_euclid(DAY_SECS) - APPLE_EPOCH_OFFSET_SECS
}

pub fn runtime_query_error_response(error: RuntimeQueryError) -> Response {
    match error {
        RuntimeQueryError::InvalidInput(message) => {
            api_error(StatusCode::BAD_REQUEST, "invalid_runtime_query", &message)
        }
        RuntimeQueryError::SnapshotExpired { requested, current } => json_response(
            StatusCode::CONFLICT,
            &json!({
                "error": "runtime_snapshot_expired",
                "message": format!("历史快照 {requested} 已失效"),
                "currentHistoryGeneration": current,
            }),
        ),
        RuntimeQueryError::SnapshotTrimmed {
            snapshot_seq,
            retained_from_seq,
        } => json_response(
            StatusCode::CONFLICT,
            &json!({
                "error": "runtime_snapshot_trimmed",
                "message": format!("快照 {snapshot_seq} 涉及已被手动删除的历史记录"),
                "retainedFromSeq": retained_from_seq,
            }),
        ),
        RuntimeQueryError::NotFound(message) => {
            api_error(StatusCode::NOT_FOUND, "runtime_not_found", &message)
        }
        RuntimeQueryError::ProjectionNotReady { backfill_cursor } => json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({
                "error": "runtime_projection_not_ready",
                "message": "历史数据索引正在后台补齐，请稍后重试",
                "backfillCursor": backfill_cursor,
            }),
        ),
        RuntimeQueryError::CorruptPayload { event_id, detail } => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "runtime_payload_corrupt",
            &format!("事件 {event_id} 无法读取: {detail}"),
        ),
        RuntimeQueryError::Output(message) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "runtime_export_failed",
            &message,
        ),
        RuntimeQueryError::Sql(error) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "runtime_query_failed",
            &error.to_string(),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct RuntimeAnalyticsQuery {
    view: Option<String>,
    range: Option<String>,
    #[serde(rename = "clientKind", alias = "client_kind")]
    client_kind: Option<String>,
    #[serde(rename = "requestKind", alias = "request_kind")]
    request_kind: Option<String>,
    #[serde(rename = "inboundTokenID", alias = "inbound_token_id")]
    inbound_token_id: Option<String>,
    #[serde(rename = "clientVariant", alias = "client_variant")]
    client_variant: Option<String>,
    #[serde(rename = "agentRole", alias = "agent_role")]
    agent_role: Option<String>,
    #[serde(rename = "agentName", alias = "agent_name")]
    agent_name: Option<String>,
    #[serde(
        rename = "parentThreadID",
        alias = "parent_thread_id",
        alias = "parentThreadId"
    )]
    parent_thread_id: Option<String>,
    #[serde(
        rename = "parentTurnID",
        alias = "parent_turn_id",
        alias = "parentTurnId"
    )]
    parent_turn_id: Option<String>,
    #[serde(rename = "rootTurnID", alias = "root_turn_id", alias = "rootTurnId")]
    root_turn_id: Option<String>,
    #[serde(rename = "endpointID", alias = "endpoint_id")]
    endpoint_id: Option<String>,
    #[serde(rename = "projectID", alias = "project_id")]
    project_id: Option<String>,
    project: Option<String>,
    #[serde(rename = "sessionID", alias = "session_id")]
    session_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_f64")]
    from: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_optional_f64")]
    to: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_optional_bool")]
    rolling: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_optional_bool")]
    refresh: Option<bool>,
}

pub fn analytics_filter_value(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub async fn runtime_analytics(engine: &Engine, query: RuntimeAnalyticsQuery) -> Response {
    let diagnostics_only = query.view.as_deref() == Some("diagnostics");
    let range = query.range.as_deref().unwrap_or("24h");
    if !matches!(range, "today" | "1h" | "24h" | "7d" | "30d" | "all") {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_range",
            "range 必须是 today、1h、24h、7d、30d 或 all",
        );
    }
    let rolling = is_rolling_range_window(range, query.rolling, query.from, query.to);
    let force_refresh = query.refresh == Some(true);
    let filter = AnalyticsFilter {
        inbound_token_id: analytics_filter_value(query.inbound_token_id),
        client_kind: analytics_filter_value(query.client_kind),
        request_kind: analytics_filter_value(query.request_kind),
        client_variant: analytics_filter_value(query.client_variant),
        agent_role: analytics_filter_value(query.agent_role),
        agent_name: analytics_filter_value(query.agent_name),
        parent_thread_id: analytics_filter_value(query.parent_thread_id),
        parent_turn_id: analytics_filter_value(query.parent_turn_id),
        root_turn_id: analytics_filter_value(query.root_turn_id),
        endpoint_id: analytics_filter_value(query.endpoint_id),
        project_id: analytics_filter_value(query.project_id),
        project: analytics_filter_value(query.project),
        session_id: analytics_filter_value(query.session_id),
        from: query
            .from
            .or_else(|| (range == "today").then(|| utc_today_start(admin_apple_timestamp()))),
        to: query.to,
    };
    match engine
        .runtime_analytics_view_cached_async(
            range,
            &filter,
            diagnostics_only,
            rolling,
            force_refresh,
        )
        .await
    {
        Ok(value) => json_ok(&value),
        Err(message) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "runtime_query_failed",
            &message,
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct RuntimeSessionQuery {
    #[serde(rename = "sessionID", alias = "session_id")]
    session_id: Option<String>,
    #[serde(rename = "confirmUnidentified", alias = "confirm_unidentified")]
    confirm_unidentified: Option<bool>,
}

pub async fn delete_runtime_session(engine: &Engine, query: RuntimeSessionQuery) -> Response {
    let Some(session_id) = analytics_filter_value(query.session_id) else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "session_id_required",
            "必须提供完整 sessionID",
        );
    };
    match engine
        .delete_runtime_session_confirmed_async(
            &session_id,
            query.confirm_unidentified == Some(true),
        )
        .await
    {
        Ok(value) => json_ok(&value),
        Err(message) if message.contains("不能删除未识别会话") => {
            api_error(StatusCode::BAD_REQUEST, "session_not_deletable", &message)
        }
        Err(message) if message.contains("Query returned no rows") => {
            api_error(StatusCode::NOT_FOUND, "session_not_found", "会话不存在")
        }
        Err(message) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "session_delete_failed",
            &message,
        ),
    }
}

pub async fn export_runtime_session(engine: &Engine, query: RuntimeSessionQuery) -> Response {
    let Some(session_id) = analytics_filter_value(query.session_id) else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "session_id_required",
            "必须提供完整 sessionID",
        );
    };
    match engine.export_runtime_session_async(&session_id).await {
        Ok(value) => json_ok(&value),
        Err(message) if message.contains("会话不存在") => {
            api_error(StatusCode::NOT_FOUND, "session_not_found", "会话不存在")
        }
        Err(message) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "session_export_failed",
            &message,
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct ProjectStickyBody {
    #[serde(rename = "projectID", alias = "project_id")]
    project_id: String,
}

pub async fn clear_project_sticky(
    engine: &Engine,
    payload: JsonPayload<ProjectStickyBody>,
) -> Response {
    let body = match require_json(payload) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let project_id = body.project_id.trim().to_owned();
    if project_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "project_id_required",
            "必须提供 projectID",
        );
    }
    let engine = engine.clone();
    match tokio::spawn(async move { engine.clear_project_sticky_async(&project_id).await }).await {
        Ok(Ok(value)) => json_ok(&value),
        Ok(Err(message)) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "sticky_clear_failed",
            &message,
        ),
        Err(_) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "sticky_clear_failed",
            "粘性清除后台任务失败",
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct SessionStickyBody {
    #[serde(rename = "sessionID", alias = "session_id")]
    session_id: String,
}

pub async fn clear_runtime_session_sticky(
    engine: &Engine,
    payload: JsonPayload<SessionStickyBody>,
) -> Response {
    let body = match require_json(payload) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let session_id = body.session_id.trim().to_owned();
    if session_id.is_empty() || session_id == "unidentified_session" {
        return api_error(
            StatusCode::BAD_REQUEST,
            "session_id_required",
            "必须提供已识别会话的完整 sessionID/threadID",
        );
    }
    let engine = engine.clone();
    match tokio::spawn(async move { engine.clear_runtime_session_sticky_async(&session_id).await })
        .await
    {
        Ok(Ok(value)) => json_ok(&value),
        Ok(Err(message)) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "sticky_clear_failed",
            &message,
        ),
        Err(_) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "sticky_clear_failed",
            "粘性清除后台任务失败",
        ),
    }
}

pub async fn reset_runtime(engine: &Engine) -> Response {
    match engine.reset_runtime_async().await {
        Ok(_) => json_ok(&json!({
            "reset": true,
            "resetGeneration": engine.runtime_summary_value()["resetGeneration"]
        })),
        Err(message) => runtime_reset_error(engine, "stats_reset_failed", &message),
    }
}

pub async fn recreate_runtime(engine: &Engine) -> Response {
    match engine.recreate_runtime_async().await {
        Ok(generation) => json_ok(&json!({
            "reset": true,
            "recreated": true,
            "resetGeneration": generation,
        })),
        Err(message) => runtime_reset_error(engine, "stats_recreate_failed", &message),
    }
}

fn runtime_reset_error(engine: &Engine, fallback_code: &str, message: &str) -> Response {
    engine.set_last_error(Some(message.to_owned()));
    let (status, code) = if !engine.stats_writable() {
        (StatusCode::CONFLICT, "stats_protected")
    } else {
        (StatusCode::INTERNAL_SERVER_ERROR, fallback_code)
    };
    api_error(status, code, message)
}

pub fn admin_sse_event(name: &str, mut data: Value) -> SseEvent {
    if name == "runtime-change" {
        decorate_runtime_change_value(&mut data);
    }
    let event = SseEvent::default().event(name).data(data.to_string());
    if name == "runtime-change" {
        event.id(data["changeSeq"].as_i64().unwrap_or_default().to_string())
    } else {
        event
    }
}

pub fn sse_notice_payload(engine: &Engine, notice: EngineNotice) -> Option<(&'static str, Value)> {
    match notice {
        EngineNotice::Event(_) => None,
        EngineNotice::RuntimeChange {
            seq,
            change_seq,
            event,
        } => Some((
            "runtime-change",
            json!({"seq": seq, "changeSeq": change_seq, "event": event}),
        )),
        EngineNotice::ConfigReloaded { generation } => {
            Some(("config-reloaded", json!({"generation": generation})))
        }
        EngineNotice::StatsReset => Some((
            "stats-reset",
            json!({"resetGeneration": engine.runtime_summary_value()["resetGeneration"]}),
        )),
        EngineNotice::ProxyState {
            running,
            host,
            port,
        } => Some((
            "proxy-state",
            json!({"running": running, "host": host, "port": port}),
        )),
        EngineNotice::PlatformNotice(sumpter_engine::PlatformNotice::Migration(notice)) => Some((
            "config-migrated",
            serde_json::to_value(notice).unwrap_or(Value::Null),
        )),
        EngineNotice::PlatformNotice(_) => None,
        EngineNotice::ModelCatalogUpdated {
            endpoint_id,
            model_count,
            generation,
        } => Some((
            "model-catalog-updated",
            json!({
                "endpointID": endpoint_id,
                "modelCount": model_count,
                "generation": generation,
            }),
        )),
        EngineNotice::ModelMetadataUpdated { catalog, revision } => Some((
            "model-metadata-updated",
            json!({"catalog": catalog, "revision": revision}),
        )),
    }
}
