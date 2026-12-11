use super::{AdminState, api_error, json_ok};
use crate::health;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{Value, json};
pub(crate) use sumpter_admin::http::{JsonPayload, require_json};
pub(crate) use sumpter_admin::runtime::{
    ProjectStickyBody, RuntimeAnalyticsQuery, RuntimeCleanupPayload, RuntimeEventsQuery,
    RuntimeExportQuery, RuntimeFacetsQuery, RuntimePagedQuery, RuntimePricingPayload,
    RuntimeRequestChainQuery, RuntimeRetentionPayload, RuntimeSessionQuery, RuntimeTrendQuery,
    SessionStickyBody,
};

pub(crate) async fn status(State(state): State<AdminState>) -> Response {
    let config = state.inner.engine.config();
    let snapshot = state.inner.engine.runtime_snapshot();
    let proxy = state.inner.proxy.status().await;
    let health = health::evaluate(&snapshot.recent_events, proxy.running);
    json_ok(&json!({
        "running": proxy.running && state.inner.engine.runtime_database_issue().is_none(),
        "runtimeDatabaseIssue": state.inner.engine.runtime_database_issue(),
        "daemonRunning": true,
        "runtimeApiVersion": 1,
        "state": proxy.state,
        "version": env!("CARGO_PKG_VERSION"),
        "generation": state.inner.engine.generation(),
        "uptimeSeconds": state.inner.engine.uptime_seconds(),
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
            "clientRequests": snapshot.client_requests,
            "clientSuccesses": snapshot.client_successes,
            "clientFailures": snapshot.client_failures,
            "upstreamAttempts": snapshot.upstream_attempts,
            "failovers": snapshot.failovers,
        },
        "health": health,
        "lastError": state.inner.engine.last_error(),
    }))
}

pub(crate) async fn proxy_start(
    State(state): State<AdminState>,
    payload: JsonPayload<Value>,
) -> Response {
    if let Err(response) = require_json(payload) {
        return response;
    }
    match state.inner.proxy.start().await {
        Ok(proxy) => {
            state.inner.engine.set_last_error(None);
            json_ok(&json!({"proxy": proxy, "running": true}))
        }
        Err(message) => {
            state.inner.engine.set_last_error(Some(message.clone()));
            api_error(StatusCode::CONFLICT, "proxy_start_failed", &message)
        }
    }
}

pub(crate) async fn proxy_stop(
    State(state): State<AdminState>,
    payload: JsonPayload<Value>,
) -> Response {
    if let Err(response) = require_json(payload) {
        return response;
    }
    let proxy = state.inner.proxy.stop().await;
    json_ok(&json!({"proxy": proxy, "running": false}))
}

pub(crate) async fn runtime_summary(State(state): State<AdminState>) -> Response {
    sumpter_admin::runtime::runtime_summary(state.inner.engine.shared()).await
}

pub(crate) async fn runtime_events(
    State(state): State<AdminState>,
    Query(query): Query<RuntimeEventsQuery>,
) -> Response {
    sumpter_admin::runtime::runtime_events(state.inner.engine.shared(), query).await
}

pub(crate) async fn runtime_event_detail(
    State(state): State<AdminState>,
    Path(id): Path<String>,
) -> Response {
    sumpter_admin::runtime::runtime_event_detail(state.inner.engine.shared(), &id).await
}

pub(crate) async fn runtime_request_chain(
    State(state): State<AdminState>,
    Query(query): Query<RuntimeRequestChainQuery>,
) -> Response {
    sumpter_admin::runtime::runtime_request_chain(state.inner.engine.shared(), query).await
}

pub(crate) async fn runtime_facets(
    State(state): State<AdminState>,
    Query(query): Query<RuntimeFacetsQuery>,
) -> Response {
    sumpter_admin::runtime::runtime_facets(state.inner.engine.shared(), query).await
}

pub(crate) async fn runtime_trends(
    State(state): State<AdminState>,
    Query(query): Query<RuntimeTrendQuery>,
) -> Response {
    sumpter_admin::runtime::runtime_trends(state.inner.engine.shared(), query).await
}

pub(crate) async fn runtime_errors(
    State(state): State<AdminState>,
    Query(query): Query<RuntimePagedQuery>,
) -> Response {
    sumpter_admin::runtime::runtime_errors(state.inner.engine.shared(), query).await
}

pub(crate) async fn runtime_projects(
    State(state): State<AdminState>,
    Query(query): Query<RuntimePagedQuery>,
) -> Response {
    sumpter_admin::runtime::runtime_projects(state.inner.engine.shared(), query).await
}

