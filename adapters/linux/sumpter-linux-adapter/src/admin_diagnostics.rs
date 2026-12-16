use super::{AdminState, json_ok};
#[cfg(test)]
use axum::extract::Query;
use axum::extract::State;
use axum::response::Response;
use serde_json::json;
#[cfg(test)]
use sumpter_engine::diagnostic_export::DiagnosticCaptureExportQuery;
#[cfg(test)]
pub(super) use sumpter_engine::diagnostic_export::{
    DiagnosticCaptureFormat, parse_diagnostic_capture_format,
};
#[cfg(test)]
pub(super) use sumpter_engine::diagnostic_redaction::{
    redact_body_text, redact_capture_value, redact_url_query,
};

pub(crate) async fn diagnostics(State(state): State<AdminState>) -> Response {
    let config = state.inner.engine.config();
    let proxy = state.inner.proxy.status().await;
    let warnings = sumpter_admin::diagnostics::structured_warnings(&config);
    json_ok(&json!({
        "version": env!("CARGO_PKG_VERSION"),
        "uptimeSeconds": state.inner.engine.uptime_seconds(),
        "configPath": state.inner.config_dir.config_path().to_string_lossy(),
        "webRoot": state.inner.web_root.as_ref().map(|path| path.to_string_lossy().to_string()),
        "generation": state.inner.engine.generation(),
        "adminListener": {
            "host": state.inner.admin_listen.host,
            "port": state.inner.admin_listen.port,
        },
        "proxyListener": {"host": config.listener.host, "port": config.listener.port, "httpsPort": config.listener.https_port()},
        "proxyRunning": proxy.running,
        "warnings": warnings,
        "lastError": state.inner.engine.last_error(),
        "statsWritable": state.inner.engine.stats_writable(),
        "journalctlCommand": state.inner.systemd_scope.journalctl_command(),
        "systemdScope": state.inner.systemd_scope.as_str(),
    }))
}

#[cfg(test)]
#[path = "../../../../tests/contracts/diagnostic_redaction.rs"]
mod diagnostic_redaction_tests;

#[cfg(test)]
fn diagnostic_test_state(dir: sumpter_core::config_store::ConfigDir) -> AdminState {
    let engine = crate::engine::Engine::new(
        sumpter_core::config::AppConfig::bootstrap().normalized(),
        Some(dir.clone()),
        std::sync::Arc::new(crate::outbound::ReqwestTransport::new()),
    );
    AdminState::new(
        engine.clone(),
        super::ProxySupervisor::new(engine),
        dir,
        None,
        super::AdminListen::default(),
        super::AdminAuth::password(b"synthetic-test-password").unwrap(),
    )
}

#[cfg(test)]
async fn diagnostic_capture_export(
    State(state): State<AdminState>,
    Query(query): Query<DiagnosticCaptureExportQuery>,
) -> Response {
    sumpter_admin::diagnostics::diagnostic_capture_export(state.inner.engine.shared(), query).await
}
