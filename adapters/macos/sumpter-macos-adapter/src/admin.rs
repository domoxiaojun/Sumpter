//! admin API(sumpterd 专属,SwiftUI 壳的控制通道)。
//! 鉴权:**loopback + `X-Control-Token`**(值同 `.control_token`);非环回一律 403。
//! 端点镜像 schema v5,设计参考 PLAN.md §5。

use std::convert::Infallible;

#[cfg(test)]
#[path = "../../../../tests/contracts/provider_catalog.rs"]
mod provider_catalog_contract;
use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::extract::rejection::QueryRejection;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::Response;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::routing::{get, post};
use bytes::Bytes;
use serde::Deserialize;
use serde_json::json;

use crate::engine::{Engine, EngineNotice};
use crate::health;
use sumpter_admin::diagnostics::{
    self, DiagnosticCaptureBody, ProviderModelsBody, ProviderModelsQuery,
};
pub use sumpter_admin::http::validate_config;
use sumpter_admin::http::{
    JsonPayload, api_error, json_ok, require_json, require_optional_json_object,
};
use sumpter_admin::runtime::{
    self, ProjectStickyBody, RuntimeAnalyticsQuery, RuntimeCleanupPayload, RuntimeEventsQuery,
    RuntimeExportQuery, RuntimeFacetsQuery, RuntimePagedQuery, RuntimePricingPayload,
    RuntimeRequestChainQuery, RuntimeRetentionPayload, RuntimeSessionQuery, RuntimeTrendQuery,
    SessionStickyBody, admin_sse_event, sse_notice_payload,
};
use sumpter_engine::PlatformNotice;

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyStatus {
    pub running: bool,
    pub state: &'static str,
    pub host: Option<String>,
    pub port: Option<u16>,
}

struct ProxyRuntime {
    task: Option<crate::server::ServerHandle>,
    local: Option<SocketAddr>,
    tls: Option<sumpter_engine::inbound_tls::LoadedTls>,
    https_local: Option<SocketAddr>,
}

#[derive(Clone)]
pub struct ProxySupervisor {
    engine: Engine,
    runtime: std::sync::Arc<tokio::sync::Mutex<ProxyRuntime>>,
}

impl ProxySupervisor {
    pub fn new(engine: Engine) -> Self {
        Self {
            engine,
            runtime: std::sync::Arc::new(tokio::sync::Mutex::new(ProxyRuntime {
                task: None,
                local: None,
                tls: None,
                https_local: None,
            })),
        }
    }

    fn listener_address(config: &sumpter_core::config::AppConfig) -> Result<SocketAddr, String> {
        if !(0..=65535).contains(&config.listener.port) {
            return Err(format!("invalid port: {}", config.listener.port));
        }
        Ok(crate::server::bind_address(
            &config.listener.host,
            config.listener.port as u16,
        ))
    }

    pub async fn status(&self) -> ProxyStatus {
        let mut runtime = self.runtime.lock().await;
        Self::discard_finished(&mut runtime);
        Self::snapshot(&runtime)
    }

    pub async fn start(&self) -> Result<ProxyStatus, String> {
        if let Some(issue) = self.engine.runtime_database_issue() {
            return Err(issue.message);
        }
        let mut runtime = self.runtime.lock().await;
        Self::discard_finished(&mut runtime);
        if runtime.task.is_some() {
            return Ok(Self::snapshot(&runtime));
        }
        let config = self.engine.config();
        let address = Self::listener_address(&config)?;
        let https = sumpter_engine::inbound_tls::prepare_https(address, &config.listener)
            .map_err(|error| error.to_string())?;
        let tls = https.as_ref().map(|(_, tls)| tls.clone());
        let listeners = sumpter_engine::inbound_tls::bind_proxy_listeners(address, https)
            .await
            .map_err(|error| format!("proxy 监听失败 {address}: {error}"))?;
        let (local, https_local) = listeners.addresses().map_err(|error| error.to_string())?;
        runtime.local = Some(local);
        runtime.https_local = https_local;
        runtime.tls = tls;
        runtime.task = Some(crate::server::serve_bound_proxy(
            crate::server::router(self.engine.clone()),
            listeners,
        ));
        let status = Self::snapshot(&runtime);
        self.publish(&status);
        Ok(status)
    }

    pub async fn stop_graceful(&self, drain_timeout: std::time::Duration) -> ProxyStatus {
        let mut runtime = self.runtime.lock().await;
        if let Some(task) = runtime.task.take() {
            task.shutdown_graceful(drain_timeout).await;
        }
        runtime.local = None;
        runtime.https_local = None;
        runtime.tls = None;
        let status = Self::snapshot(&runtime);
        self.publish(&status);
        status
    }

