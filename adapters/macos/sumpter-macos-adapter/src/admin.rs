//! admin API(sumpterd 专属,SwiftUI 壳的控制通道)。
//! 鉴权:**loopback + `X-Control-Token`**(值同 `.control_token`);非环回一律 403。
//! 端点镜像 schema v5,设计参考 PLAN.md §5。

use std::convert::Infallible;

#[cfg(test)]
#[path = "../../../../tests/contracts/provider_catalog.rs"]
mod provider_catalog_contract;
use std::net::SocketAddr;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::{ConnectInfo, Json, Path, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use bytes::Bytes;
use serde::Deserialize;
use serde::de::{self, Deserializer};
use serde_json::{Value, json};

use crate::engine::{Engine, EngineNotice};
use crate::health;
use crate::runtime_query::{
    DimensionKind, DimensionPageQuery, DimensionSort, ErrorPageQuery, EventPageQuery, ExportFormat,
    ExportPrivacy, ExportQuery, ExportScope, RuntimeFilter, RuntimeQueryError, SortOrder,
    TrendGranularity, TrendQuery,
};
use crate::runtime_store::{
    AnalyticsFilter, RuntimeModelPriceInput, RuntimePricingUpdate, RuntimeRetentionUpdate,
};
use sumpter_engine::PlatformNotice;

/// Query parameters arrive from `serde_urlencoded` as strings even when the
/// target type is numeric. Keep accepting the decimal form emitted by older
/// macOS clients (for example `809539200.0`) instead of relying on the
/// extractor's direct `f64` deserializer, which rejects that representation.
fn deserialize_optional_f64<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    raw.map(|value| {
        let parsed = value.parse::<f64>().map_err(de::Error::custom)?;
        if parsed.is_finite() {
            Ok(parsed)
        } else {
            Err(de::Error::custom("必须是有限数字"))
        }
    })
    .transpose()
}

pub fn admin_router(engine: Engine) -> Router {
    Router::new()
        .route("/admin/status", get(status))
        .route("/admin/runtime/summary", get(runtime_summary))
        .route("/admin/runtime/events", get(runtime_events))
        .route("/admin/runtime/events/{id}", get(runtime_event_detail))
        .route("/admin/runtime/request-chain", get(runtime_request_chain))
        .route("/admin/runtime/analytics", get(runtime_analytics))
        .route("/admin/runtime/facets", get(runtime_facets))
        .route("/admin/runtime/trends", get(runtime_trends))
        .route("/admin/runtime/errors", get(runtime_errors))
        .route("/admin/runtime/dimensions", get(runtime_dimensions))
        .route("/admin/runtime/projects", get(runtime_projects))
        .route("/admin/runtime/sessions", get(runtime_sessions))
        .route("/admin/runtime/storage", get(runtime_storage))
        .route(
            "/admin/runtime/retention",
            get(runtime_retention).put(runtime_retention_update),
        )
        .route(
            "/admin/runtime/pricing",
            get(runtime_pricing).put(runtime_pricing_update),
        )
        .route("/admin/runtime/pricing/sync", post(runtime_pricing_sync))
        .route(
            "/admin/runtime/export/estimate",
            get(runtime_export_estimate),
        )
        .route("/admin/runtime/export", get(runtime_export))
        .route(
            "/admin/runtime/session",
            axum::routing::delete(delete_runtime_session),
        )
        .route("/admin/runtime/session/export", get(export_runtime_session))
        .route(
            "/admin/runtime/projects/sticky-clear",
            post(clear_project_sticky),
        )
        .route(
            "/admin/runtime/sessions/sticky-clear",
            post(clear_runtime_session_sticky),
        )
        .route(
            "/admin/runtime/cleanup/preview",
            post(runtime_cleanup_preview),
        )
        .route("/admin/runtime/cleanup", post(runtime_cleanup))
        .route("/admin/runtime/reset", post(reset_runtime))
        .route("/admin/runtime/recreate", post(recreate_runtime))
        .route("/admin/reload", post(reload))
        .route("/admin/config", axum::routing::put(save_config))
        .route(
            "/admin/provider-models",
            get(provider_models_get).post(provider_models),
        )
        .route(
            "/admin/model-catalog/status",
            get(model_catalog_status).post(model_catalog_refresh),
        )
        .route("/admin/events", get(events))
        .route("/admin/diagnostics", get(diagnostics))
        .route(
            "/admin/diagnostic-capture",
            get(diagnostic_capture)
                .put(set_diagnostic_capture)
                .delete(clear_diagnostic_capture),
        )
        .route(
            "/admin/diagnostic-capture/export",
            get(diagnostic_capture_export),
        )
        .route(
            "/admin/diagnostic-capture/{request_id}",
            get(diagnostic_capture_detail),
        )
        .fallback(not_found)
        .layer(axum::extract::DefaultBodyLimit::max(128 * 1024 * 1024))
        .layer(axum::middleware::from_fn_with_state(engine.clone(), guard))
        .with_state(engine)
}

/// loopback + token 双门禁。
async fn guard(
    State(engine): State<Engine>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    request: Request<Body>,
    next: axum::middleware::Next,
) -> Response {
    if let Some((code, message)) = admin_access_error(&engine, remote, request.headers()) {
        return error(StatusCode::FORBIDDEN, code, message);
    }
    next.run(request).await
}

fn admin_access_error(
    engine: &Engine,
    remote: SocketAddr,
    headers: &HeaderMap,
) -> Option<(&'static str, &'static str)> {
    if !remote.ip().is_loopback() {
        return Some(("loopback_only", "admin API 仅限本机访问"));
    }
    let token_ok = headers
        .get("x-control-token")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == engine.control_token());
    (!token_ok).then_some(("bad_token", "X-Control-Token 缺失或不匹配"))
}

async fn status(State(engine): State<Engine>) -> Response {
    let config = engine.config();
    let runtime = engine.runtime_snapshot();
    let health = health::evaluate(
        &runtime.recent_events,
        engine.runtime_database_issue().is_none(),
    );
    json_ok(&json!({
        "running": engine.runtime_database_issue().is_none(),
        "runtimeDatabaseIssue": engine.runtime_database_issue(),
        "runtimeApiVersion": 1,
        "generation": engine.generation(),
        "uptimeSeconds": engine.uptime_seconds(),
        "listener": {
            "httpsPort": config.listener.https_port(),
            "host": config.listener.host,
            "port": config.listener.port,
            "allowedCIDRs": config.listener.allowed_cidrs,
            "trustedProxyCIDRs": config.listener.trusted_proxy_cidrs,
            "hasAuthToken": config.listener.has_inbound_auth(),
        },
        "providers": config.endpoints.len(),
        "endpoints": config.endpoints.len(),
        "counters": {
            "clientRequests": runtime.client_requests,
            "clientSuccesses": runtime.client_successes,
            "clientFailures": runtime.client_failures,
            "upstreamAttempts": runtime.upstream_attempts,
            "failovers": runtime.failovers,
        },
        "health": health,
        "lastError": engine.last_error(),
        "statsWritable": engine.stats_writable(),
    }))
}

async fn model_catalog_status(State(engine): State<Engine>) -> Response {
    let status = engine.shared().model_catalog_status().await;
    let config = engine.shared().config();
    json_ok(&json!({
        "providerCatalog": status,
        "remoteMetadata": status.remote_metadata,
        "endpoints": config.endpoints.iter().map(|endpoint| json!({
            "endpointID": endpoint.id,
            "enabled": endpoint.enabled,
            "status": endpoint.catalog.as_ref().map(|catalog| catalog.status.clone()).unwrap_or_default(),
            "modelCount": endpoint.catalog.as_ref().map(|catalog| catalog.models.len()).unwrap_or(0),
            "source": endpoint.catalog.as_ref().map(|catalog| catalog.source.clone()).unwrap_or_default(),
            "updatedAt": endpoint.catalog.as_ref().map(|catalog| catalog.updated_at.clone()).unwrap_or_default(),
            "attemptedAt": endpoint.catalog.as_ref().map(|catalog| catalog.attempted_at.clone()).unwrap_or_default(),
            "error": endpoint.catalog.as_ref().map(|catalog| catalog.error.clone()).unwrap_or_default(),
        })).collect::<Vec<_>>(),
    }))
}

