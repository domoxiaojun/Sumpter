//! Shared model catalog, provider models discovery, warnings, and
//! diagnostic capture handlers across adapters.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::Query;
use axum::extract::rejection::QueryRejection;
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};
use sumpter_core::config::AppConfig;
use sumpter_engine::diagnostic_export::{DiagnosticCaptureExportQuery, export};
use sumpter_engine::engine::{Engine, json_bytes_response};
use sumpter_engine::model_catalog::ProviderCatalogFetcher;

use crate::http::{JsonPayload, api_error, json_ok, require_json};

pub fn structured_warnings(config: &AppConfig) -> Vec<Value> {
    sumpter_core::warnings::evaluate(config)
        .into_iter()
        .map(|message| json!({"level": "warning", "message": message}))
        .collect()
}

pub async fn model_catalog_status(engine: &Engine) -> Response {
    let status = engine.model_catalog_status().await;
    let config = engine.config();
    json_ok(&json!({
        "providerCatalog": status,
        "modelDetails": engine.catalog_details(),
        "remoteMetadata": status.remote_metadata,
        "endpoints": config.endpoints.iter().map(|endpoint| json!({
            "endpointID": endpoint.id,
            "enabled": endpoint.enabled,
            "status": endpoint.catalog.as_ref().map(|catalog| catalog.status.clone()).unwrap_or_default(),
            "modelCount": endpoint.catalog.as_ref().map(|catalog| catalog.models.len()).unwrap_or(0),
            "source": endpoint.catalog.as_ref().map(|catalog| catalog.source.clone()).unwrap_or_default(),
            "updatedAt": endpoint.catalog.as_ref().map(|catalog| catalog.updated_at.clone()).unwrap_or_default(),
            "attemptedAt": engine.endpoint_catalog_attempted_at(&endpoint.id),
            "error": endpoint.catalog.as_ref().map(|catalog| catalog.error.clone()).unwrap_or_default(),
        })).collect::<Vec<_>>(),
    }))
}

pub async fn model_catalog_refresh(engine: &Engine) -> Response {
    engine.refresh_model_catalog_now().await;
    model_catalog_status(engine).await
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderModelsBody {
    #[serde(rename = "endpointID", alias = "endpointId")]
    endpoint_id: String,
}

#[derive(Debug, Deserialize)]
pub struct ProviderModelsQuery {
    #[serde(rename = "endpoint", alias = "endpointID", alias = "endpointId")]
    endpoint_id: String,
}

pub async fn provider_models_get(
    engine: &Engine,
    query: Result<Query<ProviderModelsQuery>, QueryRejection>,
) -> Response {
    let Query(query) = match query {
        Ok(value) => value,
        Err(rejection) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_query",
                &rejection.to_string(),
            );
        }
    };
    provider_models_for_endpoint(engine, &query.endpoint_id).await
}

pub async fn provider_models_post(
    engine: &Engine,
    payload: JsonPayload<ProviderModelsBody>,
) -> Response {
    let body = match require_json(payload) {
        Ok(body) => body,
        Err(response) => return response,
    };
    provider_models_for_endpoint(engine, &body.endpoint_id).await
}

pub async fn provider_models_for_endpoint(engine: &Engine, endpoint_id: &str) -> Response {
    let config = engine.config();
    let Some(endpoint) = config.endpoint(endpoint_id).cloned() else {
        return api_error(StatusCode::NOT_FOUND, "endpoint_not_found", endpoint_id);
    };
    let snapshot = ProviderCatalogFetcher::fetch(&endpoint).await;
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
        Err(message) => api_error(StatusCode::BAD_GATEWAY, "models_fetch_failed", &message),
    }
}

#[derive(Debug, Deserialize)]
pub struct DiagnosticCaptureBody {
    enabled: bool,
    #[serde(rename = "maxBytes")]
    max_bytes: Option<usize>,
}

pub async fn diagnostic_capture(engine: &Engine) -> Response {
    json_ok(&engine.diagnostic_capture_index())
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticCaptureDetailQuery {
    pub privacy: Option<String>,
    #[serde(default)]
    pub confirm_raw: bool,
}

pub async fn diagnostic_capture_detail(engine: &Engine, request_id: &str) -> Response {
    diagnostic_capture_detail_with_query(
        engine,
        request_id,
        DiagnosticCaptureDetailQuery::default(),
    )
    .await
}

pub async fn diagnostic_capture_detail_with_query(
    engine: &Engine,
    request_id: &str,
    query: DiagnosticCaptureDetailQuery,
) -> Response {
    let privacy = query.privacy.as_deref().unwrap_or("redacted");
    let raw = match privacy {
        "redacted" => false,
        "raw" if query.confirm_raw => true,
        "raw" => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "raw_capture_confirmation_required",
                "raw 详情必须显式确认 confirmRaw=true",
            );
        }
        _ => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_capture_privacy",
                "privacy 只允许 redacted 或 raw",
            );
        }
    };
    let engine = engine.clone();
    let request_id = request_id.to_owned();
    let res = tokio::task::spawn_blocking(move || {
        if raw {
            engine.diagnostic_capture_detail_json(&request_id)
        } else {
            engine.diagnostic_capture_detail_redacted_json(&request_id)
        }
    })
    .await;
    match res {
        Ok(Ok(Some(body))) => {
            let mut resp = json_bytes_response(StatusCode::OK, body);
            resp.headers_mut().insert(
                axum::http::header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static("no-store"),
            );
            resp.headers_mut().insert(
                axum::http::HeaderName::from_static("x-sumpter-privacy"),
                axum::http::HeaderValue::from_static(if raw { "raw" } else { "redacted" }),
            );
            resp
        }
        Ok(Ok(None)) => api_error(StatusCode::NOT_FOUND, "capture_not_found", "未找到抓包请求"),
        Ok(Err(error)) => {
            tracing::error!(%error, "诊断捕获详情 JSON 编码失败");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "capture_detail_encode_failed",
                "诊断捕获详情编码失败",
            )
        }
        Err(error) => {
            tracing::error!(%error, "诊断捕获详情读取任务异常");
            api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "capture_detail_unavailable",
                "诊断捕获详情读取任务未能完成，请稍后重试",
            )
        }
    }
}

pub async fn diagnostic_capture_export(
    engine: &Engine,
    query: DiagnosticCaptureExportQuery,
) -> Response {
    export(engine.clone(), query).await
}

pub async fn set_diagnostic_capture(
    engine: &Engine,
    payload: JsonPayload<DiagnosticCaptureBody>,
) -> Response {
    let body = match require_json(payload) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if body.enabled && body.max_bytes == Some(0) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_capture_capacity",
            "maxBytes 必须大于 0",
        );
    }
    engine.set_diagnostic_capture(body.enabled, body.max_bytes);
    json_ok(&engine.diagnostic_capture_index())
}

pub async fn clear_diagnostic_capture(engine: &Engine) -> Response {
    match engine.clear_diagnostic_capture() {
        Ok(()) => json_ok(&json!({"cleared": true})),
        Err(message) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "diagnostic_capture_clear_failed",
            &message,
        ),
    }
}