    /// 同步内存或新提交配置对应的 HTTP/HTTPS listener（含重叠端口先停后起及失败回滚）。
    pub async fn apply_config(
        &self,
        config: sumpter_core::config::AppConfig,
    ) -> Result<(String, Vec<String>, ProxyStatus), String> {
        let desired = Self::listener_address(&config)?;
        let https = sumpter_engine::inbound_tls::prepare_https(desired, &config.listener)
            .map_err(|error| error.to_string())?;
        let desired_https = https.as_ref().map(|(address, _)| *address);
        let tls = https.as_ref().map(|(_, tls)| tls.clone());
        let mut runtime = self.runtime.lock().await;
        Self::discard_finished(&mut runtime);
        if runtime.task.is_none() && self.engine.runtime_database_issue().is_none() {
            let listeners = sumpter_engine::inbound_tls::bind_proxy_listeners(desired, https)
                .await
                .map_err(|error| format!("proxy 监听失败: {error}"))?;
            let (local, https_local) = listeners.addresses().map_err(|error| error.to_string())?;
            let (generation, warnings) = self.engine.replace_config(config);
            runtime.local = Some(local);
            runtime.https_local = https_local;
            runtime.tls = tls;
            runtime.task = Some(crate::server::serve_bound_proxy(
                crate::server::router(self.engine.clone()),
                listeners,
            ));
            let status = Self::snapshot(&runtime);
            self.publish(&status);
            return Ok((generation, warnings, status));
        }
        let rebind = runtime.task.is_some()
            && (runtime.local.map(|addr| {
                (
                    addr.ip(),
                    desired.port() != 0 && addr.port() != desired.port(),
                )
            }) != Some((desired.ip(), false))
                || runtime.https_local != desired_https
                || !sumpter_engine::inbound_tls::same_tls(runtime.tls.as_ref(), tls.as_ref()));
        if !rebind {
            let (generation, warnings) = self.engine.replace_config(config);
            return Ok((generation, warnings, Self::snapshot(&runtime)));
        }
        let previous_http = runtime.local;
        let previous_https = runtime.https_local.zip(runtime.tls.clone());
        let overlap = [Some(desired), desired_https]
            .into_iter()
            .flatten()
            .any(|next| {
                [runtime.local, runtime.https_local]
                    .into_iter()
                    .flatten()
                    .any(|previous| previous.port() == next.port())
            });
        if overlap {
            if let Some(task) = runtime.task.take() {
                task.shutdown().await;
            }
            runtime.local = None;
            runtime.https_local = None;
        }
        let listeners = match sumpter_engine::inbound_tls::bind_proxy_listeners(desired, https)
            .await
        {
            Ok(listeners) => listeners,
            Err(error) => {
                let mut message = format!("新 proxy 监听失败: {error}");
                if overlap && let Some(address) = previous_http {
                    match sumpter_engine::inbound_tls::bind_proxy_listeners(address, previous_https)
                        .await
                    {
                        Ok(listeners) => {
                            let (local, https_local) =
                                listeners.addresses().map_err(|error| error.to_string())?;
                            runtime.local = Some(local);
                            runtime.https_local = https_local;
                            runtime.task = Some(crate::server::serve_bound_proxy(
                                crate::server::router(self.engine.clone()),
                                listeners,
                            ));
                            message.push_str("；旧 HTTP/HTTPS listener 已恢复");
                        }
                        Err(restore) => {
                            message.push_str(&format!("；旧 listener 恢复失败: {restore}"))
                        }
                    }
                }
                self.publish(&Self::snapshot(&runtime));
                return Err(message);
            }
        };
        let (local, https_local) = listeners.addresses().map_err(|error| error.to_string())?;
        let (generation, warnings) = self.engine.replace_config(config);
        let task =
            crate::server::serve_bound_proxy(crate::server::router(self.engine.clone()), listeners);
        if let Some(previous) = runtime.task.replace(task) {
            previous.shutdown().await;
        }
        runtime.local = Some(local);
        runtime.https_local = https_local;
        runtime.tls = tls;
        let status = Self::snapshot(&runtime);
        self.publish(&status);
        Ok((generation, warnings, status))
    }