async fn model_catalog_refresh(State(engine): State<Engine>) -> Response {
    engine.shared().refresh_model_catalog_now().await;
    model_catalog_status(State(engine)).await
}

async fn runtime_summary(State(engine): State<Engine>) -> Response {
    json_ok(&engine.runtime_summary_value())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SaveConfigBody {
    expected_generation: String,
    config: sumpter_core::config::AppConfig,
}

/// Running Apps save through the daemon so catalog refresh and UI edits share
/// one transaction. Offline App saves remain local, before a sidecar exists.
async fn save_config(State(engine): State<Engine>, Json(body): Json<SaveConfigBody>) -> Response {
    let guard = engine.config_transaction().await;
    let result = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        if body.expected_generation != engine.generation() {
            return Err((
                StatusCode::CONFLICT,
                "generation_conflict",
                "配置已变化，请重新加载后保存".to_string(),
            ));
        }
        let config = body.config;
        let invalid = |message| (StatusCode::BAD_REQUEST, "invalid_config", message);
        if config.schema_version != sumpter_core::config::SCHEMA_VERSION {
            return Err(invalid("不支持的配置版本".into()));
        }
        config
            .request_policy
            .validate_security_limits()
            .map_err(invalid)?;
        config.validate_model_groups().map_err(invalid)?;
        config.listener.validate_cidr_lists().map_err(invalid)?;
        config.listener.validate_tls().map_err(invalid)?;
        sumpter_engine::inbound_tls::load_listener_tls(&config.listener)
            .map_err(|error| invalid(error.to_string()))?;
        config
            .listener
            .validate_inbound_tokens(true)
            .map_err(invalid)?;
        if !(1..=65535).contains(&config.listener.port) {
            return Err(invalid("代理端口必须在 1...65535".into()));
        }
        for endpoint in &config.endpoints {
            let url = reqwest::Url::parse(&endpoint.base_url)
                .map_err(|_| invalid("入口地址无效".into()))?;
            if !matches!(url.scheme(), "http" | "https")
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err(invalid(
                    "入口地址必须是无凭据、query 和 fragment 的 HTTP(S) 地址".into(),
                ));
            }
        }
        config
            .validate_resolve_ips()
            .and_then(|_| config.validate_user_agents())
            .map_err(|message| (StatusCode::BAD_REQUEST, "invalid_config", message))?;
        let dir = engine.config_dir().ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "no_config_dir",
                "配置目录不可用".into(),
            )
        })?;
        let config = config.normalized();
        let outcome = dir.save_config(&config).map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "config_write_failed",
                error.to_string(),
            )
        })?;
        let (generation, mut warnings) = engine.replace_config(config);
        if let Some(warning) = outcome.durability_warning() {
            warnings.push(warning);
        }
        Ok(json!({"reloaded": true, "generation": generation, "warnings": warnings}))
    })
    .await;
    match result {
        Ok(Ok(value)) => json_ok(&value),
        Ok(Err((status, code, message))) => error(status, code, &message),
        Err(join) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "config_write_failed",
            &join.to_string(),
        ),
    }
}

async fn reload(State(engine): State<Engine>) -> Response {
    match engine.reload_config().await {
        Ok((generation, warnings)) => json_ok(&json!({
            "generation": generation,
            "warnings": warnings,
        })),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, "reload_failed", &message),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderModelsBody {
    #[serde(rename = "endpointID", alias = "endpointId")]
    endpoint_id: String,
}

#[derive(Debug, Deserialize)]
struct ProviderModelsQuery {
    #[serde(rename = "endpoint", alias = "endpointID", alias = "endpointId")]
    endpoint_id: String,
}

async fn provider_models_get(
    State(engine): State<Engine>,
    query: Result<Query<ProviderModelsQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let Query(query) = match query {
        Ok(value) => value,
        Err(rejection) => {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_query",
                &rejection.to_string(),
            );
        }
    };
    provider_models_for_endpoint(engine, query.endpoint_id).await
}

async fn provider_models(
    State(engine): State<Engine>,
    payload: Result<Json<ProviderModelsBody>, JsonRejection>,
) -> Response {
    let Json(body) = match payload {
        Ok(value) => value,
        Err(rejection) => {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                &rejection.to_string(),
            );
        }
    };
    provider_models_for_endpoint(engine, body.endpoint_id).await
}

