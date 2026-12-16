//! Shared Axum router builders for the runtime query/mutation endpoints and
//! the shared diagnostics/model-catalog endpoints.
//!
//! Both adapters extract `sumpter_engine::Engine` via `FromRef<S>` so all 25
//! `/runtime/*` routes and the 7 `/provider-models`, `/model-catalog/status`,
//! and `/diagnostic-capture*` routes are wired once in `sumpter-admin` instead
//! of duplicating ~50 handler wrappers per platform adapter.

use axum::Router;
use axum::extract::rejection::QueryRejection;
use axum::extract::{FromRef, Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{delete, get, post};
use sumpter_engine::diagnostic_export::DiagnosticCaptureExportQuery;
use sumpter_engine::engine::Engine;

use crate::diagnostics::{
    self, DiagnosticCaptureBody, DiagnosticCaptureDetailQuery, ProviderModelsBody,
    ProviderModelsQuery,
};
use crate::http::{JsonPayload, api_error};
use crate::runtime::{
    self, ProjectStickyBody, RuntimeAnalyticsQuery, RuntimeCleanupPayload, RuntimeEventsQuery,
    RuntimeExportQuery, RuntimeFacetsQuery, RuntimePagedQuery, RuntimePricingPayload,
    RuntimeRequestChainQuery, RuntimeRetentionPayload, RuntimeSessionQuery, RuntimeTrendQuery,
    SessionStickyBody,
};

fn p(prefix: &str, suffix: &str) -> String {
    format!("{prefix}{suffix}")
}

/// Mount all shared runtime statistics, query, export, pricing, retention,
/// sticky-clear, cleanup, reset, and shared diagnostic-capture / catalog routes
/// under `prefix` (e.g. `""` when nested under `/admin/api`, or `"/admin"` on
/// macOS).
///
/// If an adapter needs a platform-specific override for one route (for example,
/// macOS `POST /admin/runtime/recreate` auto-starting the listener), pass
/// `include_recreate = false` and register that route on the outer router.
pub fn shared_admin_routes<S>(prefix: &str, include_recreate: bool) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    Engine: FromRef<S>,
{
    let mut router = Router::new()
        .route(&p(prefix, "/runtime/summary"), get(h_runtime_summary))
        .route(&p(prefix, "/runtime/events"), get(h_runtime_events))
        .route(
            &p(prefix, "/runtime/events/{id}"),
            get(h_runtime_event_detail),
        )
        .route(
            &p(prefix, "/runtime/request-chain"),
            get(h_runtime_request_chain),
        )
        .route(&p(prefix, "/runtime/analytics"), get(h_runtime_analytics))
        .route(&p(prefix, "/runtime/facets"), get(h_runtime_facets))
        .route(&p(prefix, "/runtime/trends"), get(h_runtime_trends))
        .route(&p(prefix, "/runtime/errors"), get(h_runtime_errors))
        .route(&p(prefix, "/runtime/dimensions"), get(h_runtime_dimensions))
        .route(&p(prefix, "/runtime/projects"), get(h_runtime_projects))
        .route(&p(prefix, "/runtime/sessions"), get(h_runtime_sessions))
        .route(&p(prefix, "/runtime/storage"), get(h_runtime_storage))
        .route(
            &p(prefix, "/runtime/retention"),
            get(h_runtime_retention).put(h_runtime_retention_update),
        )
        .route(
            &p(prefix, "/runtime/pricing"),
            get(h_runtime_pricing).put(h_runtime_pricing_update),
        )
        .route(
            &p(prefix, "/runtime/pricing/sync"),
            post(h_runtime_pricing_sync),
        )
        .route(
            &p(prefix, "/runtime/export/estimate"),
            get(h_runtime_export_estimate),
        )
        .route(&p(prefix, "/runtime/export"), get(h_runtime_export))
        .route(
            &p(prefix, "/runtime/session"),
            delete(h_delete_runtime_session),
        )
        .route(
            &p(prefix, "/runtime/session/export"),
            get(h_export_runtime_session),
        )
        .route(
            &p(prefix, "/runtime/projects/sticky-clear"),
            post(h_clear_project_sticky),
        )
        .route(
            &p(prefix, "/runtime/sessions/sticky-clear"),
            post(h_clear_runtime_session_sticky),
        )
        .route(
            &p(prefix, "/runtime/cleanup/preview"),
            post(h_runtime_cleanup_preview),
        )
        .route(&p(prefix, "/runtime/cleanup"), post(h_runtime_cleanup))
        .route(&p(prefix, "/runtime/reset"), post(h_reset_runtime))
        .route(
            &p(prefix, "/provider-models"),
            get(h_provider_models_get).post(h_provider_models_post),
        )
        .route(
            &p(prefix, "/model-catalog/status"),
            get(h_model_catalog_status).post(h_model_catalog_refresh),
        )
        .route(
            &p(prefix, "/diagnostic-capture"),
            get(h_diagnostic_capture)
                .put(h_set_diagnostic_capture)
                .delete(h_clear_diagnostic_capture),
        )
        .route(
            &p(prefix, "/diagnostic-capture/export"),
            get(h_diagnostic_capture_export),
        )
        .route(
            &p(prefix, "/diagnostic-capture/{request_id}"),
            get(h_diagnostic_capture_detail),
        );
    if include_recreate {
        router = router.route(&p(prefix, "/runtime/recreate"), post(h_recreate_runtime));
    }
    router
}

async fn h_runtime_summary(State(engine): State<Engine>) -> Response {
    runtime::runtime_summary(&engine).await
}

async fn h_runtime_events(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeEventsQuery>,
) -> Response {
    runtime::runtime_events(&engine, query).await
}

async fn h_runtime_event_detail(State(engine): State<Engine>, Path(id): Path<String>) -> Response {
    runtime::runtime_event_detail(&engine, &id).await
}

async fn h_runtime_request_chain(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeRequestChainQuery>,
) -> Response {
    runtime::runtime_request_chain(&engine, query).await
}

async fn h_runtime_facets(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeFacetsQuery>,
) -> Response {
    runtime::runtime_facets(&engine, query).await
}

async fn h_runtime_trends(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeTrendQuery>,
) -> Response {
    runtime::runtime_trends(&engine, query).await
}

async fn h_runtime_errors(
    State(engine): State<Engine>,
    Query(query): Query<RuntimePagedQuery>,
) -> Response {
    runtime::runtime_errors(&engine, query).await
}

async fn h_runtime_projects(
    State(engine): State<Engine>,
    Query(query): Query<RuntimePagedQuery>,
) -> Response {
    runtime::runtime_projects(&engine, query).await
}

async fn h_runtime_sessions(
    State(engine): State<Engine>,
    Query(query): Query<RuntimePagedQuery>,
) -> Response {
    runtime::runtime_sessions(&engine, query).await
}

async fn h_runtime_dimensions(
    State(engine): State<Engine>,
    Query(query): Query<RuntimePagedQuery>,
) -> Response {
    runtime::runtime_dimensions(&engine, query).await
}

async fn h_runtime_storage(State(engine): State<Engine>) -> Response {
    runtime::runtime_storage(&engine).await
}

async fn h_runtime_retention(State(engine): State<Engine>) -> Response {
    runtime::runtime_retention(&engine).await
}

async fn h_runtime_cleanup_preview(
    State(engine): State<Engine>,
    payload: JsonPayload<RuntimeCleanupPayload>,
) -> Response {
    runtime::runtime_cleanup_preview(&engine, payload).await
}

async fn h_runtime_cleanup(
    State(engine): State<Engine>,
    payload: JsonPayload<RuntimeCleanupPayload>,
) -> Response {
    runtime::runtime_cleanup(&engine, payload).await
}

async fn h_runtime_retention_update(
    State(engine): State<Engine>,
    payload: JsonPayload<RuntimeRetentionPayload>,
) -> Response {
    runtime::runtime_retention_update(&engine, payload).await
}

async fn h_runtime_pricing(State(engine): State<Engine>) -> Response {
    runtime::runtime_pricing(&engine).await
}

async fn h_runtime_pricing_update(
    State(engine): State<Engine>,
    payload: JsonPayload<RuntimePricingPayload>,
) -> Response {
    runtime::runtime_pricing_update(&engine, payload).await
}

async fn h_runtime_pricing_sync(State(engine): State<Engine>) -> Response {
    runtime::runtime_pricing_sync(&engine).await
}

async fn h_runtime_export_estimate(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeExportQuery>,
) -> Response {
    runtime::runtime_export_estimate(&engine, query).await
}

async fn h_runtime_export(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeExportQuery>,
) -> Response {
    runtime::runtime_export(&engine, query).await
}

async fn h_runtime_analytics(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeAnalyticsQuery>,
) -> Response {
    runtime::runtime_analytics(&engine, query).await
}

async fn h_delete_runtime_session(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeSessionQuery>,
) -> Response {
    runtime::delete_runtime_session(&engine, query).await
}

async fn h_export_runtime_session(
    State(engine): State<Engine>,
    Query(query): Query<RuntimeSessionQuery>,
) -> Response {
    runtime::export_runtime_session(&engine, query).await
}

async fn h_clear_project_sticky(
    State(engine): State<Engine>,
    payload: JsonPayload<ProjectStickyBody>,
) -> Response {
    runtime::clear_project_sticky(&engine, payload).await
}

async fn h_clear_runtime_session_sticky(
    State(engine): State<Engine>,
    payload: JsonPayload<SessionStickyBody>,
) -> Response {
    runtime::clear_runtime_session_sticky(&engine, payload).await
}

async fn h_reset_runtime(State(engine): State<Engine>) -> Response {
    runtime::reset_runtime(&engine).await
}

async fn h_recreate_runtime(State(engine): State<Engine>) -> Response {
    runtime::recreate_runtime(&engine).await
}

async fn h_provider_models_get(
    State(engine): State<Engine>,
    query: Result<Query<ProviderModelsQuery>, QueryRejection>,
) -> Response {
    diagnostics::provider_models_get(&engine, query).await
}

async fn h_provider_models_post(
    State(engine): State<Engine>,
    payload: JsonPayload<ProviderModelsBody>,
) -> Response {
    diagnostics::provider_models_post(&engine, payload).await
}

async fn h_model_catalog_status(State(engine): State<Engine>) -> Response {
    diagnostics::model_catalog_status(&engine).await
}

async fn h_model_catalog_refresh(State(engine): State<Engine>) -> Response {
    diagnostics::model_catalog_refresh(&engine).await
}

async fn h_diagnostic_capture(State(engine): State<Engine>) -> Response {
    diagnostics::diagnostic_capture(&engine).await
}

async fn h_diagnostic_capture_detail(
    State(engine): State<Engine>,
    Path(request_id): Path<String>,
    query: Result<Query<DiagnosticCaptureDetailQuery>, QueryRejection>,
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
    diagnostics::diagnostic_capture_detail_with_query(&engine, &request_id, query).await
}

async fn h_diagnostic_capture_export(
    State(engine): State<Engine>,
    Query(query): Query<DiagnosticCaptureExportQuery>,
) -> Response {
    diagnostics::diagnostic_capture_export(&engine, query).await
}

async fn h_set_diagnostic_capture(
    State(engine): State<Engine>,
    payload: JsonPayload<DiagnosticCaptureBody>,
) -> Response {
    diagnostics::set_diagnostic_capture(&engine, payload).await
}

async fn h_clear_diagnostic_capture(State(engine): State<Engine>) -> Response {
    diagnostics::clear_diagnostic_capture(&engine).await
}