    /// 同步磁盘监控或 `/__reload` 已经更新到 `Engine` 的当前配置对应的 listener 绑定。
    pub async fn sync_active_config(&self) -> Result<(), String> {
        let config = self.engine.config().as_ref().clone();
        let desired = Self::listener_address(&config)?;
        let https = sumpter_engine::inbound_tls::prepare_https(desired, &config.listener)
            .map_err(|error| error.to_string())?;
        let desired_https = https.as_ref().map(|(address, _)| *address);
        let tls = https.as_ref().map(|(_, tls)| tls.clone());
        let runtime = self.runtime.lock().await;
        let needs_change = match runtime.task.as_ref() {
            None => self.engine.runtime_database_issue().is_none(),
            Some(task) if task.is_finished() => self.engine.runtime_database_issue().is_none(),
            Some(_) => {
                runtime.local.map(|addr| {
                    (
                        addr.ip(),
                        desired.port() != 0 && addr.port() != desired.port(),
                    )
                }) != Some((desired.ip(), false))
                    || runtime.https_local != desired_https
                    || !sumpter_engine::inbound_tls::same_tls(runtime.tls.as_ref(), tls.as_ref())
            }
        };
        drop(runtime);
        if needs_change {
            self.apply_config(config).await.map(|_| ())?;
        }
        Ok(())
    }

    /// 监听 `ConfigReloaded`（覆盖 `config_watch` 与 `/__reload`），自动热重绑数据面端口/TLS。
    pub fn spawn_notice_sync(&self) -> tokio::task::JoinHandle<()> {
        let supervisor = self.clone();
        let shutdown = self.engine.shutdown_token();
        let mut rx = self.engine.subscribe();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    received = rx.recv() => match received {
                        Ok(EngineNotice::ConfigReloaded { .. })
                        | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            if let Err(error) = supervisor.sync_active_config().await {
                                supervisor.engine.set_last_error(Some(error));
                            }
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        })
    }

    fn discard_finished(runtime: &mut ProxyRuntime) {
        if runtime.task.as_ref().is_some_and(|task| task.is_finished()) {
            runtime.task = None;
            runtime.local = None;
            runtime.https_local = None;
            runtime.tls = None;
        }
    }

    fn snapshot(runtime: &ProxyRuntime) -> ProxyStatus {
        let running = runtime.task.is_some();
        ProxyStatus {
            running,
            state: if running { "running" } else { "stopped" },
            host: runtime.local.map(|address| address.ip().to_string()),
            port: runtime.local.map(|address| address.port()),
        }
    }

    fn publish(&self, status: &ProxyStatus) {
        self.engine
            .publish_proxy_state(status.running, status.host.clone(), status.port);
    }
}

pub fn admin_router(engine: Engine) -> Router {
    build_admin_router(engine, None)
}

pub fn admin_router_with_proxy(engine: Engine, proxy: ProxySupervisor) -> Router {
    build_admin_router(engine, Some(proxy))
}

fn build_admin_router(engine: Engine, proxy: Option<ProxySupervisor>) -> Router {
    let mut router = Router::new()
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
        .with_state(engine);
    if let Some(proxy) = proxy {
        router = router.layer(axum::Extension(proxy));
    }
    router
}

/// loopback + token 双门禁。
async fn guard(
    State(engine): State<Engine>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    request: Request<Body>,
    next: axum::middleware::Next,
) -> Response {
    if let Some((code, message)) = admin_access_error(&engine, remote, request.headers()) {
        return api_error(StatusCode::FORBIDDEN, code, message);
    }
    next.run(request).await
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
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
        .is_some_and(|value| constant_time_eq(value.as_bytes(), engine.control_token().as_bytes()));
    (!token_ok).then_some(("bad_token", "X-Control-Token 缺失或不匹配"))
}