async fn provider_models_for_endpoint(engine: Engine, endpoint_id: String) -> Response {
    let config = engine.config();
    let Some(endpoint) = config.endpoint(&endpoint_id).cloned() else {
        return error(StatusCode::NOT_FOUND, "endpoint_not_found", &endpoint_id);
    };
    let snapshot = sumpter_engine::model_catalog::ProviderCatalogFetcher::fetch(&endpoint).await;
    engine.publish_endpoint_capabilities(&snapshot);
    match snapshot
        .error
        .map_or_else(|| Ok((snapshot.models, snapshot.source)), Err)
    {
        Ok((models, source)) => json_ok(&json!({
            "endpointID": endpoint.id,
            "models": models,
            "source": source,
            "updatedAt": SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs().to_string())
                .unwrap_or_default(),
        })),
        Err(message) => error(StatusCode::BAD_GATEWAY, "models_fetch_failed", &message),
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeEventsQuery {
    view: Option<String>,
    page: Option<usize>,
    #[serde(rename = "pageSize", alias = "page_size")]
    page_size: Option<usize>,
    #[serde(rename = "snapshotSeq", alias = "snapshot_seq")]
    snapshot_seq: Option<i64>,
    #[serde(rename = "snapshotChangeSeq", alias = "snapshot_change_seq")]
    snapshot_change_seq: Option<i64>,
    #[serde(rename = "historyGeneration", alias = "history_generation")]
    history_generation: Option<i64>,
    before_seq: Option<i64>,
    after_change_seq: Option<i64>,
    limit: Option<usize>,
    kind: Option<String>,
    #[serde(rename = "requestID", alias = "requestId")]
    request_id: Option<String>,
    outcome: Option<String>,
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
    #[serde(rename = "requestPurpose", alias = "request_purpose")]
    request_purpose: Option<String>,
    #[serde(rename = "endpointID", alias = "endpoint_id")]
    endpoint_id: Option<String>,
    model: Option<String>,
    #[serde(rename = "projectID", alias = "project_id")]
    project_id: Option<String>,
    /// Human-readable project name filter. Keep projectID/project_id as the
    /// stable identity filter; `project` is an additive compatibility alias
    /// used by the WebUI selector.
    project: Option<String>,
    #[serde(rename = "sessionID", alias = "session_id")]
    session_id: Option<String>,
    #[serde(rename = "failureKind", alias = "failure_kind")]
    failure_kind: Option<String>,
    #[serde(rename = "failurePhase", alias = "failure_phase")]
    failure_phase: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_f64")]
    from: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_optional_f64")]
    to: Option<f64>,
}

async fn runtime_events(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeEventsQuery>,
) -> Response {
    if query.view.as_deref() == Some("page") {
        if query.before_seq.is_some() || query.after_change_seq.is_some() {
            return error(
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
        return error(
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
        Err(message) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "runtime_query_failed",
            &message,
        ),
    }
}

fn runtime_filter_from_events_query(query: &RuntimeEventsQuery) -> RuntimeFilter {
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

async fn runtime_event_detail(State(engine): State<Engine>, Path(id): Path<String>) -> Response {
    match engine.runtime_event_async(&id).await {
        Ok(Some(value)) => json_ok(&value),
        Ok(None) => error(
            StatusCode::NOT_FOUND,
            "runtime_event_not_found",
            "运行事件不存在",
        ),
        Err(message) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "runtime_query_failed",
            &message,
        ),
    }
}

#[derive(Debug, Deserialize)]
struct RuntimeRequestChainQuery {
    #[serde(rename = "requestID", alias = "requestId")]
    request_id: Option<String>,
}

async fn runtime_request_chain(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeRequestChainQuery>,
) -> Response {
    let Some(request_id) = query
        .request_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return error(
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
struct RuntimeFilterQuery {
    kind: Option<String>,
    outcome: Option<String>,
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
    request_purpose: Option<String>,
    #[serde(rename = "requestID", alias = "requestId")]
    request_id: Option<String>,
    #[serde(rename = "endpointID", alias = "endpointId")]
    endpoint_id: Option<String>,
    model: Option<String>,
    #[serde(rename = "projectID", alias = "projectId")]
    project_id: Option<String>,
    /// Human-readable project name filter; projectID remains the stable ID.
    project: Option<String>,
    #[serde(rename = "sessionID", alias = "sessionId")]
    session_id: Option<String>,
    failure_kind: Option<String>,
    failure_phase: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_f64")]
    from: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_optional_f64")]
    to: Option<f64>,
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
struct RuntimeTrendQuery {
    range: Option<String>,
    granularity: Option<String>,
    snapshot_seq: Option<i64>,
    #[serde(rename = "snapshotChangeSeq", alias = "snapshot_change_seq")]
    snapshot_change_seq: Option<i64>,
    history_generation: Option<i64>,
    #[serde(flatten)]
    filters: RuntimeFilterQuery,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeFacetsQuery {
    range: Option<String>,
    #[serde(flatten)]
    filters: RuntimeFilterQuery,
}

async fn runtime_facets(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeFacetsQuery>,
) -> Response {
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
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_range",
                "range 必须是 today、1h、24h、7d、30d 或 all",
            );
        }
    };
    let mut filter: RuntimeFilter = query.filters.into();
    filter.from = crate::runtime_query::merge_range_lower_bound(range, filter.from, range_from);
    filter.to = Some(filter.to.map_or(now, |value| value.min(now)));
    match engine.runtime_facets_async(&filter).await {
        Ok(value) => json_ok(&value),
        Err(error) => runtime_query_error_response(error),
    }
}

async fn runtime_trends(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeTrendQuery>,
) -> Response {
    let now = admin_apple_timestamp();
    let (default_from, default_to) = match query.range.as_deref().unwrap_or("24h") {
        "1h" => (now - 3_600.0, now),
        "24h" => (now - 86_400.0, now),
        // The client-provided local midnight wins when present; otherwise use
        // a deterministic UTC calendar-day fallback.
        "today" => (utc_today_start(now), now),
        "7d" => (now - 7.0 * 86_400.0, now),
        "30d" => (now - 30.0 * 86_400.0, now),
        "all" => (0.0, now),
        _ => {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_range",
                "range 必须是 today、1h、24h、7d、30d 或 all",
            );
        }
    };
    let granularity = match query.granularity.as_deref().unwrap_or("auto") {
        "auto" => TrendGranularity::Auto,
        "hour" => TrendGranularity::Hour,
        "day" => TrendGranularity::Day,
        _ => {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_granularity",
                "granularity 必须是 auto、hour 或 day",
            );
        }
    };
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
    match engine.runtime_trends_async(&request).await {
        Ok(value) => json_ok(&value),
        Err(error) => runtime_query_error_response(error),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RuntimePagedQuery {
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

async fn runtime_errors(
    State(engine): State<Engine>,
    Query(query): Query<RuntimePagedQuery>,
) -> Response {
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

async fn runtime_projects(
    State(engine): State<Engine>,
    Query(query): Query<RuntimePagedQuery>,
) -> Response {
    runtime_dimension_response(engine, DimensionKind::Project, query).await
}

async fn runtime_sessions(
    State(engine): State<Engine>,
    Query(query): Query<RuntimePagedQuery>,
) -> Response {
    runtime_dimension_response(engine, DimensionKind::Session, query).await
}

async fn runtime_dimensions(
    State(engine): State<Engine>,
    Query(query): Query<RuntimePagedQuery>,
) -> Response {
    let Some(kind) = parse_dimension_kind(query.filters.kind.as_deref()) else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_dimension_kind",
            "kind 必须是 endpoint、model、clientKind、purpose、failureKind、failurePhase、protocol、streamTerminal、project 或 session",
        );
    };
    let mut query = query;
    query.filters.kind = None;
    runtime_dimension_response(engine, kind, query).await
}

fn parse_dimension_kind(value: Option<&str>) -> Option<DimensionKind> {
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

async fn runtime_dimension_response(
    engine: Engine,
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
            return error(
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
            return error(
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

async fn runtime_storage(State(engine): State<Engine>) -> Response {
    match engine.runtime_storage_details_async().await {
        Ok(value) => json_ok(&value),
        Err(error) => runtime_query_error_response(error),
    }
}

async fn runtime_retention(State(engine): State<Engine>) -> Response {
    match engine.runtime_storage_details_async().await {
        Ok(value) => json_ok(&value["retention"]),
        Err(error) => runtime_query_error_response(error),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RuntimeRetentionPayload {
    expected_revision: i64,
    #[serde(default)]
    max_age_days: Option<i64>,
    #[serde(default)]
    storage_limit_bytes: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RuntimeCleanupPayload {
    older_than: f64,
}

async fn runtime_cleanup_preview(
    State(engine): State<Engine>,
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
            error(StatusCode::BAD_REQUEST, "invalid_cleanup", &message)
        }
        Err(message) => error(StatusCode::CONFLICT, "runtime_cleanup_failed", &message),
    }
}

async fn runtime_cleanup(
    State(engine): State<Engine>,
    payload: JsonPayload<RuntimeCleanupPayload>,
) -> Response {
    let payload = match require_json(payload) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    match engine.runtime_cleanup_async(payload.older_than).await {
        Ok(value) => json_ok(&value),
        Err(message) if message.contains("olderThan") => {
            error(StatusCode::BAD_REQUEST, "invalid_cleanup", &message)
        }
        Err(message) => error(StatusCode::CONFLICT, "runtime_cleanup_failed", &message),
    }
}

async fn runtime_retention_update(
    State(engine): State<Engine>,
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
            error(StatusCode::CONFLICT, "runtime_revision_conflict", &message)
        }
        Err(message) if message.contains("必须") || message.contains("must") => {
            error(StatusCode::BAD_REQUEST, "invalid_retention", &message)
        }
        Err(message) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "runtime_retention_failed",
            &message,
        ),
    }
}

async fn runtime_pricing(State(engine): State<Engine>) -> Response {
    match engine.runtime_pricing_async().await {
        Ok(value) => json_ok(&value),
        Err(error) => runtime_query_error_response(error),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeModelPricePayload {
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
struct RuntimePricingPayload {
    expected_revision: i64,
    currency: String,
    prices: Vec<RuntimeModelPricePayload>,
}

async fn runtime_pricing_update(
    State(engine): State<Engine>,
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
            error(StatusCode::CONFLICT, "runtime_revision_conflict", &message)
        }
        Err(message) if message.contains("必须") || message.contains("must") => {
            error(StatusCode::BAD_REQUEST, "invalid_pricing", &message)
        }
        Err(message) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "runtime_pricing_failed",
            &message,
        ),
    }
}

async fn runtime_pricing_sync(State(engine): State<Engine>) -> Response {
    match engine.runtime_sync_official_pricing_async().await {
        Ok(value) => json_ok(&value),
        Err(message) => error(
            StatusCode::BAD_GATEWAY,
            "official_pricing_sync_failed",
            &message,
        ),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeExportQuery {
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

// Err 侧是已构造好的 axum Response,直接返回给调用方;装箱只会多一次堆分配。
#[allow(clippy::result_large_err)]
fn parse_runtime_export_query(query: RuntimeExportQuery) -> Result<ExportQuery, Response> {
    let scope = match query.scope.as_deref().unwrap_or("events") {
        "events" => ExportScope::Events,
        "projects" => ExportScope::Projects,
        "sessions" => ExportScope::Sessions,
        _ => {
            return Err(error(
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
            return Err(error(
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
            return Err(error(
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

async fn runtime_export_estimate(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeExportQuery>,
) -> Response {
    let query = match parse_runtime_export_query(query) {
        Ok(query) => query,
        Err(response) => return response,
    };
    match engine.runtime_export_estimate_async(&query).await {
        Ok(value) => json_ok(&value),
        Err(error) => runtime_query_error_response(error),
    }
}

async fn runtime_export(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeExportQuery>,
) -> Response {
    let query = match parse_runtime_export_query(query) {
        Ok(query) => query,
        Err(response) => return response,
    };
    if query.privacy == ExportPrivacy::Stored && !query.confirm_stored {
        return error(
            StatusCode::BAD_REQUEST,
            "stored_export_confirmation_required",
            "privacy=stored 必须同时提供 confirmStored=true",
        );
    }
    // Resolve and validate the exact snapshot before response headers are
    // committed. The streaming worker reuses these values, so estimate and
    // export cannot drift to a newer history window.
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

fn admin_apple_timestamp() -> f64 {
    const APPLE_EPOCH_OFFSET_SECS: f64 = 978_307_200.0;
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64() - APPLE_EPOCH_OFFSET_SECS)
        .unwrap_or(0.0)
}

fn utc_today_start(now: f64) -> f64 {
    const APPLE_EPOCH_OFFSET_SECS: f64 = 978_307_200.0;
    const DAY_SECS: f64 = 86_400.0;
    let unix = now + APPLE_EPOCH_OFFSET_SECS;
    unix - unix.rem_euclid(DAY_SECS) - APPLE_EPOCH_OFFSET_SECS
}

fn runtime_query_error_response(query_error: RuntimeQueryError) -> Response {
    match query_error {
        RuntimeQueryError::InvalidInput(message) => {
            error(StatusCode::BAD_REQUEST, "invalid_runtime_query", &message)
        }
        RuntimeQueryError::SnapshotExpired { requested, current } => crate::engine::json_response(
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
        } => crate::engine::json_response(
            StatusCode::CONFLICT,
            &json!({
                "error": "runtime_snapshot_trimmed",
                "message": format!("快照 {snapshot_seq} 涉及已被手动删除的历史记录"),
                "retainedFromSeq": retained_from_seq,
            }),
        ),
        RuntimeQueryError::NotFound(message) => {
            error(StatusCode::NOT_FOUND, "runtime_not_found", &message)
        }
        RuntimeQueryError::ProjectionNotReady { backfill_cursor } => crate::engine::json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({
                "error": "runtime_projection_not_ready",
                "message": "历史数据索引正在后台补齐，请稍后重试",
                "backfillCursor": backfill_cursor,
            }),
        ),
        RuntimeQueryError::CorruptPayload { event_id, detail } => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "runtime_payload_corrupt",
            &format!("事件 {event_id} 无法读取: {detail}"),
        ),
        RuntimeQueryError::Output(message) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "runtime_export_failed",
            &message,
        ),
        RuntimeQueryError::Sql(sql_error) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "runtime_query_failed",
            &sql_error.to_string(),
        ),
    }
}

#[derive(Debug, serde::Deserialize)]
struct RuntimeAnalyticsQuery {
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
}

fn analytics_filter_value(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

async fn runtime_analytics(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeAnalyticsQuery>,
) -> Response {
    let diagnostics_only = query.view.as_deref() == Some("diagnostics");
    let range = query.range.as_deref().unwrap_or("24h");
    if !matches!(range, "today" | "1h" | "24h" | "7d" | "30d" | "all") {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_range",
            "range 必须是 today、1h、24h、7d、30d 或 all",
        );
    }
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
        .runtime_analytics_view_async(range, &filter, diagnostics_only)
        .await
    {
        Ok(value) => json_ok(&value),
        Err(message) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "runtime_query_failed",
            &message,
        ),
    }
}

#[derive(Debug, serde::Deserialize)]
struct RuntimeSessionQuery {
    #[serde(rename = "sessionID", alias = "session_id")]
    session_id: Option<String>,
    #[serde(rename = "confirmUnidentified", alias = "confirm_unidentified")]
    confirm_unidentified: Option<bool>,
}

fn session_query_value(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

async fn delete_runtime_session(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeSessionQuery>,
) -> Response {
    let Some(session_id) = session_query_value(query.session_id) else {
        return error(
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
            error(StatusCode::BAD_REQUEST, "session_not_deletable", &message)
        }
        Err(message) if message.contains("Query returned no rows") => {
            error(StatusCode::NOT_FOUND, "session_not_found", "会话不存在")
        }
        Err(message) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "session_delete_failed",
            &message,
        ),
    }
}

#[derive(Debug, Deserialize)]
struct ProjectStickyBody {
    #[serde(rename = "projectID", alias = "project_id")]
    project_id: String,
}

async fn clear_project_sticky(
    State(engine): State<Engine>,
    payload: Result<Json<ProjectStickyBody>, JsonRejection>,
) -> Response {
    let Json(body) = match payload {
        Ok(value) => value,
        Err(rejection) => {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                &rejection.to_string(),
            );
        }
    };
    let project_id = body.project_id.trim().to_owned();
    if project_id.is_empty() {
        return error(
            StatusCode::BAD_REQUEST,
            "project_id_required",
            "必须提供 projectID",
        );
    }
    match tokio::spawn({
        let engine = engine.clone();
        async move { engine.clear_project_sticky_async(&project_id).await }
    })
    .await
    {
        Ok(Ok(value)) => json_ok(&value),
        Ok(Err(message)) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "sticky_clear_failed",
            &message,
        ),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "sticky_clear_failed",
            "粘性清除后台任务失败",
        ),
    }
}

#[derive(Debug, Deserialize)]
struct SessionStickyBody {
    #[serde(rename = "sessionID", alias = "session_id")]
    session_id: String,
}

async fn clear_runtime_session_sticky(
    State(engine): State<Engine>,
    payload: Result<Json<SessionStickyBody>, JsonRejection>,
) -> Response {
    let Json(body) = match payload {
        Ok(value) => value,
        Err(rejection) => {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                &rejection.to_string(),
            );
        }
    };
    let session_id = body.session_id.trim().to_owned();
    if session_id.is_empty() || session_id == "unidentified_session" {
        return error(
            StatusCode::BAD_REQUEST,
            "session_id_required",
            "必须提供已识别会话的完整 sessionID/threadID",
        );
    }
    match tokio::spawn({
        let engine = engine.clone();
        async move { engine.clear_runtime_session_sticky_async(&session_id).await }
    })
    .await
    {
        Ok(Ok(value)) => json_ok(&value),
        Ok(Err(message)) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "sticky_clear_failed",
            &message,
        ),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "sticky_clear_failed",
            "粘性清除后台任务失败",
        ),
    }
}

async fn export_runtime_session(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeSessionQuery>,
) -> Response {
    let Some(session_id) = session_query_value(query.session_id) else {
        return error(
            StatusCode::BAD_REQUEST,
            "session_id_required",
            "必须提供完整 sessionID",
        );
    };
    match engine.export_runtime_session_async(&session_id).await {
        Ok(value) => json_ok(&value),
        Err(message) if message.contains("会话不存在") => {
            error(StatusCode::NOT_FOUND, "session_not_found", "会话不存在")
        }
        Err(message) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "session_export_failed",
            &message,
        ),
    }
}

async fn reset_runtime(State(engine): State<Engine>) -> Response {
    match engine.reset_runtime_async().await {
        Ok(_) => json_ok(
            &json!({"reset": true, "resetGeneration": engine.runtime_summary_value()["resetGeneration"]}),
        ),
        Err(message) => error(StatusCode::CONFLICT, "stats_protected", &message),
    }
}

async fn recreate_runtime(State(engine): State<Engine>) -> Response {
    match engine.recreate_runtime_async().await {
        Ok(generation) => json_ok(&json!({
            "reset": true,
            "recreated": true,
            "resetGeneration": generation,
        })),
        Err(message) => error(StatusCode::CONFLICT, "stats_recreate_failed", &message),
    }
}

#[cfg(test)]
#[path = "../../../../tests/contracts/runtime_sse.rs"]
mod runtime_sse_contract;

fn admin_sse_event(name: &str, mut data: Value) -> SseEvent {
    if name == "runtime-change" {
        crate::runtime_query::decorate_runtime_change_value(&mut data);
    }
    let event = SseEvent::default().event(name).data(data.to_string());
    if name == "runtime-change" {
        event.id(data["changeSeq"].as_i64().unwrap_or_default().to_string())
    } else {
        event
    }
}

/// SSE 事件流:runtime_event / notify / config_reloaded / stats_reset。
async fn events(
    State(engine): State<Engine>,
) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
    let rx = engine.subscribe();
    let initial_migration_notice = engine.migration_notice();
    let mut live_tick = tokio::time::interval(std::time::Duration::from_millis(400));
    live_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let stream = futures_util::stream::unfold(
        (initial_migration_notice, rx, live_tick, false),
        move |(mut initial_migration_notice, mut rx, mut live_tick, mut had_active_streams)| {
            let engine = engine.clone();
            async move {
                if let Some(notice) = initial_migration_notice.take() {
                    let event = SseEvent::default()
                        .event("migration_notice")
                        .data(serde_json::to_string(&notice).unwrap_or_else(|_| "null".into()));
                    return Some((
                        Ok::<_, Infallible>(event),
                        (initial_migration_notice, rx, live_tick, had_active_streams),
                    ));
                }
                loop {
                    tokio::select! {
                        biased;
                        result = rx.recv() => match result {
                            Ok(notice) => {
                                let (name, data) = match notice {
                                    EngineNotice::Event(_) => continue,
                                    EngineNotice::RuntimeChange {
                                        seq,
                                        change_seq,
                                        event,
                                    } => (
                                        "runtime-change",
                                        json!({"seq": seq, "changeSeq": change_seq, "event": event}),
                                    ),
                                    EngineNotice::PlatformNotice(PlatformNotice::Notify {
                                        hook_event,
                                        client_kind,
                                        title,
                                        message,
                                        sound,
                                        category,
                                        priority,
                                        action_id,
                                        session_id,
                                        cwd,
                                        ..
                                    }) => (
                                        "notify",
                                        json!({
                                            "clientKind": client_kind.as_str(),
                                            "title": title,
                                            "message": message,
                                            "sound": sound,
                                            "type": "notification",
                                            "hookEvent": hook_event,
                                            "category": category,
                                            "priority": priority,
                                            "actionID": action_id,
                                            "sessionId": session_id,
                                            "cwd": cwd,
                                        }),
                                    ),
                                    EngineNotice::PlatformNotice(PlatformNotice::Migration(_)) => {
                                        continue;
                                    }
                                    EngineNotice::ConfigReloaded { generation } => {
                                        ("config_reloaded", json!({"generation": generation}))
                                    }
                                    EngineNotice::StatsReset => (
                                        "stats-reset",
                                        json!({"resetGeneration": engine.runtime_summary_value()["resetGeneration"]}),
                                    ),
                                    EngineNotice::ProxyState { .. } => continue,
                                    EngineNotice::ModelCatalogUpdated {
                                        endpoint_id,
                                        model_count,
                                        generation,
                                    } => (
                                        "model-catalog-updated",
                                        json!({
                                            "endpointID": endpoint_id,
                                            "modelCount": model_count,
                                            "generation": generation,
                                        }),
                                    ),
                                    EngineNotice::ModelMetadataUpdated { catalog, revision } => (
                                        "model-metadata-updated",
                                        json!({"catalog": catalog, "revision": revision}),
                                    ),
                                };
                                let event = admin_sse_event(name, data);
                                return Some((
                                    Ok::<_, Infallible>(event),
                                    (initial_migration_notice, rx, live_tick, had_active_streams),
                                ));
                            }
                            // A lagged receiver has an unknown gap. Close the SSE
                            // stream so the client reconnect path can use
                            // afterChangeSeq and perform an explicit cursor check.
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => return None,
                            Err(_) => return None,
                        },
                        _ = live_tick.tick() => {
                            let snapshot = engine.live_telemetry_snapshot();
                            let has_active = !snapshot.streams.is_empty();
                            if !has_active && !had_active_streams {
                                continue;
                            }
                            had_active_streams = has_active;
                            let event = admin_sse_event(
                                "live-telemetry",
                                serde_json::to_value(&snapshot).unwrap_or(Value::Null),
                            );
                            return Some((
                                Ok::<_, Infallible>(event),
                                (initial_migration_notice, rx, live_tick, had_active_streams),
                            ));
                        }
                    }
                }
            }
        },
    );
    Sse::new(stream).keep_alive(KeepAlive::default())
}

async fn diagnostics(State(engine): State<Engine>) -> Response {
    let config = engine.config();
    let warnings = sumpter_core::warnings::evaluate(&config);
    json_ok(&json!({
        "version": env!("CARGO_PKG_VERSION"),
        "uptimeSeconds": engine.uptime_seconds(),
        "configPath": engine
            .config_dir()
            .map(|d| d.config_path().to_string_lossy().to_string()),
        "generation": engine.generation(),
        "warnings": warnings,
    }))
}

#[derive(Debug, serde::Deserialize)]
struct DiagnosticCaptureBody {
    enabled: bool,
    #[serde(rename = "maxBytes")]
    max_bytes: Option<usize>,
}

use sumpter_engine::diagnostic_export::DiagnosticCaptureExportQuery;
#[cfg(test)]
use sumpter_engine::diagnostic_redaction::{
    redact_body_text, redact_capture_value, redact_url_query,
};

#[cfg(test)]
#[path = "../../../../tests/contracts/diagnostic_redaction.rs"]
mod diagnostic_redaction_tests;

#[cfg(test)]
fn diagnostic_test_state(dir: sumpter_core::config_store::ConfigDir) -> Engine {
    Engine::new(
        sumpter_core::config::AppConfig::bootstrap().normalized(),
        Some(dir),
        std::sync::Arc::new(crate::outbound::ReqwestTransport::new()),
        "synthetic-control-token".into(),
    )
}

async fn diagnostic_capture(State(engine): State<Engine>) -> Response {
    json_ok(&engine.diagnostic_capture_index())
}
async fn diagnostic_capture_detail(
    State(engine): State<Engine>,
    Path(request_id): Path<String>,
) -> Response {
    // A selected record can approach the configured capture limit. Keep the
    // lock/read and serde allocation off the async runtime worker so one large
    // detail request cannot stall index refreshes or other Admin endpoints.
    match tokio::task::spawn_blocking(move || engine.diagnostic_capture_detail_json(&request_id))
        .await
    {
        Ok(Ok(Some(body))) => crate::engine::json_bytes_response(StatusCode::OK, body),
        Ok(Ok(None)) => error(StatusCode::NOT_FOUND, "capture_not_found", "未找到抓包请求"),
        Ok(Err(encode_error)) => {
            tracing::error!(%encode_error, "诊断捕获详情 JSON 编码失败");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "capture_detail_encode_failed",
                "诊断捕获详情编码失败",
            )
        }
        Err(join_error) => {
            tracing::error!(%join_error, "诊断捕获详情读取任务异常");
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "capture_detail_unavailable",
                "诊断捕获详情读取任务未能完成，请稍后重试",
            )
        }
    }
}

/// 按记录流式编码并使用有界 channel 背压。默认是源数据；只有调用方主动
/// 选择 `privacy=redacted` 才生成脱敏副本。raw 仍要求显式风险确认。
async fn diagnostic_capture_export(
    State(engine): State<Engine>,
    Query(query): Query<DiagnosticCaptureExportQuery>,
) -> Response {
    sumpter_engine::diagnostic_export::export(engine.shared().clone(), query).await
}
async fn set_diagnostic_capture(
    State(engine): State<Engine>,
    axum::Json(body): axum::Json<DiagnosticCaptureBody>,
) -> Response {
    if body.enabled && body.max_bytes == Some(0) {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_capture_capacity",
            "maxBytes 必须大于 0",
        );
    };
    engine.set_diagnostic_capture(body.enabled, body.max_bytes);
    json_ok(&engine.diagnostic_capture_index())
}
async fn clear_diagnostic_capture(State(engine): State<Engine>) -> Response {
    match engine.clear_diagnostic_capture() {
        Ok(()) => json_ok(&json!({"cleared":true})),
        Err(message) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "diagnostic_capture_clear_failed",
            &message,
        ),
    }
}

async fn not_found() -> Response {
    error(StatusCode::NOT_FOUND, "not_found", "unknown admin endpoint")
}

fn json_ok(body: &Value) -> Response {
    crate::engine::json_response(StatusCode::OK, body)
}

type JsonPayload<T> = Result<Json<T>, JsonRejection>;

#[allow(clippy::result_large_err)]
fn require_json<T>(payload: JsonPayload<T>) -> Result<T, Response> {
    payload.map(|Json(value)| value).map_err(|rejection| {
        error(
            StatusCode::BAD_REQUEST,
            "invalid_json",
            &rejection.to_string(),
        )
    })
}

fn error(status: StatusCode, code: &str, message: &str) -> Response {
    crate::engine::error_response(status, &[("error", code), ("message", message)]).into_response()
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use sumpter_core::config::AppConfig;
    use sumpter_core::config_store::ConfigDir;
    use sumpter_core::events::ClientKind;
    use sumpter_engine::boundary::EngineCapabilities;

    fn test_engine() -> Engine {
        Engine::new(
            AppConfig::bootstrap().normalized(),
            None,
            Arc::new(crate::outbound::ReqwestTransport::new()),
            "test-control-token".into(),
        )
    }

    #[tokio::test]
    async fn config_save_requires_control_token_and_current_generation() {
        let root = std::env::temp_dir().join(format!(
            "sumpter-macos-config-save-{}",
            rand::random::<u64>()
        ));
        let dir = ConfigDir::new(root.clone());
        let config = AppConfig::bootstrap().normalized();
        let _ = dir.save_config(&config).unwrap();
        let engine = Engine::new(
            config.clone(),
            Some(dir.clone()),
            Arc::new(crate::outbound::ReqwestTransport::new()),
            "synthetic-control-token".into(),
        );
        let generation = engine.generation();
        let (address, server) = crate::server::serve_router(
            admin_router(engine.clone()),
            "127.0.0.1:0".parse().unwrap(),
        )
        .await
        .unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut changed = config.clone();
        changed.retry.max_500_retries = 2;
        let body = json!({"expectedGeneration":generation,"config":changed}).to_string();
        let url = format!("http://{address}/admin/config");
        assert_eq!(
            client
                .put(&url)
                .header("content-type", "application/json")
                .body(body.clone())
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(dir.load_config().unwrap(), config);
        let response = client
            .put(&url)
            .header("content-type", "application/json")
            .header("x-control-token", "synthetic-control-token")
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let ack: Value = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
        assert_eq!(ack["generation"], engine.generation());
        assert_eq!(dir.load_config().unwrap(), changed);
        let conflict = client
            .put(&url)
            .header("content-type", "application/json")
            .header("x-control-token", "synthetic-control-token")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        assert_eq!(dir.load_config().unwrap(), changed);
        server.abort();
        let _ = server.await;
        drop(engine);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn request_size_admin_accepts_body_above_default_limit() {
        let (address, server) = crate::server::serve_router(
            admin_router(test_engine()),
            "127.0.0.1:0".parse().unwrap(),
        )
        .await
        .unwrap();
        let mut body = vec![b' '; 2 * 1024 * 1024 + 1];
        body.extend_from_slice(br#"{"enabled":false}"#);
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .put(format!("http://{address}/admin/diagnostic-capture"))
            .header("x-control-token", "test-control-token")
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
        assert_eq!(body["enabled"], false);
        server.abort();
        let _ = server.await;
    }

    /// sticky-clear:loopback + token 门禁之下的运维动作;空库走 200 空计数,
    /// 真实清除链路由 engine 集成测试覆盖。
    #[tokio::test]
    async fn project_sticky_clear_rejects_bad_token_and_empty_project_id() {
        let root = std::env::temp_dir().join(format!(
            "sumpter-macos-admin-sticky-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let engine = Engine::new(
            AppConfig::bootstrap().normalized(),
            Some(ConfigDir::new(root.clone())),
            Arc::new(crate::outbound::ReqwestTransport::new()),
            "sticky-control-token".into(),
        );
        let (address, server) = crate::server::serve_router(
            admin_router(engine),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        )
        .await
        .unwrap();
        let client = reqwest::Client::new();
        let url = format!("http://{address}/admin/runtime/projects/sticky-clear");

        let bad_token = client
            .post(&url)
            .header("x-control-token", "wrong-token")
            .header("content-type", "application/json")
            .body(r#"{"projectID":"sha256:abc"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(bad_token.status(), StatusCode::FORBIDDEN);

        let empty_id = client
            .post(&url)
            .header("x-control-token", "sticky-control-token")
            .header("content-type", "application/json")
            .body(r#"{"projectID":"  "}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(empty_id.status(), StatusCode::BAD_REQUEST);
        let body: serde_json::Value =
            serde_json::from_slice(&empty_id.bytes().await.unwrap()).unwrap();
        assert_eq!(body["error"], "project_id_required");

        let ok = client
            .post(&url)
            .header("x-control-token", "sticky-control-token")
            .header("content-type", "application/json")
            .body(r#"{"projectID":"sha256:synthetic"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(&ok.bytes().await.unwrap()).unwrap();
        assert_eq!(body["cleared"], 0);
        assert_eq!(body["matched"], 0);

        server.abort();
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn session_sticky_clear_rejects_bad_token_and_empty_session_id() {
        let root = std::env::temp_dir().join(format!(
            "sumpter-macos-admin-sticky-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let engine = Engine::new(
            AppConfig::bootstrap().normalized(),
            Some(ConfigDir::new(root.clone())),
            Arc::new(crate::outbound::ReqwestTransport::new()),
            "sticky-control-token".into(),
        );
        let (address, server) = crate::server::serve_router(
            admin_router(engine),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        )
        .await
        .unwrap();
        let client = reqwest::Client::new();
        let url = format!("http://{address}/admin/runtime/sessions/sticky-clear");

        let bad_token = client
            .post(&url)
            .header("x-control-token", "wrong-token")
            .header("content-type", "application/json")
            .body(r#"{"sessionID":"sha256:abc"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(bad_token.status(), StatusCode::FORBIDDEN);

        let empty_id = client
            .post(&url)
            .header("x-control-token", "sticky-control-token")
            .header("content-type", "application/json")
            .body(r#"{"sessionID":"  "}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(empty_id.status(), StatusCode::BAD_REQUEST);
        let body: serde_json::Value =
            serde_json::from_slice(&empty_id.bytes().await.unwrap()).unwrap();
        assert_eq!(body["error"], "session_id_required");

        for body in [
            r#"{}"#,
            r#"{"sessionID":"unidentified_session"}"#,
            "invalid-json",
        ] {
            let response = client
                .post(&url)
                .header("content-type", "application/json")
                .header("x-control-token", "sticky-control-token")
                .body(body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }

        let ok = client
            .post(&url)
            .header("x-control-token", "sticky-control-token")
            .header("content-type", "application/json")
            .body(r#"{"sessionID":"sha256:synthetic"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(&ok.bytes().await.unwrap()).unwrap();
        assert_eq!(body["cleared"], 0);
        assert_eq!(body["matched"], 0);

        server.abort();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn admin_access_requires_loopback_and_the_exact_control_token() {
        let engine = test_engine();
        let mut headers = HeaderMap::new();
        headers.insert("x-control-token", "test-control-token".parse().unwrap());
        assert!(
            admin_access_error(
                &engine,
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 12345),
                &headers,
            )
            .is_none()
        );
        assert_eq!(
            admin_access_error(
                &engine,
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), 12345),
                &headers,
            )
            .map(|value| value.0),
            Some("loopback_only")
        );
        headers.insert("x-control-token", "wrong-token".parse().unwrap());
        assert_eq!(
            admin_access_error(
                &engine,
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 12345),
                &headers,
            )
            .map(|value| value.0),
            Some("bad_token")
        );
    }

    #[tokio::test]
    async fn admin_events_include_notify_client_kind() {
        let root = std::env::temp_dir().join(format!(
            "sumpter-macos-admin-events-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let engine = Engine::new(
            AppConfig::bootstrap().normalized(),
            Some(ConfigDir::new(root.clone())),
            Arc::new(crate::outbound::ReqwestTransport::new()),
            "events-control-token".into(),
        );
        let (address, server) = crate::server::serve_router(
            admin_router(engine.clone()),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        )
        .await
        .unwrap();
        let client = reqwest::Client::new();
        let response = client
            .get(format!("http://{address}/admin/events"))
            .header("x-control-token", "events-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut stream = response.bytes_stream();

        EngineCapabilities::publish_platform_notice(
            &engine,
            PlatformNotice::Notify {
                client_kind: ClientKind::Codex,
                kind: "stop".into(),
                hook_event: Some("Stop".into()),
                title: "Codex CLI · 回合完成".into(),
                message: "Codex CLI 主回合已完成".into(),
                sound: None,
                category: Some("turn_completed".into()),
                priority: Some("normal".into()),
                action_id: None,
                session_id: Some("session-1".into()),
                cwd: None,
            },
        );
        let chunk = tokio::time::timeout(Duration::from_secs(1), stream.next())
            .await
            .expect("SSE notify should arrive")
            .expect("SSE stream should stay open")
            .expect("SSE chunk should be readable");
        let text = String::from_utf8_lossy(&chunk);
        assert!(text.contains("event: notify"), "{text}");
        assert!(text.contains("\"clientKind\":\"codex\""), "{text}");
        assert!(text.contains("\"hookEvent\":\"Stop\""), "{text}");
        assert!(text.contains("Codex CLI 主回合已完成"), "{text}");

        server.abort();
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn runtime_api_v1_replaces_legacy_contract() {
        let root = std::env::temp_dir().join(format!(
            "sumpter-macos-admin-runtime-v1-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let engine = Engine::new(
            AppConfig::bootstrap().normalized(),
            Some(ConfigDir::new(root.clone())),
            Arc::new(crate::outbound::ReqwestTransport::new()),
            "runtime-control-token".into(),
        );
        engine.flush_diagnostic_capture().unwrap();
        let (address, server) = crate::server::serve_router(
            admin_router(engine),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        )
        .await
        .unwrap();
        let client = reqwest::Client::new();
        let base = format!("http://{address}");

        let export_without_token = client
            .get(format!("{base}/admin/diagnostic-capture/export"))
            .send()
            .await
            .unwrap();
        assert_eq!(export_without_token.status(), StatusCode::FORBIDDEN);
        let export = client
            .get(format!(
                "{base}/admin/diagnostic-capture/export?scope=all&format=json&privacy=redacted"
            ))
            .header("x-control-token", "runtime-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(export.status(), StatusCode::OK);
        assert_eq!(
            export
                .headers()
                .get("content-disposition")
                .and_then(|value| value.to_str().ok()),
            Some("attachment; filename=\"sumpter-diagnostic-all-redacted.json\"")
        );
        assert_eq!(
            export
                .headers()
                .get("cache-control")
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            export
                .headers()
                .get("x-content-type-options")
                .and_then(|value| value.to_str().ok()),
            Some("nosniff")
        );
        let exported: Value = serde_json::from_slice(&export.bytes().await.unwrap()).unwrap();
        assert_eq!(exported["records"], json!([]));

        let missing_token = client
            .get(format!("{base}/admin/runtime/summary"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing_token.status(), StatusCode::FORBIDDEN);

        let summary = client
            .get(format!("{base}/admin/runtime/summary"))
            .header("x-control-token", "runtime-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(summary.status(), StatusCode::OK);
        let summary: Value = serde_json::from_slice(&summary.bytes().await.unwrap()).unwrap();
        assert_eq!(summary["apiVersion"], 1);
        assert_eq!(summary["storage"]["backend"], "sqlite");
        assert_eq!(summary["inFlightEvents"], json!([]));
        assert!(summary.get("responsesWebSocketConnections").is_none());

        let events = client
            .get(format!("{base}/admin/runtime/events?limit=50"))
            .header("x-control-token", "runtime-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(events.status(), StatusCode::OK);
        let events: Value = serde_json::from_slice(&events.bytes().await.unwrap()).unwrap();
        assert_eq!(events["cursorValid"], true);

        let page = client
            .get(format!(
                "{base}/admin/runtime/events?view=page&page=1&pageSize=25"
            ))
            .header("x-control-token", "runtime-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        let page: Value = serde_json::from_slice(&page.bytes().await.unwrap()).unwrap();
        assert_eq!(page["apiVersion"], 3);
        assert_eq!(page["totalCount"], 0);
        assert_eq!(page["pageSize"], 25);
        assert!(page["snapshotChangeSeq"].as_i64().is_some());
        let token = format!(
            "snapshotSeq={}&snapshotChangeSeq={}&historyGeneration={}",
            page["snapshotSeq"], page["snapshotChangeSeq"], page["historyGeneration"]
        );
        for suffix in [
            format!("events?view=page&page=2&{token}"),
            format!("errors?page=1&{token}"),
            format!("projects?page=1&{token}"),
            format!("trends?range=24h&{token}"),
            format!("export/estimate?scope=events&format=jsonl&privacy=redacted&{token}"),
        ] {
            let response = client
                .get(format!("{base}/admin/runtime/{suffix}"))
                .header("x-control-token", "runtime-control-token")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{suffix}");
        }
        let old_token = client
            .get(format!(
                "{base}/admin/runtime/events?view=page&snapshotSeq={}&historyGeneration={}",
                page["snapshotSeq"], page["historyGeneration"]
            ))
            .header("x-control-token", "runtime-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(old_token.status(), StatusCode::CONFLICT);

        let mixed_cursor = client
            .get(format!(
                "{base}/admin/runtime/events?view=page&beforeSeq=10"
            ))
            .header("x-control-token", "runtime-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(mixed_cursor.status(), StatusCode::BAD_REQUEST);

        for path in [
            "/admin/runtime/trends?range=24h",
            "/admin/runtime/errors?page=1&pageSize=25",
            "/admin/runtime/projects?page=1&pageSize=25",
            "/admin/runtime/sessions?page=1&pageSize=25",
            "/admin/runtime/storage",
            "/admin/runtime/retention",
            "/admin/runtime/pricing",
            "/admin/runtime/export/estimate?scope=events&format=jsonl&privacy=redacted",
        ] {
            let response = client
                .get(format!("{base}{path}"))
                .header("x-control-token", "runtime-control-token")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            if path == "/admin/runtime/storage" {
                let storage: Value =
                    serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
                assert_eq!(storage["schemaVersion"], 5);
                assert_eq!(storage["retainedEvents"], 0);
                assert_eq!(storage["completedEvents"], 0);
                assert_eq!(storage["inFlightEvents"], 0);
                assert_eq!(storage["payloadBytes"], 0);
                assert!(storage["minSeq"].is_null());
                assert!(storage["earliestTimestamp"].is_null());
            } else if path == "/admin/runtime/pricing" {
                let pricing: Value =
                    serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
                assert_eq!(pricing["officialCatalog"]["source"], "builtin");
                assert!(
                    pricing["officialCatalog"]["modelCount"]
                        .as_u64()
                        .unwrap_or(0)
                        >= 30
                );
            }
        }

        let retention_update = client
            .put(format!("{base}/admin/runtime/retention"))
            .header("x-control-token", "runtime-control-token")
            .header("content-type", "application/json")
            .body(
                serde_json::to_vec(&json!({
                    "expectedRevision": 1,
                    "maxEvents": 100000
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(retention_update.status(), StatusCode::BAD_REQUEST);
        let retention_error: Value =
            serde_json::from_slice(&retention_update.bytes().await.unwrap()).unwrap();
        assert_eq!(retention_error["error"], "invalid_json");

        let retention_update = client
            .put(format!("{base}/admin/runtime/retention"))
            .header("x-control-token", "runtime-control-token")
            .header("content-type", "application/json")
            .body(
                serde_json::to_vec(&json!({
                    "expectedRevision": 1,
                    "maxAgeDays": 30,
                    "storageLimitBytes": 8388608
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(retention_update.status(), StatusCode::OK);
        let retention_update: Value =
            serde_json::from_slice(&retention_update.bytes().await.unwrap()).unwrap();
        assert_eq!(retention_update["revision"], 2);
        assert_eq!(retention_update["maxAgeDays"], 30);
        assert_eq!(retention_update["storageLimitBytes"], 8_388_608);
        assert!(retention_update.get("maxEvents").is_none());

        let pricing_update = client
            .put(format!("{base}/admin/runtime/pricing"))
            .header("x-control-token", "runtime-control-token")
            .header("content-type", "application/json")
            .body(
                serde_json::to_vec(&json!({
                    "expectedRevision": 1,
                    "currency": "USD",
                    "prices": [{
                        "endpointID": "ep-custom",
                        "modelKey": "claude-sonnet-4-6",
                        "effectiveFrom": 0.0,
                        "inputPerMillionMicros": 2_500_000,
                        "outputPerMillionMicros": 12_000_000,
                        "tiers": [{
                            "aboveInputTokens": 200_000,
                            "inputPerMillionMicros": 5_000_000,
                            "outputPerMillionMicros": 18_000_000
                        }]
                    }]
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(pricing_update.status(), StatusCode::OK);
        let pricing_update: Value =
            serde_json::from_slice(&pricing_update.bytes().await.unwrap()).unwrap();
        assert_eq!(pricing_update["revision"], 2);
        let pricing_readback: Value = serde_json::from_slice(
            &client
                .get(format!("{base}/admin/runtime/pricing"))
                .header("x-control-token", "runtime-control-token")
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(pricing_readback["prices"][0]["endpointID"], "ep-custom");
        assert_eq!(
            pricing_readback["prices"][0]["tiers"][0]["aboveInputTokens"],
            200_000
        );

        let missing_chain = client
            .get(format!("{base}/admin/runtime/request-chain"))
            .header("x-control-token", "runtime-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(missing_chain.status(), StatusCode::BAD_REQUEST);

        let stored_without_confirmation = client
            .get(format!(
                "{base}/admin/runtime/export?scope=events&format=csv&privacy=stored"
            ))
            .header("x-control-token", "runtime-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(
            stored_without_confirmation.status(),
            StatusCode::BAD_REQUEST
        );

        let runtime_export = client
            .get(format!(
                "{base}/admin/runtime/export?scope=events&format=jsonl&privacy=redacted"
            ))
            .header("x-control-token", "runtime-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(runtime_export.status(), StatusCode::OK);
        assert_eq!(
            runtime_export
                .headers()
                .get("cache-control")
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            runtime_export
                .headers()
                .get("x-sumpter-row-count")
                .and_then(|value| value.to_str().ok()),
            Some("0")
        );
        assert!(runtime_export.bytes().await.unwrap().is_empty());

        let Query(request_query) = Query::<RuntimeEventsQuery>::try_from_uri(
            &"/runtime/events?requestID=request-wire&beforeSeq=9&afterChangeSeq=3&limit=50"
                .parse()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(request_query.request_id.as_deref(), Some("request-wire"));
        assert_eq!(request_query.before_seq, Some(9));
        assert_eq!(request_query.after_change_seq, Some(3));

        let Query(decimal_query) = Query::<RuntimeEventsQuery>::try_from_uri(
            &"/runtime/events?from=809539200.0&to=809539260.0"
                .parse()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(decimal_query.from, Some(809539200.0));
        assert_eq!(decimal_query.to, Some(809539260.0));

        let missing_detail = client
            .get(format!("{base}/admin/runtime/events/missing"))
            .header("x-control-token", "runtime-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(missing_detail.status(), StatusCode::NOT_FOUND);

        let one_hour_range = client
            .get(format!("{base}/admin/runtime/analytics?range=1h"))
            .header("x-control-token", "runtime-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(one_hour_range.status(), StatusCode::OK);

        let missing_session_delete = client
            .delete(format!("{base}/admin/runtime/session"))
            .header("x-control-token", "runtime-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(missing_session_delete.status(), StatusCode::BAD_REQUEST);
        let missing_session_export = client
            .get(format!("{base}/admin/runtime/session/export"))
            .header("x-control-token", "runtime-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(missing_session_export.status(), StatusCode::BAD_REQUEST);

        let unknown_session_delete = client
            .delete(format!(
                "{base}/admin/runtime/session?sessionID=missing-session"
            ))
            .header("x-control-token", "runtime-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(unknown_session_delete.status(), StatusCode::NOT_FOUND);
        let unknown_session_export = client
            .get(format!(
                "{base}/admin/runtime/session/export?sessionID=missing-session"
            ))
            .header("x-control-token", "runtime-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(unknown_session_export.status(), StatusCode::NOT_FOUND);

        for (method, path) in [
            (reqwest::Method::GET, "/admin/runtime"),
            (reqwest::Method::POST, "/admin/reset-stats"),
        ] {
            let response = client
                .request(method, format!("{base}{path}"))
                .header("x-control-token", "runtime-control-token")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }

        let reset = client
            .post(format!("{base}/admin/runtime/reset"))
            .header("x-control-token", "runtime-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(reset.status(), StatusCode::OK);
        let reset: Value = serde_json::from_slice(&reset.bytes().await.unwrap()).unwrap();
        assert_eq!(reset["resetGeneration"], 1);

        let recreate = client
            .post(format!("{base}/admin/runtime/recreate"))
            .header("x-control-token", "runtime-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(recreate.status(), StatusCode::OK);
        let recreate: Value = serde_json::from_slice(&recreate.bytes().await.unwrap()).unwrap();
        assert_eq!(recreate["reset"], true);
        assert_eq!(recreate["recreated"], true);
        assert_eq!(recreate["resetGeneration"], 2);

        server.abort();
        let _ = std::fs::remove_dir_all(root);
    }
}
