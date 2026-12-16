use super::{AdminState, api_error, json_ok};
use crate::health;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{Value, json};
pub(crate) use sumpter_admin::http::{JsonPayload, require_json};
#[cfg(test)]
pub(crate) use sumpter_admin::runtime::RuntimeEventsQuery;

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