async fn status(
    State(engine): State<Engine>,
    proxy: Option<axum::Extension<ProxySupervisor>>,
) -> Response {
    let config = engine.config();
    let runtime = engine.runtime_snapshot();
    let db_ok = engine.runtime_database_issue().is_none();
    let proxy_status = match proxy {
        Some(axum::Extension(supervisor)) => Some(supervisor.status().await),
        None => None,
    };
    let running = db_ok && proxy_status.as_ref().is_none_or(|st| st.running);
    let health = health::evaluate(&runtime.recent_events, running);
    let active_port = proxy_status
        .as_ref()
        .and_then(|st| st.port)
        .map(i64::from)
        .unwrap_or(config.listener.port);
    json_ok(&json!({
        "running": running,
        "runtimeDatabaseIssue": engine.runtime_database_issue(),
        "runtimeApiVersion": 1,
        "generation": engine.generation(),
        "uptimeSeconds": engine.uptime_seconds(),
        "listener": {
            "httpsPort": config.listener.https_port(),
            "host": config.listener.host,
            "port": active_port,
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
    diagnostics::model_catalog_status(engine.shared()).await
}

async fn model_catalog_refresh(State(engine): State<Engine>) -> Response {
    diagnostics::model_catalog_refresh(engine.shared()).await
}

async fn runtime_summary(State(engine): State<Engine>) -> Response {
    runtime::runtime_summary(engine.shared()).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SaveConfigBody {
    expected_generation: String,
    config: serde_json::Value,
}

/// Running Apps save through the daemon so catalog refresh and UI edits share
/// one transaction. Offline App saves remain local, before a sidecar exists.
async fn save_config(
    State(engine): State<Engine>,
    proxy: Option<axum::Extension<ProxySupervisor>>,
    payload: JsonPayload<SaveConfigBody>,
) -> Response {
    let body = match require_json(payload) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let raw_config = body.config;
    let invalid = |message: String| (StatusCode::BAD_REQUEST, "invalid_config", message);
    if raw_config
        .get("schemaVersion")
        .and_then(serde_json::Value::as_u64)
        != Some(u64::from(sumpter_core::config::SCHEMA_VERSION))
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_config",
            &format!(
                "config.schemaVersion 必须显式为 {}",
                sumpter_core::config::SCHEMA_VERSION
            ),
        );
    }
    if let Err(message) = sumpter_core::config_store::validate_config_wire(&raw_config) {
        return api_error(StatusCode::BAD_REQUEST, "invalid_config", &message);
    }
    let decoded = match serde_json::from_value::<sumpter_core::config::AppConfig>(raw_config) {
        Ok(config) => config,
        Err(error) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_config",
                &format!("config 解码失败: {error}"),
            );
        }
    };
    let guard = engine.config_transaction().await;
    let engine_for_disk = engine.clone();
    let previous_config = engine.config().as_ref().clone();
    let prepared = tokio::task::spawn_blocking(move || {
        if body.expected_generation != engine_for_disk.generation() {
            return Err((
                StatusCode::CONFLICT,
                "generation_conflict",
                "配置已变化，请重新加载后保存".to_string(),
            ));
        }
        let config = decoded;
        validate_config(&config).map_err(invalid)?;
        sumpter_engine::inbound_tls::load_listener_tls(&config.listener)
            .map_err(|error| invalid(error.to_string()))?;
        let config = config.normalized();
        validate_config(&config).map_err(invalid)?;
        let dir = engine_for_disk.config_dir().ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "no_config_dir",
                "配置目录不可用".into(),
            )
        })?;
        engine_for_disk.shared().note_config_written_config(&config);
        let outcome = match dir.save_config(&config) {
            Ok(outcome) => outcome,
            Err(error) => {
                engine_for_disk.shared().clear_suppressed_config_hash();
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "config_write_failed",
                    error.to_string(),
                ));
            }
        };
        Ok((config, outcome.durability_warning(), dir))
    })
    .await;

    let (config, durability_warning, dir) = match prepared {
        Ok(Ok(tuple)) => tuple,
        Ok(Err((status, code, message))) => return api_error(status, code, &message),
        Err(join) => {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "config_write_failed",
                &join.to_string(),
            );
        }
    };

    let applied = if let Some(axum::Extension(supervisor)) = proxy {
        supervisor
            .apply_config(config)
            .await
            .map(|(generation, warnings, _)| (generation, warnings))
    } else {
        Ok(engine.replace_config(config))
    };

    match applied {
        Ok((generation, mut warnings)) => {
            drop(guard);
            engine.set_last_error(durability_warning.clone());
            if let Some(warning) = durability_warning {
                warnings.push(warning);
            }
            json_ok(&json!({"reloaded": true, "generation": generation, "warnings": warnings}))
        }
        Err(bind_error) => {
            let engine_rollback = engine.clone();
            let _ = tokio::task::spawn_blocking(move || {
                engine_rollback
                    .shared()
                    .note_config_written_config(&previous_config);
                let _ = dir.save_config(&previous_config);
            })
            .await;
            drop(guard);
            engine.set_last_error(Some(bind_error.clone()));
            api_error(StatusCode::CONFLICT, "listener_bind_failed", &bind_error)
        }
    }
}