pub(crate) async fn runtime_sessions(
    State(state): State<AdminState>,
    Query(query): Query<RuntimePagedQuery>,
) -> Response {
    sumpter_admin::runtime::runtime_sessions(state.inner.engine.shared(), query).await
}

pub(crate) async fn runtime_dimensions(
    State(state): State<AdminState>,
    Query(query): Query<RuntimePagedQuery>,
) -> Response {
    sumpter_admin::runtime::runtime_dimensions(state.inner.engine.shared(), query).await
}

pub(crate) async fn runtime_storage(State(state): State<AdminState>) -> Response {
    sumpter_admin::runtime::runtime_storage(state.inner.engine.shared()).await
}

pub(crate) async fn runtime_retention(State(state): State<AdminState>) -> Response {
    sumpter_admin::runtime::runtime_retention(state.inner.engine.shared()).await
}

pub(crate) async fn runtime_cleanup_preview(
    State(state): State<AdminState>,
    payload: JsonPayload<RuntimeCleanupPayload>,
) -> Response {
    sumpter_admin::runtime::runtime_cleanup_preview(state.inner.engine.shared(), payload).await
}

pub(crate) async fn runtime_cleanup(
    State(state): State<AdminState>,
    payload: JsonPayload<RuntimeCleanupPayload>,
) -> Response {
    sumpter_admin::runtime::runtime_cleanup(state.inner.engine.shared(), payload).await
}

pub(crate) async fn runtime_retention_update(
    State(state): State<AdminState>,
    payload: JsonPayload<RuntimeRetentionPayload>,
) -> Response {
    sumpter_admin::runtime::runtime_retention_update(state.inner.engine.shared(), payload).await
}

pub(crate) async fn runtime_pricing(State(state): State<AdminState>) -> Response {
    sumpter_admin::runtime::runtime_pricing(state.inner.engine.shared()).await
}

pub(crate) async fn runtime_pricing_update(
    State(state): State<AdminState>,
    payload: JsonPayload<RuntimePricingPayload>,
) -> Response {
    sumpter_admin::runtime::runtime_pricing_update(state.inner.engine.shared(), payload).await
}

pub(crate) async fn runtime_pricing_sync(State(state): State<AdminState>) -> Response {
    sumpter_admin::runtime::runtime_pricing_sync(state.inner.engine.shared()).await
}

pub(crate) async fn runtime_export_estimate(
    State(state): State<AdminState>,
    Query(query): Query<RuntimeExportQuery>,
) -> Response {
    sumpter_admin::runtime::runtime_export_estimate(state.inner.engine.shared(), query).await
}

pub(crate) async fn runtime_export(
    State(state): State<AdminState>,
    Query(query): Query<RuntimeExportQuery>,
) -> Response {
    sumpter_admin::runtime::runtime_export(state.inner.engine.shared(), query).await
}

pub(crate) async fn runtime_analytics(
    State(state): State<AdminState>,
    Query(query): Query<RuntimeAnalyticsQuery>,
) -> Response {
    sumpter_admin::runtime::runtime_analytics(state.inner.engine.shared(), query).await
}

pub(crate) async fn delete_runtime_session(
    State(state): State<AdminState>,
    Query(query): Query<RuntimeSessionQuery>,
) -> Response {
    sumpter_admin::runtime::delete_runtime_session(state.inner.engine.shared(), query).await
}

pub(crate) async fn export_runtime_session(
    State(state): State<AdminState>,
    Query(query): Query<RuntimeSessionQuery>,
) -> Response {
    sumpter_admin::runtime::export_runtime_session(state.inner.engine.shared(), query).await
}

pub(crate) async fn clear_project_sticky(
    State(state): State<AdminState>,
    payload: JsonPayload<ProjectStickyBody>,
) -> Response {
    sumpter_admin::runtime::clear_project_sticky(state.inner.engine.shared(), payload).await
}

pub(crate) async fn clear_runtime_session_sticky(
    State(state): State<AdminState>,
    payload: JsonPayload<SessionStickyBody>,
) -> Response {
    sumpter_admin::runtime::clear_runtime_session_sticky(state.inner.engine.shared(), payload).await
}

pub(crate) async fn reset_runtime(State(state): State<AdminState>) -> Response {
    sumpter_admin::runtime::reset_runtime(state.inner.engine.shared()).await
}

pub(crate) async fn recreate_runtime(State(state): State<AdminState>) -> Response {
    sumpter_admin::runtime::recreate_runtime(state.inner.engine.shared()).await
}