async fn reload(
    State(engine): State<Engine>,
    proxy: Option<axum::Extension<ProxySupervisor>>,
    body: Bytes,
) -> Response {
    if let Err(response) = require_optional_json_object(&body) {
        return response;
    }
    match engine.reload_config().await {
        Ok((generation, warnings)) => {
            if let Some(axum::Extension(supervisor)) = proxy
                && let Err(bind_error) = supervisor.sync_active_config().await
            {
                engine.set_last_error(Some(bind_error.clone()));
                return api_error(StatusCode::CONFLICT, "listener_bind_failed", &bind_error);
            }
            engine.set_last_error(None);
            json_ok(&json!({
                "generation": generation,
                "warnings": warnings,
            }))
        }
        Err(message) => {
            engine.set_last_error(Some(message.clone()));
            api_error(StatusCode::CONFLICT, "reload_failed", &message)
        }
    }
}

async fn provider_models_get(
    State(engine): State<Engine>,
    query: Result<Query<ProviderModelsQuery>, QueryRejection>,
) -> Response {
    diagnostics::provider_models_get(engine.shared(), query).await
}

async fn provider_models(
    State(engine): State<Engine>,
    payload: JsonPayload<ProviderModelsBody>,
) -> Response {
    diagnostics::provider_models_post(engine.shared(), payload).await
}

async fn runtime_events(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeEventsQuery>,
) -> Response {
    runtime::runtime_events(engine.shared(), query).await
}

async fn runtime_event_detail(State(engine): State<Engine>, Path(id): Path<String>) -> Response {
    runtime::runtime_event_detail(engine.shared(), &id).await
}

async fn runtime_request_chain(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeRequestChainQuery>,
) -> Response {
    runtime::runtime_request_chain(engine.shared(), query).await
}

async fn runtime_facets(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeFacetsQuery>,
) -> Response {
    runtime::runtime_facets(engine.shared(), query).await
}

async fn runtime_trends(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeTrendQuery>,
) -> Response {
    runtime::runtime_trends(engine.shared(), query).await
}

async fn runtime_errors(
    State(engine): State<Engine>,
    Query(query): Query<RuntimePagedQuery>,
) -> Response {
    runtime::runtime_errors(engine.shared(), query).await
}

async fn runtime_projects(
    State(engine): State<Engine>,
    Query(query): Query<RuntimePagedQuery>,
) -> Response {
    runtime::runtime_projects(engine.shared(), query).await
}

async fn runtime_sessions(
    State(engine): State<Engine>,
    Query(query): Query<RuntimePagedQuery>,
) -> Response {
    runtime::runtime_sessions(engine.shared(), query).await
}

async fn runtime_dimensions(
    State(engine): State<Engine>,
    Query(query): Query<RuntimePagedQuery>,
) -> Response {
    runtime::runtime_dimensions(engine.shared(), query).await
}

async fn runtime_storage(State(engine): State<Engine>) -> Response {
    runtime::runtime_storage(engine.shared()).await
}

async fn runtime_retention(State(engine): State<Engine>) -> Response {
    runtime::runtime_retention(engine.shared()).await
}

async fn runtime_cleanup_preview(
    State(engine): State<Engine>,
    payload: JsonPayload<RuntimeCleanupPayload>,
) -> Response {
    runtime::runtime_cleanup_preview(engine.shared(), payload).await
}

async fn runtime_cleanup(
    State(engine): State<Engine>,
    payload: JsonPayload<RuntimeCleanupPayload>,
) -> Response {
    runtime::runtime_cleanup(engine.shared(), payload).await
}

async fn runtime_retention_update(
    State(engine): State<Engine>,
    payload: JsonPayload<RuntimeRetentionPayload>,
) -> Response {
    runtime::runtime_retention_update(engine.shared(), payload).await
}

async fn runtime_pricing(State(engine): State<Engine>) -> Response {
    runtime::runtime_pricing(engine.shared()).await
}

async fn runtime_pricing_update(
    State(engine): State<Engine>,
    payload: JsonPayload<RuntimePricingPayload>,
) -> Response {
    runtime::runtime_pricing_update(engine.shared(), payload).await
}

async fn runtime_pricing_sync(State(engine): State<Engine>) -> Response {
    runtime::runtime_pricing_sync(engine.shared()).await
}

async fn runtime_export_estimate(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeExportQuery>,
) -> Response {
    runtime::runtime_export_estimate(engine.shared(), query).await
}

async fn runtime_export(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeExportQuery>,
) -> Response {
    runtime::runtime_export(engine.shared(), query).await
}

async fn runtime_analytics(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeAnalyticsQuery>,
) -> Response {
    runtime::runtime_analytics(engine.shared(), query).await
}

async fn delete_runtime_session(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeSessionQuery>,
) -> Response {
    runtime::delete_runtime_session(engine.shared(), query).await
}

async fn export_runtime_session(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeSessionQuery>,
) -> Response {
    runtime::export_runtime_session(engine.shared(), query).await
}

async fn clear_project_sticky(
    State(engine): State<Engine>,
    payload: JsonPayload<ProjectStickyBody>,
) -> Response {
    runtime::clear_project_sticky(engine.shared(), payload).await
}

async fn clear_runtime_session_sticky(
    State(engine): State<Engine>,
    payload: JsonPayload<SessionStickyBody>,
) -> Response {
    runtime::clear_runtime_session_sticky(engine.shared(), payload).await
}

async fn reset_runtime(State(engine): State<Engine>) -> Response {
    runtime::reset_runtime(engine.shared()).await
}

async fn recreate_runtime(
    State(engine): State<Engine>,
    proxy: Option<axum::Extension<ProxySupervisor>>,
) -> Response {
    let response = runtime::recreate_runtime(engine.shared()).await;
    if response.status().is_success()
        && let Some(axum::Extension(supervisor)) = proxy
        && !supervisor.status().await.running
        && let Err(error) = supervisor.start().await
    {
        engine.set_last_error(Some(error.clone()));
        return api_error(StatusCode::CONFLICT, "proxy_start_failed", &error);
    }
    response
}

#[cfg(test)]
#[path = "../../../../tests/contracts/runtime_sse.rs"]
mod runtime_sse_contract;

/// SSE 事件流: runtime-change / notify / config-reloaded / stats-reset / config-migrated。
async fn events(
    State(engine): State<Engine>,
    graceful: Option<axum::Extension<sumpter_admin::server::GracefulShutdown>>,
) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
    let rx = engine.subscribe();
    let shutdown = graceful.map(|axum::Extension(g)| g.0);
    let initial_migration_notice = engine.migration_notice();
    let mut live_tick = tokio::time::interval(std::time::Duration::from_millis(400));
    live_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let stream = futures_util::stream::unfold(
        (initial_migration_notice, rx, live_tick, false),
        move |(mut initial_migration_notice, mut rx, mut live_tick, mut had_active_streams)| {
            let engine = engine.clone();
            let shutdown = shutdown.clone();
            async move {
                if shutdown.as_ref().is_some_and(|token| token.is_cancelled()) {
                    return None;
                }
                if let Some(notice) = initial_migration_notice.take() {
                    let event = SseEvent::default()
                        .event("config-migrated")
                        .data(serde_json::to_string(&notice).unwrap_or_else(|_| "null".into()));
                    return Some((
                        Ok::<_, Infallible>(event),
                        (initial_migration_notice, rx, live_tick, had_active_streams),
                    ));
                }
                loop {
                    tokio::select! {
                        biased;
                        _ = async {
                            if let Some(token) = &shutdown {
                                token.cancelled().await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        } => return None,
                        result = rx.recv() => match result {
                            Ok(notice) => {
                                let (name, data) = match notice {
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
                                    EngineNotice::ProxyState { .. } => continue,
                                    other => {
                                        let Some((name, data)) = sse_notice_payload(engine.shared(), other) else {
                                            continue;
                                        };
                                        (name, data)
                                    }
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
                                serde_json::to_value(&snapshot).unwrap_or_default(),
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
    let warnings = diagnostics::structured_warnings(&config);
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
    diagnostics::diagnostic_capture(engine.shared()).await
}

async fn diagnostic_capture_detail(
    State(engine): State<Engine>,
    Path(request_id): Path<String>,
    query: Result<Query<diagnostics::DiagnosticCaptureDetailQuery>, QueryRejection>,
) -> Response {
    let Query(query) = match query {
        Ok(q) => q,
        Err(rejection) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_query",
                &rejection.to_string(),
            );
        }
    };
    diagnostics::diagnostic_capture_detail_with_query(engine.shared(), &request_id, query).await
}

/// 按记录流式编码并使用有界 channel 背压。默认是源数据；只有调用方主动
/// 选择 `privacy=redacted` 才生成脱敏副本。raw 仍要求显式风险确认。
async fn diagnostic_capture_export(
    State(engine): State<Engine>,
    Query(query): Query<DiagnosticCaptureExportQuery>,
) -> Response {
    diagnostics::diagnostic_capture_export(engine.shared(), query).await
}

async fn set_diagnostic_capture(
    State(engine): State<Engine>,
    payload: JsonPayload<DiagnosticCaptureBody>,
) -> Response {
    diagnostics::set_diagnostic_capture(engine.shared(), payload).await
}

async fn clear_diagnostic_capture(State(engine): State<Engine>) -> Response {
    diagnostics::clear_diagnostic_capture(engine.shared()).await
}

async fn not_found() -> Response {
    api_error(StatusCode::NOT_FOUND, "not_found", "unknown admin endpoint")
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use serde_json::Value;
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
        server.shutdown().await;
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
        server.shutdown().await;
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

        server.shutdown().await;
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

        server.shutdown().await;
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

        server.shutdown().await;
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

        server.shutdown().await;
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn admin_contract_alignment_validates_config_diagnostics_reload_and_sse_events() {
        use sumpter_core::config::{FeatureRule, FeatureRuleMatch, FeatureRuleTarget};

        let root = std::env::temp_dir().join(format!(
            "sumpter-macos-admin-contract-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let dir = ConfigDir::new(root.clone());
        let mut config = AppConfig::bootstrap().normalized();
        config.listener.port = 18080;
        let _ = dir.save_config(&config).unwrap();
        let engine = Engine::new(
            config.clone(),
            Some(dir.clone()),
            Arc::new(crate::outbound::ReqwestTransport::new()),
            "contract-control-token".into(),
        );
        let generation = engine.generation();
        let (address, server) = crate::server::serve_router(
            admin_router(engine.clone()),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        )
        .await
        .unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://{address}");

        let mut invalid_config = config.clone();
        invalid_config.feature_rules.push(FeatureRule {
            enabled: true,
            id: "dangling-rule".into(),
            match_: FeatureRuleMatch::default(),
            name: "悬空分流测试".into(),
            target: FeatureRuleTarget {
                endpoint_id: Some("missing-endpoint".into()),
                effort: None,
                model: String::new(),
                protocol_override: None,
            },
        });
        let bad_save = client
            .put(format!("{base}/admin/config"))
            .header("x-control-token", "contract-control-token")
            .header("content-type", "application/json")
            .body(
                serde_json::to_string(
                    &json!({"expectedGeneration": generation, "config": invalid_config}),
                )
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(bad_save.status(), StatusCode::BAD_REQUEST);
        let bad_save_json: Value =
            serde_json::from_slice(&bad_save.bytes().await.unwrap()).unwrap();
        assert_eq!(bad_save_json["error"], "invalid_config");

        let bad_capture = client
            .put(format!("{base}/admin/diagnostic-capture"))
            .header("x-control-token", "contract-control-token")
            .header("content-type", "application/json")
            .body("{invalid")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_capture.status(), StatusCode::BAD_REQUEST);
        let bad_capture_json: Value =
            serde_json::from_slice(&bad_capture.bytes().await.unwrap()).unwrap();
        assert_eq!(bad_capture_json["error"], "invalid_json");

        let diag_res = client
            .get(format!("{base}/admin/diagnostics"))
            .header("x-control-token", "contract-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(diag_res.status(), StatusCode::OK);
        let diag_json: Value = serde_json::from_slice(&diag_res.bytes().await.unwrap()).unwrap();
        let warnings = diag_json["warnings"].as_array().expect("warnings array");
        assert!(!warnings.is_empty());
        assert_eq!(warnings[0]["level"], "warning");
        assert!(
            warnings[0]["message"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );

        let sse_response = client
            .get(format!("{base}/admin/events"))
            .header("x-control-token", "contract-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(sse_response.status(), StatusCode::OK);
        let mut sse_stream = sse_response.bytes_stream();

        let reload_bad = client
            .post(format!("{base}/admin/reload"))
            .header("x-control-token", "contract-control-token")
            .header("content-type", "application/json")
            .body("[]")
            .send()
            .await
            .unwrap();
        assert_eq!(reload_bad.status(), StatusCode::BAD_REQUEST);
        let reload_bad_json: Value =
            serde_json::from_slice(&reload_bad.bytes().await.unwrap()).unwrap();
        assert_eq!(reload_bad_json["error"], "invalid_json");

        let reload_empty = client
            .post(format!("{base}/admin/reload"))
            .header("x-control-token", "contract-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(reload_empty.status(), StatusCode::OK);

        let sse_chunk = tokio::time::timeout(Duration::from_secs(2), sse_stream.next())
            .await
            .expect("SSE config-reloaded should arrive")
            .expect("SSE stream open")
            .expect("SSE chunk readable");
        let sse_text = String::from_utf8_lossy(&sse_chunk);
        assert!(sse_text.contains("event: config-reloaded"), "{sse_text}");

        let reload_obj = client
            .post(format!("{base}/admin/reload"))
            .header("x-control-token", "contract-control-token")
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(reload_obj.status(), StatusCode::OK);

        std::fs::write(dir.config_path(), "{corrupt-json").unwrap();
        let reload_corrupt = client
            .post(format!("{base}/admin/reload"))
            .header("x-control-token", "contract-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(reload_corrupt.status(), StatusCode::CONFLICT);
        let reload_corrupt_json: Value =
            serde_json::from_slice(&reload_corrupt.bytes().await.unwrap()).unwrap();
        assert_eq!(reload_corrupt_json["error"], "reload_failed");

        let status_res = client
            .get(format!("{base}/admin/status"))
            .header("x-control-token", "contract-control-token")
            .send()
            .await
            .unwrap();
        assert_eq!(status_res.status(), StatusCode::OK);
        let status_json: Value =
            serde_json::from_slice(&status_res.bytes().await.unwrap()).unwrap();
        assert!(
            status_json["lastError"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );

        server.shutdown().await;
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn proxy_supervisor_recovers_after_runtime_recreate_and_live_rebinds_port() {
        let root = std::env::temp_dir().join(format!(
            "sumpter-macos-supervisor-{}",
            rand::random::<u64>()
        ));
        let dir = ConfigDir::new(root.clone());
        std::fs::create_dir_all(&root).unwrap();
        // Create a valid SQLite database with legacy schema_version=1 to simulate startup DB issue.
        let status = std::process::Command::new("sqlite3")
            .arg(root.join("runtime.sqlite3"))
            .arg(
                "CREATE TABLE runtime_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL); \
                 INSERT INTO runtime_meta(key, value) VALUES('schema_version', '1');",
            )
            .status()
            .expect("sqlite3 binary available on macOS");
        assert!(status.success());
        let mut config = AppConfig::bootstrap();
        config.listener.host = "127.0.0.1".into();
        config.listener.port = 0;
        let config = config.normalized();
        let _ = dir.save_config(&config).unwrap();

        let engine = Engine::new(
            config.clone(),
            Some(dir.clone()),
            Arc::new(crate::outbound::ReqwestTransport::new()),
            "sup-token".into(),
        );
        assert!(engine.runtime_database_issue().is_some());
        let proxy = ProxySupervisor::new(engine.clone());
        let (admin_addr, admin_srv) = crate::server::serve_router(
            admin_router_with_proxy(engine.clone(), proxy.clone()),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        )
        .await
        .unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://{admin_addr}");

        // Before recreate, status must truthfully report running=false.
        let st1_bytes = client
            .get(format!("{base}/admin/status"))
            .header("x-control-token", "sup-token")
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let st1: Value = serde_json::from_slice(&st1_bytes).unwrap();
        assert_eq!(st1["running"], false);

        // Recreating runtime database must automatically bind and start the proxy listener.
        let rec = client
            .post(format!("{base}/admin/runtime/recreate"))
            .header("x-control-token", "sup-token")
            .send()
            .await
            .unwrap();
        assert_eq!(rec.status(), StatusCode::OK);

        let st2_bytes = client
            .get(format!("{base}/admin/status"))
            .header("x-control-token", "sup-token")
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let st2: Value = serde_json::from_slice(&st2_bytes).unwrap();
        assert_eq!(st2["running"], true);
        let bound_port = st2["listener"]["port"].as_u64().unwrap();
        assert!(bound_port > 0);

        // Live-rebind to a specific ephemeral port via PUT /admin/config.
        let probe_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_port = probe_listener.local_addr().unwrap().port();
        drop(probe_listener);

        let mut next_cfg = engine.config().as_ref().clone();
        next_cfg.listener.port = i64::from(target_port);
        let save_res = client
            .put(format!("{base}/admin/config"))
            .header("x-control-token", "sup-token")
            .header("content-type", "application/json")
            .body(
                serde_json::to_string(&json!({
                    "expectedGeneration": engine.generation(),
                    "config": next_cfg,
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(save_res.status(), StatusCode::OK);
        assert_eq!(proxy.status().await.port, Some(target_port));

        let _ = proxy.stop_graceful(Duration::from_secs(1)).await;
        admin_srv.shutdown().await;
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(root);
    }
}
