//! HTTP ingress: envelope conversion, access checks, request classification,
//! body consumption and route preparation. Bodies remain lazy until authorized;
//! protocol-specific normalization preserves the existing transport contract.

use super::Engine;
use super::catalog::is_gemini_models_tree;
use super::catalog::is_local_models_path;
use super::catalog::local_models_response;
use super::context::ClientOut;
use super::context::INBOUND_REQUEST_CONTEXT;
use super::context::InboundRequestContext;
use super::context::bounded_request_method;
use super::context::bounded_request_path;
use super::context::detect_client_kind_for_path as detect_client_kind;
use super::context::header_value;
use super::context::inbound_auth_ok;
use super::context::observed_session_id;
use super::context::set_current_route_intent;
use super::http_response::error_response;
use super::http_response::json_response;
use super::http_response::method_not_allowed_response;
use super::payload::NativePassthroughFields;
use super::payload::apply_realtime_client_secret_session;
use super::payload::content_type_is_json;
use super::payload::content_type_is_multipart;
use super::payload::metadata_json_body_hint;
use super::payload::native_json_value_fields;
use super::payload::native_multipart_fields;
use super::payload::native_multipart_fields_with_default;
use super::payload::raw_body_model_hint;
use super::payload::raw_request_body_hint;
use super::payload::realtime_body_model;
use super::payload::realtime_body_model_hint;
use super::payload::rewrite_realtime_multipart_model;
use super::payload::valid_anthropic_messages_request;
use super::performance::{StageTimer, measure};
use super::protocol::RealtimeRouteIntent;
use super::protocol::body_indicates_codex_live;
use super::protocol::classify_realtime_intent;
use super::protocol::decoded_query_value;
use super::protocol::gemini_model_from_path;
use super::protocol::gemini_stream_path;
use super::protocol::is_gemini_session_path;
use super::protocol::is_openai_resource_tree;
use super::protocol::is_realtime_call_bootstrap_path;
use super::protocol::is_realtime_client_secret_path;
use super::protocol::is_resource_passthrough_kind;
use super::protocol::is_videos_lookup_path;
use super::protocol::native_passthrough_kind;
use super::protocol::path_without_query;
use super::protocol::realtime_call_path_error;
use super::protocol::realtime_client_secret_models_match;
use super::protocol::resolve_realtime_route_model;
use super::protocol::route_intent_for_path;
use super::protocol::source_format_for_passthrough;
use super::protocol::validate_realtime_call_target;
use crate::boundary::AccessDecision;
use crate::boundary::ControlRequestMeta;
use crate::boundary::PlatformRequest;
use crate::request_build;
use crate::request_build::PassthroughKind;
use axum::body::Body;
use axum::http::StatusCode;
use axum::http::{HeaderMap, Uri};
use axum::response::Response;
use serde_json::Value;
use serde_json::json;
use std::cell::RefCell;
use std::net::IpAddr;
use std::sync::Arc;
use sumpter_core::access;
use sumpter_core::bridge_gemini;
use sumpter_core::bridge_in;
use sumpter_core::bridge_in::ClientDialect;
use sumpter_core::config::AppConfig;
use sumpter_core::config::ProviderProtocol;
use sumpter_core::events::ClientDeclaredMetadata;
use sumpter_core::events::ClientKind;
use sumpter_core::events::CodexMetadata;
use sumpter_core::events::GrokMetadata;
use sumpter_core::events::message_tokens;
use sumpter_core::routing::RequestPurpose;
use sumpter_core::routing::RoutePlanner;
use sumpter_core::routing::RoutingRequest;
use sumpter_core::stream_terminal::SseDialect;

pub use crate::boundary::InboundRequest;

/// Return the request target including its query, defaulting to `/` for an
/// origin-form URI without a path-and-query component.
pub fn path_and_query(uri: &Uri) -> String {
    uri.path_and_query()
        .map(|value| value.as_str().to_string())
        .unwrap_or_else(|| "/".to_string())
}

/// Convert an HTTP header map to the legacy ordered pair representation used
/// by the protocol adapters.  Values are lossy-decoded exactly as the old
/// server facade did; no body bytes are touched here.
pub fn header_pairs(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_string(),
                String::from_utf8_lossy(value.as_bytes()).to_string(),
            )
        })
        .collect()
}

/// Default body limit. Live requests use their ingress policy snapshot.
pub const MAX_BODY_BYTES: usize = 256 * 1024 * 1024;
/// Gemini 入站的公共约束:模型操作必须 POST、凭据不能走 query。
/// 会话与辅助操作共用,避免两条路径的判定漂移。
fn gemini_request_error(method: &str, path_and_query: &str) -> Option<(i64, &'static str)> {
    let query = path_and_query
        .split_once('?')
        .map(|(_, query)| query)
        .unwrap_or("");
    if !method.eq_ignore_ascii_case("POST") {
        Some((405, "Gemini model operations require POST"))
    } else if decoded_query_value(query, "key").is_some() {
        Some((
            400,
            "use x-goog-api-key or Bearer for inbound authentication, not a query key",
        ))
    } else {
        None
    }
}

/// Gemini 会话入站的路径派生字段:模型与流式意图都只在 URL 上,请求体里没有。
struct GeminiInbound {
    model: String,
    stream: bool,
}

/// Detect intent even when the remaining RFC 6455 handshake fields are missing.
pub fn websocket_upgrade_requested(method: &str, headers: &[(String, String)]) -> bool {
    method.eq_ignore_ascii_case("GET")
        && headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("upgrade")
                && value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("websocket"))
        })
}

/// Only the declared Realtime/Live family can enter the native WS data plane.
pub fn is_realtime_websocket_path(path_and_query: &str) -> bool {
    super::protocol::is_realtime_http_path(path_without_query(path_and_query))
        || super::protocol::is_gemini_live_path(path_without_query(path_and_query))
}

impl Engine {
    // -----------------------------------------------------------------------
    // 入站分发
    // -----------------------------------------------------------------------

    /// Compatibility entry point used by the legacy server adapters.  New
    /// callers should pass the typed [`InboundRequest`] envelope so method,
    /// URI and headers retain their HTTP semantics at the boundary.
    pub async fn handle_request(
        &self,
        remote: Option<IpAddr>,
        method: &str,
        path_and_query: &str,
        headers: Vec<(String, String)>,
        body: impl Into<Body>,
    ) -> Response {
        self.handle_request_parts(remote, method, path_and_query, headers, body.into())
            .await
    }

    /// Typed HTTP entry point for the unified engine.  Conversion to the
    /// existing string-based adapter happens only at the last possible point;
    /// importantly, the body is moved untouched and remains lazy.
    pub async fn handle_inbound_request(&self, request: InboundRequest) -> Response {
        let InboundRequest {
            method,
            uri,
            headers,
            remote_ip,
            body,
        } = request;
        let path_and_query = self::path_and_query(&uri);
        let headers = self::header_pairs(&headers);
        self.handle_request_parts(remote_ip, method.as_str(), &path_and_query, headers, body)
            .await
    }

    async fn handle_request_parts(
        &self,
        remote: Option<IpAddr>,
        method: &str,
        path_and_query: &str,
        headers: Vec<(String, String)>,
        body: Body,
    ) -> Response {
        if let Some(issue) = self.runtime_database_issue() {
            return super::http_response::json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &serde_json::json!({"error": issue.code, "message": issue.message}),
            );
        }
        let context = self.inbound_request_context(remote, method, path_and_query, &headers);
        let _cancel_on_drop = context.resources.cancel.clone().drop_guard();
        INBOUND_REQUEST_CONTEXT
            .scope(
                RefCell::new(context),
                self.handle_request_parts_scoped(remote, method, path_and_query, headers, body),
            )
            .await
    }

    pub(super) fn inbound_request_context(
        &self,
        remote: Option<IpAddr>,
        method: &str,
        path_and_query: &str,
        headers: &[(String, String)],
    ) -> InboundRequestContext {
        let config = self.config();
        let inbound_token = super::context::matched_inbound_token(headers, &config.listener);
        let path = bounded_request_path(path_without_query(path_and_query));
        let client_kind = detect_client_kind(headers, path_and_query);
        let query_model = path_and_query
            .split_once('?')
            .and_then(|(_, query)| decoded_query_value(query, "model"));
        let route_intent =
            route_intent_for_path(method, path_and_query, query_model.as_deref(), client_kind);
        InboundRequestContext {
            identity_settings: config.listener.client_identity.clone(),
            resources: crate::ingress::RequestResources::new(
                config.request_policy.ingress.clone(),
                &self.inner.ingress,
            ),
            public_origin: header_value(headers, "host").and_then(|host| {
                let config = self.config();
                let trusted = remote.is_some_and(|peer| {
                    access::is_trusted_proxy(&peer, &config.listener.trusted_proxy_cidrs)
                });
                let scheme =
                    if trusted && header_value(headers, "x-forwarded-proto") == Some("https") {
                        "https"
                    } else {
                        "http"
                    };
                let url = reqwest::Url::parse(&format!("{scheme}://{host}")).ok()?;
                (url.host_str().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.path() == "/"
                    && url.query().is_none()
                    && url.fragment().is_none())
                .then(|| url.origin().ascii_serialization())
            }),
            inbound_token: inbound_token.clone(),
            attribution: Some(sumpter_core::client_attribution::observe_configured(
                method,
                &path,
                headers,
                None,
                &config.listener.client_identity,
                inbound_token.as_ref(),
            )),
            // 事件来源在入口只算一次:X-Real-IP / X-Forwarded-For 声明的客户端替换
            // TCP 对端,没有合法头时仍是对端。鉴权、白名单与 /__status 的网络边界继续用 `remote`。
            source_ip: access::resolve_client_ip_text(
                remote,
                headers,
                &config.listener.trusted_proxy_cidrs,
            ),
            session_source: super::context::observed_session(headers)
                .map(|(_, source)| source.to_owned()),
            method: bounded_request_method(method),
            path,
            route_intent: route_intent.to_string(),
            session_id: observed_session_id(headers),
            grok_metadata: GrokMetadata::from_headers(headers),
        }
    }

    async fn handle_request_parts_scoped(
        &self,
        remote: Option<IpAddr>,
        method: &str,
        path_and_query: &str,
        headers: Vec<(String, String)>,
        body: Body,
    ) -> Response {
        let path = path_and_query
            .split_once('?')
            .map_or(path_and_query, |(path, _)| path);
        let query = path_and_query.split_once('?').map(|(_, query)| query);
        let remote_text = remote.map(|ip| ip.to_string());
        let source_format = super::protocol::source_format_for_inbound_path(path);

        // CIDR 对所有路径最先执行;环回恒放行。
        let config = self.config();
        if !access::is_allowed(remote_text.as_deref(), &config.listener.allowed_cidrs) {
            self.record_rejected_client_with_metadata(
                403,
                "client_forbidden",
                None,
                Some(RequestPurpose::Standard),
                detect_client_kind(&headers, path_and_query),
                CodexMetadata::from_request(&headers, None),
                ClientDeclaredMetadata::from_headers(&headers),
                source_format,
            );
            return error_response(StatusCode::FORBIDDEN, &[("error", "client_forbidden")]);
        }

        if crate::http_headers::is_admin_path(path) {
            return error_response(StatusCode::NOT_FOUND, &[("error", "not_found")]);
        }
        // Transport negotiation is local, before body reads and provider routing.
        // A 426 selects the client's HTTP/SSE fallback and is not an inference.
        if method.eq_ignore_ascii_case("GET")
            && !is_realtime_websocket_path(path)
            && (websocket_upgrade_requested(method, &headers)
                || matches!(
                    path,
                    "/v1/responses" | "/responses" | "/backend-api/codex/responses"
                ))
        {
            if config.listener.has_inbound_auth() && !inbound_auth_ok(&headers, &config.listener) {
                self.record_rejected_client_with_metadata(
                    401,
                    message_tokens::INBOUND_AUTH_REQUIRED,
                    None,
                    Some(RequestPurpose::Standard),
                    detect_client_kind(&headers, path_and_query),
                    CodexMetadata::from_request(&headers, None),
                    ClientDeclaredMetadata::from_headers(&headers),
                    source_format,
                );
                return error_response(
                    StatusCode::UNAUTHORIZED,
                    &[("error", "inbound_auth_required")],
                );
            }
            if !websocket_upgrade_requested(method, &headers) {
                return method_not_allowed_response("POST");
            }
            if super::protocol::is_responses_websocket_path(path) {
                return super::http_response::json_response(
                    StatusCode::UPGRADE_REQUIRED,
                    &serde_json::json!({"error": {
                        "type": "invalid_request_error",
                        "code": "websocket_not_supported",
                        "message": "Responses WebSocket is not supported; use POST with stream=true for SSE."
                    }}),
                );
            }
            return error_response(StatusCode::NOT_FOUND, &[("error", "not_found")]);
        }

        // Platform actions are identified after the network boundary but
        // before any body read.  The platform implementation owns its token
        // check and may consume the body only after that check succeeds.
        if let Some(action) = self.inner.platform.platform_action(method, path) {
            let request = PlatformRequest {
                method: method.to_string(),
                path_and_query: path_and_query.to_string(),
                headers,
                remote_ip: remote,
                source_ip: super::context::current_request_context()
                    .and_then(|context| context.source_ip),
                body,
            };
            return self
                .inner
                .platform
                .handle_platform_action(action, request, Arc::new(self.clone()))
                .await;
        }

        // `/__status` is the one control read shared by both binaries.  The
        // platform policy (loopback on Linux, loopback-or-control-token on
        // macOS) still uses the TCP peer.  A configured inbound token is
        // required after that, including for loopback, because a same-host
        // reverse proxy would otherwise look like loopback.
        if path == "/__status" {
            if self.inner.platform.authorize_status(&ControlRequestMeta {
                remote_ip: remote,
                query,
                headers: &headers,
            }) == AccessDecision::Deny
            {
                self.record_rejected_client_with_metadata(
                    403,
                    self.inner.platform.status_denied_error(),
                    None,
                    Some(RequestPurpose::Standard),
                    detect_client_kind(&headers, path_and_query),
                    CodexMetadata::from_request(&headers, None),
                    ClientDeclaredMetadata::from_headers(&headers),
                    source_format,
                );
                return error_response(
                    StatusCode::FORBIDDEN,
                    &[("error", self.inner.platform.status_denied_error())],
                );
            }
            if config.listener.has_inbound_auth() && !inbound_auth_ok(&headers, &config.listener) {
                self.record_rejected_client_with_metadata(
                    401,
                    message_tokens::INBOUND_AUTH_REQUIRED,
                    None,
                    Some(RequestPurpose::Standard),
                    detect_client_kind(&headers, path_and_query),
                    CodexMetadata::from_request(&headers, None),
                    ClientDeclaredMetadata::from_headers(&headers),
                    source_format,
                );
                return error_response(
                    StatusCode::UNAUTHORIZED,
                    &[("error", "inbound_auth_required")],
                );
            }
        }

        // Runtime persistence is an observability sink. Its bounded queue may
        // reject new event writes under disk pressure, but that must not take
        // the data plane down. The runtime status/API exposes the degraded
        // state and the event path emits a zero cursor so clients resync.

        // Validate CPA's call-resource grammar before the dynamic Realtime
        // dispatcher can mistake a malformed child for a standard Realtime
        // resource.  The path is the only input echoed into diagnostics;
        // query values and request bodies remain untouched.
        if let Err(error) = validate_realtime_call_target(path_and_query) {
            let (status, code, message) = realtime_call_path_error(error);
            self.record_rejected_client_with_metadata(
                status.as_u16().into(),
                message,
                None,
                Some(RequestPurpose::Standard),
                detect_client_kind(&headers, path_and_query),
                CodexMetadata::from_request(&headers, None),
                ClientDeclaredMetadata::from_headers(&headers),
                source_format,
            );
            return error_response(status, &[("error", code), ("message", message)]);
        }

        // `/v1/models` is a local capability directory. Codex Desktop probes
        // this path without a model field; forwarding it as a resource request
        // sent the catalog to whichever non-Anthropic provider happened to be
        // first. Serve configured mappings instead so the visible list does
        // not depend on provider order, and so Codex `client_version` gets
        // the `{models:[...]}` shape rather than a foreign OpenAI catalog.
        // Claim the complete models route tree here. Otherwise POST
        // `/v1/models` and malformed nested paths fall through to the generic
        // resource/raw dispatcher and can leak a request to a Provider.
        // Gemini discovery uses the same configured directory by default.
        // An explicit endpoint selector retains the native project catalog.
        let local_gemini_catalog = is_gemini_models_tree(path)
            && header_value(&headers, "x-sumpter-endpoint-id").is_none();
        if (is_openai_resource_tree(path, "models") || local_gemini_catalog)
            && !super::protocol::is_gemini_generate_path(path)
        {
            let catalog_protocol = if local_gemini_catalog {
                ProviderProtocol::Gemini
            } else {
                ProviderProtocol::OpenAI
            };
            if config.listener.has_inbound_auth() && !inbound_auth_ok(&headers, &config.listener) {
                let client_kind = detect_client_kind(&headers, path_and_query);
                self.record_rejected_client_with_metadata(
                    401,
                    message_tokens::INBOUND_AUTH_REQUIRED,
                    None,
                    Some(RequestPurpose::Standard),
                    client_kind,
                    CodexMetadata::from_request(&headers, None),
                    ClientDeclaredMetadata::from_headers(&headers),
                    Some(catalog_protocol),
                );
                return error_response(
                    StatusCode::UNAUTHORIZED,
                    &[("error", "inbound_auth_required")],
                );
            }
            if local_gemini_catalog
                && query.is_some_and(|query| decoded_query_value(query, "key").is_some())
            {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    &[
                        ("error", "invalid_gemini_request"),
                        (
                            "message",
                            "use x-goog-api-key or Bearer for inbound authentication, not a query key",
                        ),
                    ],
                );
            }
            if !is_local_models_path(path) {
                self.record_rejected_client_with_metadata(
                    404,
                    "model path not found",
                    None,
                    Some(RequestPurpose::Standard),
                    detect_client_kind(&headers, path_and_query),
                    CodexMetadata::from_request(&headers, None),
                    ClientDeclaredMetadata::from_headers(&headers),
                    Some(catalog_protocol),
                );
                return error_response(
                    StatusCode::NOT_FOUND,
                    &[("error", "not_found"), ("path", path)],
                );
            }
            if !method.eq_ignore_ascii_case("GET") {
                self.record_rejected_client_with_metadata(
                    405,
                    "method not allowed for models",
                    None,
                    Some(RequestPurpose::Standard),
                    detect_client_kind(&headers, path_and_query),
                    CodexMetadata::from_request(&headers, None),
                    ClientDeclaredMetadata::from_headers(&headers),
                    Some(catalog_protocol),
                );
                return method_not_allowed_response("GET");
            }
            return local_models_response(
                &config,
                path,
                query,
                &headers,
                &self.inner.endpoint_capabilities.read().unwrap(),
            );
        }

        // Decode only the JSON inference routes that must inspect the model.
        // Authentication precedes decompression; opaque resource bodies stay raw.
        let mut headers = headers;
        let mut body = body;
        let interaction =
            super::protocol::is_interactions_path(path) && method.eq_ignore_ascii_case("POST");
        if (interaction
            || is_gemini_session_path(path)
            || matches!(
                path,
                "/v1/messages"
                    | "/v1/responses"
                    | "/responses"
                    | "/backend-api/codex/responses"
                    | "/v1/responses/compact"
                    | "/responses/compact"
                    | "/backend-api/codex/responses/compact"
                    | "/v1/chat/completions"
                    | "/chat/completions"
            ))
            && let Some(encoding) = header_value(&headers, "content-encoding").map(str::to_owned)
            && !encoding.eq_ignore_ascii_case("identity")
            && (!config.listener.has_inbound_auth() || inbound_auth_ok(&headers, &config.listener))
        {
            let decoded = match read_inbound_body(body).await {
                Ok(bytes) => decode_inference_body_async(bytes, encoding).await,
                Err(error) => Err(error),
            };
            match decoded {
                Ok(bytes) => {
                    // Reuse the decoded owner; never read/copy or charge it twice.
                    INBOUND_REQUEST_CONTEXT.with(|context| {
                        *context.borrow().resources.decoded.lock().unwrap() = Some(bytes);
                    });
                    body = Body::empty();
                    headers.retain(|(name, _)| {
                        !name.eq_ignore_ascii_case("content-encoding")
                            && !name.eq_ignore_ascii_case("content-length")
                    });
                }
                Err(message) => {
                    let status = inbound_body_status(message);
                    self.record_rejected_client_with_metadata(
                        status.as_u16() as i64,
                        message,
                        None,
                        None,
                        detect_client_kind(&headers, path_and_query),
                        CodexMetadata::from_request(&headers, None),
                        ClientDeclaredMetadata::from_headers(&headers),
                        Some(if interaction || is_gemini_session_path(path) {
                            ProviderProtocol::Gemini
                        } else if path == "/v1/messages" {
                            ProviderProtocol::Anthropic
                        } else if path.ends_with("/chat/completions") {
                            ProviderProtocol::OpenAI
                        } else {
                            ProviderProtocol::OpenAIResponses
                        }),
                    );
                    return error_response(status, &[("error", inbound_body_error_code(message))]);
                }
            }
        }

        match path {
            _ if interaction
                || is_gemini_session_path(path)
                    && (!gemini_stream_path(path)
                        || query
                            .and_then(|query| decoded_query_value(query, "alt"))
                            .as_deref()
                            == Some("sse")) =>
            {
                // 与会话/辅助操作共用同一份入站约束,避免两条路径的校验漂移。
                if let Some((status, message)) = gemini_request_error(method, path_and_query) {
                    self.record_rejected_client_with_metadata(
                        status,
                        message,
                        None,
                        Some(RequestPurpose::Standard),
                        detect_client_kind(&headers, path_and_query),
                        CodexMetadata::from_request(&headers, None),
                        ClientDeclaredMetadata::from_headers(&headers),
                        Some(ProviderProtocol::Gemini),
                    );
                    return error_response(
                        StatusCode::from_u16(status as u16).unwrap_or(StatusCode::BAD_REQUEST),
                        &[("error", "invalid_gemini_request"), ("message", message)],
                    );
                }
                if interaction {
                    return self
                        .handle_openai_inbound(
                            &config,
                            ClientDialect::Gemini,
                            false,
                            None,
                            method,
                            path_and_query,
                            headers,
                            body,
                        )
                        .await;
                }
                // 会话操作走转换面:模型与流式意图都只在 URL 上,请求体没有 model,
                // 所以这里直接从路径取,不读 body。
                let Some(model) = gemini_model_from_path(path) else {
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        &[
                            ("error", "invalid_request"),
                            ("message", "Gemini model is required in the request path"),
                        ],
                    );
                };
                self.handle_openai_inbound(
                    &config,
                    ClientDialect::Gemini,
                    false,
                    Some(GeminiInbound {
                        model,
                        stream: gemini_stream_path(path),
                    }),
                    method,
                    path_and_query,
                    headers,
                    body,
                )
                .await
            }
            _ if super::protocol::is_gemini_generate_path(path) => {
                self.handle_native_openai_passthrough(
                    &config,
                    PassthroughKind::GeminiGenerate,
                    if path.ends_with(":countTokens") {
                        RequestPurpose::TokenCount
                    } else {
                        RequestPurpose::Standard
                    },
                    method,
                    path_and_query,
                    headers,
                    body,
                )
                .await
            }
            "/v1/messages" | "/messages" => {
                self.handle_messages(&config, method, path_and_query, headers, body)
                    .await
            }
            "/v1/chat/completions" | "/chat/completions" => {
                self.handle_openai_inbound(
                    &config,
                    ClientDialect::Chat,
                    false,
                    None,
                    method,
                    path_and_query,
                    headers,
                    body,
                )
                .await
            }
            "/v1/responses" | "/responses" | "/backend-api/codex/responses" => {
                self.handle_openai_inbound(
                    &config,
                    ClientDialect::Responses,
                    false,
                    None,
                    method,
                    path_and_query,
                    headers,
                    body,
                )
                .await
            }
            "/v1/responses/compact"
            | "/responses/compact"
            | "/backend-api/codex/responses/compact" => {
                self.handle_openai_inbound(
                    &config,
                    ClientDialect::Responses,
                    true,
                    None,
                    method,
                    path_and_query,
                    headers,
                    body,
                )
                .await
            }
            "/v1/completions" | "/completions" => {
                self.handle_native_openai_passthrough(
                    &config,
                    PassthroughKind::Completions,
                    RequestPurpose::Standard,
                    method,
                    path_and_query,
                    headers,
                    body,
                )
                .await
            }
            "/v1/messages/count_tokens" | "/messages/count_tokens" => {
                self.handle_native_openai_passthrough(
                    &config,
                    PassthroughKind::ClaudeCountTokens,
                    RequestPurpose::TokenCount,
                    method,
                    path_and_query,
                    headers,
                    body,
                )
                .await
            }
            "/v1/images/generations"
            | "/images/generations"
            | "/backend-api/codex/images/generations" => {
                self.handle_native_openai_passthrough(
                    &config,
                    PassthroughKind::ImagesGenerations,
                    RequestPurpose::ImageGeneration,
                    method,
                    path_and_query,
                    headers,
                    body,
                )
                .await
            }
            "/v1/images/edits" | "/images/edits" | "/backend-api/codex/images/edits" => {
                self.handle_native_openai_passthrough(
                    &config,
                    PassthroughKind::ImagesEdits,
                    RequestPurpose::ImageEdit,
                    method,
                    path_and_query,
                    headers,
                    body,
                )
                .await
            }
            "/v1/alpha/search" | "/alpha/search" | "/backend-api/codex/alpha/search" => {
                self.handle_native_openai_passthrough(
                    &config,
                    PassthroughKind::AlphaSearch,
                    RequestPurpose::AlphaSearch,
                    method,
                    path_and_query,
                    headers,
                    body,
                )
                .await
            }
            // OpenAI Realtime/Live HTTP bootstrap is a native data-plane
            // request. Keep the exact method, SDP/JSON body, and path so the
            // configured Provider remains the protocol authority.
            "/v1/realtime/client_secrets"
            | "/realtime/client_secrets"
            | "/openai/v1/realtime/client_secrets"
            | "/backend-api/codex/realtime/client_secrets"
            | "/v1/realtime"
            | "/realtime"
            | "/openai/v1/realtime"
            | "/backend-api/codex/realtime"
            | "/v1/realtime/calls"
            | "/realtime/calls"
            | "/openai/v1/realtime/calls"
            | "/backend-api/codex/realtime/calls"
            | "/v1/live"
            | "/live"
            | "/openai/v1/live"
            | "/backend-api/codex/live" => {
                self.handle_native_openai_passthrough(
                    &config,
                    PassthroughKind::Realtime,
                    RequestPurpose::Standard,
                    method,
                    path_and_query,
                    headers,
                    body,
                )
                .await
            }
            "/__status" => self.handle_status(&config),
            "/__runtime" => error_response(StatusCode::NOT_FOUND, &[("error", "not_found")]),
            // 管理写操作仅存在于固定 loopback Admin listener，数据面不留旁路。
            "/__reset-stats" | "/__reload" => {
                error_response(StatusCode::NOT_FOUND, &[("error", "not_found")])
            }
            // CPA exposes dynamic Realtime/Live, Files, Videos and Models
            // paths.  Dispatch them by intent instead of maintaining a
            // brittle allow-list for every resource-id/control suffix.
            _ if !path.starts_with("/__") => {
                let kind = native_passthrough_kind(path);
                // Raw 是「转发任意上游路径」的兜底,只有请求自己带得出 model 时才
                // 成立 —— 没有 model 就选不出入口。不带 model 的未知路径就是未知
                // 路径:直接 404,既不做鉴权也不碰请求体,否则 /healthz、/favicon.ico
                // 这类探测会先吃到 401/400 并计进「被拒客户端」统计,把那块面板淹掉。
                //
                // Query model is the cheap path.  JSON raw requests may carry
                // the model only in their body, so let those reach the native
                // handler to validate the field. Opaque/non-JSON unknown paths
                // still short-cut to 404 without consuming probe payloads.
                let query_model = query
                    .and_then(|query| decoded_query_value(query, "model"))
                    .filter(|model| !model.trim().is_empty());
                let body_hint = raw_request_body_hint(method, &headers);
                if kind == PassthroughKind::Raw && query_model.is_none() && !body_hint {
                    return error_response(
                        StatusCode::NOT_FOUND,
                        &[("error", "not_found"), ("path", path)],
                    );
                }
                self.handle_native_openai_passthrough(
                    &config,
                    kind,
                    RequestPurpose::Standard,
                    method,
                    path_and_query,
                    headers,
                    body,
                )
                .await
            }
            _ => error_response(
                StatusCode::NOT_FOUND,
                &[("error", "not_found"), ("path", path)],
            ),
        }
    }

    fn handle_status(&self, config: &AppConfig) -> Response {
        let state = self.inner.state.lock().unwrap();
        let runtime = &state.runtime;
        // 数据面状态只给运维探活。近期事件含来源、会话和工作区，留在已登录的管理 API。
        let body = json!({
            "running": true,
            "runtimeApiVersion": 1,
            "listener": {
                "host": config.listener.host,
                "port": config.listener.port,
                "allowedCIDRs": config.listener.allowed_cidrs,
                "trustedProxyCIDRs": config.listener.trusted_proxy_cidrs,
                "authToken": if config.listener.has_inbound_auth() { "***" } else { "" },
            },
            "providers": config.endpoints.len(),
            "endpoints": config.endpoints.len(),
            "runtime": {
                "clientFailures": runtime.client_failures,
                "clientRequests": runtime.client_requests,
                "clientSuccesses": runtime.client_successes,
                "failovers": runtime.failovers,
                "upstreamAttempts": runtime.upstream_attempts,
                "upstreamFailures": runtime.upstream_failures,
                "upstreamSuccesses": runtime.upstream_successes,
            },
            "lastError": state.last_error,
            "generation": *self.inner.generation.read().unwrap(),
        });
        json_response(StatusCode::OK, &body)
    }

    // -----------------------------------------------------------------------
    // /v1/messages
    // -----------------------------------------------------------------------

    async fn handle_messages(
        &self,
        config: &AppConfig,
        method: &str,
        path_and_query: &str,
        headers: Vec<(String, String)>,
        body: Body,
    ) -> Response {
        let mut client_kind = detect_client_kind(&headers, path_and_query);
        let header_codex_metadata = CodexMetadata::from_request(&headers, None);
        // 入站 auth(仅本端点):x-api-key 精确或 Bearer;空 token 不校验。
        if config.listener.has_inbound_auth() && !inbound_auth_ok(&headers, &config.listener) {
            self.record_rejected_client_with_metadata(
                401,
                message_tokens::INBOUND_AUTH_REQUIRED,
                None,
                None,
                client_kind,
                header_codex_metadata.clone(),
                ClientDeclaredMetadata::from_headers(&headers),
                Some(ProviderProtocol::Anthropic),
            );
            return error_response(
                StatusCode::UNAUTHORIZED,
                &[("error", "inbound_auth_required")],
            );
        }
        if !method.eq_ignore_ascii_case("POST") {
            self.record_rejected_client_with_metadata(
                405,
                "method not allowed",
                None,
                None,
                client_kind,
                header_codex_metadata,
                ClientDeclaredMetadata::from_headers(&headers),
                Some(ProviderProtocol::Anthropic),
            );
            let mut resp = error_response(
                StatusCode::METHOD_NOT_ALLOWED,
                &[
                    ("error", "method_not_allowed"),
                    ("message", "POST is required for /v1/messages"),
                ],
            );
            resp.headers_mut()
                .insert("allow", axum::http::HeaderValue::from_static("POST"));
            return resp;
        }
        let body = match read_inbound_body(body).await {
            Ok(body) => body,
            Err(error) => {
                let message = error.to_string();
                let status = inbound_body_status(&message);
                self.record_rejected_client_with_metadata(
                    status.as_u16() as i64,
                    &message,
                    None,
                    None,
                    client_kind,
                    header_codex_metadata.clone(),
                    ClientDeclaredMetadata::from_headers(&headers),
                    Some(ProviderProtocol::Anthropic),
                );
                return error_response(
                    status,
                    &[
                        ("error", inbound_body_error_code(&message)),
                        ("message", &message),
                    ],
                );
            }
        };

        let Ok(parsed) = measure("json_parse", body.len(), || {
            serde_json::from_slice::<Value>(&body)
        }) else {
            let encoding = header_value(&headers, "content-encoding").unwrap_or("identity");
            let message = if !encoding.eq_ignore_ascii_case("identity") {
                format!(
                    "body is not JSON (Content-Encoding {encoding} is not decoded by this listener)"
                )
            } else {
                message_tokens::BODY_NOT_JSON.to_string()
            };
            self.record_rejected_client_with_metadata(
                400,
                &message,
                None,
                None,
                client_kind,
                header_codex_metadata.clone(),
                ClientDeclaredMetadata::from_headers(&headers),
                Some(ProviderProtocol::Anthropic),
            );
            return error_response(
                StatusCode::BAD_REQUEST,
                &[("error", "invalid_request"), ("message", &message)],
            );
        };
        super::context::observe_request_attribution(&headers, &parsed);
        let codex_metadata = CodexMetadata::from_request(&headers, Some(&parsed));
        if client_kind != ClientKind::Pi
            && let Some(originator) = codex_metadata
                .as_ref()
                .and_then(|metadata| metadata.originator.as_deref())
        {
            client_kind = ClientKind::detect_with_originator(
                header_value(&headers, "user-agent"),
                Some(originator),
                false,
            );
        }
        if !valid_anthropic_messages_request(&parsed) {
            self.record_rejected_client_with_metadata(
                400,
                message_tokens::ANTHROPIC_REQUEST_INVALID,
                None,
                None,
                client_kind,
                codex_metadata.clone(),
                ClientDeclaredMetadata::from_headers(&headers),
                Some(ProviderProtocol::Anthropic),
            );
            return error_response(
                StatusCode::BAD_REQUEST,
                &[
                    ("error", "invalid_request"),
                    (
                        "message",
                        "model must be a non-empty string and messages must be an array",
                    ),
                ],
            );
        }
        let request = measure("routing_request", body.len(), || {
            RoutingRequest::from_value_owned(parsed)
        })
        .expect("validated Anthropic Messages request is a JSON object");

        self.handle_planned(
            config,
            request,
            ProviderProtocol::Anthropic,
            headers,
            body,
            None,
            method,
            path_and_query,
            None,
            None,
            client_kind,
            codex_metadata,
        )
        .await
    }

    // -----------------------------------------------------------------------
    // 入站 OpenAI 兼容层(/v1/chat/completions、/v1/responses):Codex 等
    // OpenAI 系客户端接入后先转换为 Anthropic Messages，再复用同一
    // 路由、粘性、failover 与可取消重试管线；响应在 relay 中转回客户端方言。
    // -----------------------------------------------------------------------

    /// OpenAI 系与 Gemini 会话入站共享同一条管线:先归一化成 Anthropic 中间格式
    /// 供路由使用,原始正文留给原生透传,响应侧再桥回客户端方言。
    #[allow(clippy::too_many_arguments)]
    async fn handle_openai_inbound(
        &self,
        config: &AppConfig,
        dialect: ClientDialect,
        compact: bool,
        gemini: Option<GeminiInbound>,
        method: &str,
        path_and_query: &str,
        headers: Vec<(String, String)>,
        body: Body,
    ) -> Response {
        let mut client_kind = detect_client_kind(&headers, path_and_query);
        let source_format = match dialect {
            ClientDialect::Chat => ProviderProtocol::OpenAI,
            ClientDialect::Responses => ProviderProtocol::OpenAIResponses,
            ClientDialect::Gemini => ProviderProtocol::Gemini,
        };
        let request_purpose = compact.then_some(RequestPurpose::Compact);
        if !method.eq_ignore_ascii_case("POST") {
            self.record_rejected_client_with_metadata(
                405,
                "method not allowed for conversation request",
                None,
                request_purpose,
                client_kind,
                CodexMetadata::from_request(&headers, None),
                ClientDeclaredMetadata::from_headers(&headers),
                Some(source_format),
            );
            return method_not_allowed_response("POST");
        }
        let header_codex_metadata = CodexMetadata::from_request(&headers, None);
        if config.listener.has_inbound_auth() && !inbound_auth_ok(&headers, &config.listener) {
            self.record_rejected_client_with_metadata(
                401,
                message_tokens::INBOUND_AUTH_REQUIRED,
                None,
                request_purpose,
                client_kind,
                header_codex_metadata.clone(),
                ClientDeclaredMetadata::from_headers(&headers),
                Some(source_format),
            );
            return error_response(
                StatusCode::UNAUTHORIZED,
                &[("error", "inbound_auth_required")],
            );
        }
        let body = match read_inbound_body(body).await {
            Ok(body) => body,
            Err(error) => {
                let message = error.to_string();
                let status = inbound_body_status(&message);
                self.record_rejected_client_with_metadata(
                    status.as_u16() as i64,
                    &message,
                    None,
                    request_purpose,
                    client_kind,
                    header_codex_metadata.clone(),
                    ClientDeclaredMetadata::from_headers(&headers),
                    Some(source_format),
                );
                return error_response(
                    status,
                    &[
                        ("error", inbound_body_error_code(&message)),
                        ("message", &message),
                    ],
                );
            }
        };
        let Ok(parsed) = measure("json_parse", body.len(), || {
            serde_json::from_slice::<Value>(&body)
        }) else {
            let encoding = header_value(&headers, "content-encoding").unwrap_or("identity");
            let message = if !encoding.eq_ignore_ascii_case("identity") {
                format!(
                    "body is not JSON (Content-Encoding {encoding} is not decoded by this listener)"
                )
            } else {
                message_tokens::BODY_NOT_JSON.to_string()
            };
            self.record_rejected_client_with_metadata(
                400,
                &message,
                None,
                request_purpose,
                client_kind,
                header_codex_metadata.clone(),
                ClientDeclaredMetadata::from_headers(&headers),
                Some(source_format),
            );
            return error_response(
                StatusCode::BAD_REQUEST,
                &[("error", "invalid_request"), ("message", &message)],
            );
        };
        super::context::observe_request_attribution(&headers, &parsed);
        let codex_metadata = CodexMetadata::from_request(&headers, Some(&parsed));
        if client_kind != ClientKind::Pi
            && let Some(originator) = codex_metadata
                .as_ref()
                .and_then(|metadata| metadata.originator.as_deref())
        {
            client_kind = ClientKind::detect_with_originator(
                header_value(&headers, "user-agent"),
                Some(originator),
                sumpter_core::client_attribution::uses_openai_client_fallback(path_and_query),
            );
        }
        let interaction = super::protocol::is_interactions_path(path_without_query(path_and_query));
        // Resources bound to a Google project must not be scheduled across providers.
        let project_bound = interaction
            && (parsed["store"] != false
                || parsed.get("agent").is_some()
                || parsed.get("continuation_token").is_some()
                || parsed.get("previous_interaction_id").is_some()
                || parsed["background"] == true
                || header_value(&headers, "x-sumpter-endpoint-id").is_some());
        let client_stream = !compact
            && match &gemini {
                Some(inbound) => inbound.stream,
                None => bridge_in::client_wants_stream(&parsed),
            };
        let needs_inspector =
            request_purpose.is_none() || config.feature_rules.iter().any(|rule| rule.enabled);

        // Fast native-passthrough path: for OpenAI Chat & Responses, extract a
        // lightweight `RoutingRequest` without cloning multi-megabyte messages
        // or base64 images. Full `*_to_anthropic` translation runs lazily in
        // `handle_planned` only when the route plan actually selects a
        // cross-protocol (`RouteMode::Translated`) candidate.
        let fast_routing_request = (!compact
            && matches!(dialect, ClientDialect::Chat | ClientDialect::Responses))
        .then(|| {
            measure("routing_request", body.len(), || match dialect {
                ClientDialect::Chat => {
                    bridge_in::extract_chat_routing_request(&parsed, needs_inspector)
                }
                ClientDialect::Responses => bridge_in::extract_responses_routing_request(
                    &parsed,
                    client_stream,
                    needs_inspector,
                ),
                ClientDialect::Gemini => unreachable!(),
            })
        });

        let request = if let Some(fast_result) = fast_routing_request {
            match fast_result {
                Ok(req) => req,
                Err(reason) => {
                    let message = if reason == "body is not an object" {
                        message_tokens::BODY_NOT_OBJECT.to_string()
                    } else {
                        format!("{}{reason}", message_tokens::INBOUND_CONVERT_FAILED_PREFIX)
                    };
                    self.record_rejected_client_with_metadata(
                        400,
                        &message,
                        None,
                        request_purpose,
                        client_kind,
                        codex_metadata.clone(),
                        ClientDeclaredMetadata::from_headers(&headers),
                        Some(source_format),
                    );
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        &[("error", "invalid_request"), ("message", &reason)],
                    );
                }
            }
        } else {
            let conversion_timer = StageTimer::new("protocol_conversion", body.len());
            let converted = if compact {
                parsed
                    .get("model")
                    .and_then(Value::as_str)
                    .filter(|model| !model.trim().is_empty())
                    .map(|model| json!({"model": model}))
                    .ok_or_else(|| "missing model".to_string())
            } else {
                match dialect {
                    ClientDialect::Chat => bridge_in::chat_to_anthropic(&parsed),
                    ClientDialect::Responses => {
                        bridge_in::responses_to_anthropic(&parsed).or_else(|error| {
                            if bridge_in::check_responses_native_only(&parsed).is_ok() {
                                return Err(error);
                            }
                            parsed
                                .get("model")
                                .and_then(Value::as_str)
                                .filter(|model| !model.trim().is_empty())
                                .map(|model| json!({"model": model, "stream": client_stream}))
                                .ok_or(error)
                        })
                    }
                    ClientDialect::Gemini => match gemini.as_ref() {
                        Some(inbound) => {
                            Ok(bridge_gemini::gemini_to_anthropic(&parsed, &inbound.model)
                                .unwrap_or_else(
                                    |_| json!({"model": inbound.model, "stream": inbound.stream}),
                                ))
                        }
                        None if interaction => {
                            let model = parsed["model"].as_str().unwrap_or_default();
                            let model = model.strip_prefix("models/").unwrap_or(model);
                            if model.is_empty() && parsed["agent"].is_string() {
                                Ok(
                                    json!({"model":sumpter_core::routing::RESOURCE_ROUTING_MODEL,"stream":client_stream}),
                                )
                            } else if !crate::request_build::valid_gemini_model(model) {
                                Err("Interactions requires a valid model or agent".into())
                            } else {
                                Ok(bridge_gemini::interaction_to_anthropic(&parsed, model)
                                    .unwrap_or_else(
                                        |_| json!({"model":model,"stream":client_stream}),
                                    ))
                            }
                        }
                        None => Err("Gemini model is required in the request path".into()),
                    },
                }
            };
            drop(conversion_timer);
            let converted = match converted {
                Ok(value) => value,
                Err(reason) => {
                    self.record_rejected_client_with_metadata(
                        400,
                        &format!("{}{reason}", message_tokens::INBOUND_CONVERT_FAILED_PREFIX),
                        None,
                        request_purpose,
                        client_kind,
                        codex_metadata.clone(),
                        ClientDeclaredMetadata::from_headers(&headers),
                        Some(source_format),
                    );
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        &[("error", "invalid_request"), ("message", &reason)],
                    );
                }
            };
            let Some(request) = measure("routing_request", body.len(), || {
                RoutingRequest::from_value_owned(converted)
            }) else {
                self.record_rejected_client_with_metadata(
                    400,
                    message_tokens::BODY_NOT_OBJECT,
                    None,
                    request_purpose,
                    client_kind,
                    codex_metadata.clone(),
                    ClientDeclaredMetadata::from_headers(&headers),
                    Some(source_format),
                );
                return error_response(
                    StatusCode::BAD_REQUEST,
                    &[
                        ("error", "invalid_request"),
                        ("message", "body is not an object"),
                    ],
                );
            };
            request
        };
        self.handle_planned(
            config,
            request,
            source_format,
            headers,
            body.clone(),
            Some(&parsed),
            method,
            path_and_query,
            Some(ClientOut {
                dialect: (!project_bound).then_some(dialect),
                passthrough_kind: match (dialect, compact) {
                    (ClientDialect::Gemini, _) if project_bound => PassthroughKind::GeminiResource,
                    (ClientDialect::Chat, _) => PassthroughKind::Chat,
                    (ClientDialect::Responses, true) => PassthroughKind::ResponsesCompact,
                    (ClientDialect::Responses, false) => PassthroughKind::Responses,
                    (ClientDialect::Gemini, _) => PassthroughKind::GeminiSession,
                },
                stream: client_stream,
                passthrough: Some(body),
                content_type: Some("application/json".into()),
                terminal_dialect: match dialect {
                    ClientDialect::Chat => SseDialect::OpenAiChat,
                    ClientDialect::Responses => SseDialect::OpenAiResponses,
                    ClientDialect::Gemini => SseDialect::Gemini,
                },
                realtime_client_secret: false,
            }),
            request_purpose,
            client_kind,
            codex_metadata,
        )
        .await
    }

    /// Images、Legacy Completions、Claude Count Tokens 与 Codex Alpha Search
    /// 没有可安全复用的跨方言桥。它们始终保留原生请求/响应，只借用公共的模型池、
    /// 粘性、鉴权、首响应前 failover 与事件管线。multipart 图片编辑只读取短文本
    /// 路由字段，上传内容从不重建。
    #[allow(clippy::too_many_arguments)]
    async fn handle_native_openai_passthrough(
        &self,
        config: &AppConfig,
        kind: PassthroughKind,
        purpose: RequestPurpose,
        method: &str,
        path_and_query: &str,
        headers: Vec<(String, String)>,
        body: Body,
    ) -> Response {
        let mut client_kind = detect_client_kind(&headers, path_and_query);
        let source_format = source_format_for_passthrough(kind);
        let header_codex_metadata = CodexMetadata::from_request(&headers, None);
        let realtime_ephemeral_auth = kind == PassthroughKind::Realtime
            && !is_realtime_client_secret_path(path_and_query)
            && self.realtime_client_secret_authorized(&headers);
        if config.listener.has_inbound_auth()
            && !inbound_auth_ok(&headers, &config.listener)
            && !realtime_ephemeral_auth
        {
            self.record_rejected_client_with_metadata(
                401,
                message_tokens::INBOUND_AUTH_REQUIRED,
                None,
                Some(purpose),
                client_kind,
                header_codex_metadata.clone(),
                ClientDeclaredMetadata::from_headers(&headers),
                Some(source_format),
            );
            return error_response(
                StatusCode::UNAUTHORIZED,
                &[("error", "inbound_auth_required")],
            );
        }
        if realtime_ephemeral_auth {
            let identity = self.realtime_client_secret_inbound_token(&headers);
            let _ = INBOUND_REQUEST_CONTEXT.try_with(|context| {
                let mut context = context.borrow_mut();
                if context.inbound_token.is_none() {
                    context.inbound_token = identity;
                }
            });
        }
        if kind == PassthroughKind::GeminiResource
            && path_and_query
                .split_once('?')
                .is_some_and(|(_, query)| decoded_query_value(query, "key").is_some())
        {
            return error_response(
                StatusCode::BAD_REQUEST,
                &[
                    ("error", "invalid_gemini_request"),
                    (
                        "message",
                        "use x-goog-api-key or Bearer for inbound authentication, not a query key",
                    ),
                ],
            );
        }
        if kind == PassthroughKind::GeminiGenerate
            && let Some((status, message)) = gemini_request_error(method, path_and_query)
        {
            self.record_rejected_client_with_metadata(
                status,
                message,
                None,
                Some(purpose),
                client_kind,
                None,
                ClientDeclaredMetadata::from_headers(&headers),
                Some(source_format),
            );
            return error_response(
                StatusCode::from_u16(status as u16).unwrap_or(StatusCode::BAD_REQUEST),
                &[("error", "invalid_gemini_request"), ("message", message)],
            );
        }
        let mut body = match read_inbound_body(body).await {
            Ok(body) => body,
            Err(error) => {
                let message = error.to_string();
                let status = inbound_body_status(&message);
                self.record_rejected_client_with_metadata(
                    status.as_u16() as i64,
                    &message,
                    None,
                    Some(purpose),
                    client_kind,
                    header_codex_metadata.clone(),
                    ClientDeclaredMetadata::from_headers(&headers),
                    Some(source_format),
                );
                return error_response(
                    status,
                    &[
                        ("error", inbound_body_error_code(&message)),
                        ("message", &message),
                    ],
                );
            }
        };
        let mut content_type = header_value(&headers, "content-type").map(str::to_string);
        let resource_intent = is_resource_passthrough_kind(kind);
        // Known JSON endpoints historically accepted an omitted media type;
        // preserve that compatibility while keeping Raw and empty resource
        // requests genuinely opaque (not guessed as JSON).
        if content_type.is_none()
            && !body.is_empty()
            && !matches!(kind, PassthroughKind::Raw)
            && !resource_intent
        {
            content_type = Some("application/json".into());
        }
        // Resolve the client identity from the *original* payload before any
        // Live/Realtime compatibility envelope is applied.  Codex Desktop
        // sometimes puts `originator` only in
        // `client_metadata.x-codex-turn-metadata`; waiting until after the
        // SDP/body normalization made the request look like a generic
        // openai_compat client during route classification and rejection
        // accounting.  Keep this metadata as the authoritative attribution
        // source for the whole request; normalization must never erase it.
        // Metadata is observational and must not make an opaque request less
        // opaque.  For JSON requests we parse a bounded body; when a client
        // omitted Content-Type we only sniff a JSON-looking object prefix so
        // Codex Desktop's body-only `originator` still contributes to
        // attribution.  The original bytes are retained for the relay.
        let metadata_body_before_normalization =
            metadata_json_body_hint(&body, content_type.as_deref());
        if let Some(parsed) = &metadata_body_before_normalization {
            super::context::observe_request_attribution(&headers, parsed);
        }
        let codex_metadata =
            CodexMetadata::from_request(&headers, metadata_body_before_normalization.as_ref());
        if client_kind != ClientKind::Pi
            && let Some(originator) = codex_metadata
                .as_ref()
                .and_then(|metadata| metadata.originator.as_deref())
        {
            client_kind = ClientKind::detect_with_originator(
                header_value(&headers, "user-agent"),
                Some(originator),
                sumpter_core::client_attribution::uses_openai_client_fallback(path_and_query),
            );
        }
        // An ephemeral client secret is scoped to the model requested when it
        // was issued.  Check an explicit query/body model before the Live
        // normalizer can replace it with `gpt-live-1-codex`; otherwise a
        // conflicting model could be hidden by the protocol bootstrap rewrite.
        if kind == PassthroughKind::Realtime
            && let Some(expected_model) = self.realtime_client_secret_model(&headers)
        {
            let explicit_model = path_and_query
                .split_once('?')
                .and_then(|(_, query)| decoded_query_value(query, "model"))
                .or_else(|| realtime_body_model_hint(&body, content_type.as_deref()));
            if let Some(explicit_model) = explicit_model
                && !realtime_client_secret_models_match(&expected_model, &explicit_model)
            {
                let message = "Realtime client secret is not valid for the requested model";
                self.record_rejected_client_with_metadata(
                    403,
                    message,
                    Some(explicit_model),
                    Some(purpose),
                    client_kind,
                    codex_metadata.clone(),
                    ClientDeclaredMetadata::from_headers(&headers),
                    Some(source_format),
                );
                return error_response(
                    StatusCode::FORBIDDEN,
                    &[
                        ("error", "realtime_client_secret_scope_mismatch"),
                        ("message", message),
                    ],
                );
            }
        }
        // Live/Realtime intent affects provider selection only.  CPA already
        // owns the Codex WebRTC/Quicksilver protocol adapter, so converting a
        // multipart or SDP bootstrap here would make the second proxy see a
        // different request than a direct Codex -> CPA connection.  Keep the
        // original path, media type and body; only the routing model below is
        // forced away from a leaked surrounding chat model.
        if kind == PassthroughKind::Realtime
            && is_realtime_call_bootstrap_path(path_without_query(path_and_query))
            && let Some(session) = self.realtime_client_secret_session(&headers)
        {
            let (normalized_body, normalized_content_type) = match crate::ingress::build_bytes(
                self.inner.ingress.buffers.clone(),
                || {
                    apply_realtime_client_secret_session(
                        &body,
                        content_type.as_deref().unwrap_or(""),
                        &session,
                    )
                },
                |result| result.as_mut().ok().map(|value| &mut value.0),
            )
            .unwrap_or_else(Err)
            {
                Ok(value) => value,
                Err(reason) => {
                    if reason == crate::ingress::BUSY {
                        return error_response(StatusCode::TOO_MANY_REQUESTS, &[("error", reason)]);
                    }
                    self.record_rejected_client_with_metadata(
                        400,
                        reason,
                        None,
                        Some(purpose),
                        client_kind,
                        codex_metadata.clone(),
                        ClientDeclaredMetadata::from_headers(&headers),
                        Some(source_format),
                    );
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        &[("error", "invalid_request"), ("message", reason)],
                    );
                }
            };
            body = normalized_body;
            content_type = Some(normalized_content_type);
        }
        let mut outbound_json = None;
        let fields = if kind == PassthroughKind::GeminiGenerate {
            let Some(model) = gemini_model_from_path(path_without_query(path_and_query)) else {
                let reason = "Gemini model is required in the request path";
                self.record_rejected_client_with_metadata(
                    400,
                    reason,
                    None,
                    Some(purpose),
                    client_kind,
                    codex_metadata.clone(),
                    ClientDeclaredMetadata::from_headers(&headers),
                    Some(source_format),
                );
                return error_response(
                    StatusCode::BAD_REQUEST,
                    &[("error", "invalid_request"), ("message", reason)],
                );
            };
            NativePassthroughFields {
                model,
                stream: gemini_stream_path(path_without_query(path_and_query))
                    && path_and_query
                        .split_once('?')
                        .and_then(|(_, query)| decoded_query_value(query, "alt"))
                        .as_deref()
                        == Some("sse"),
            }
        } else if resource_intent {
            NativePassthroughFields {
                model: if kind == PassthroughKind::GeminiResource {
                    metadata_body_before_normalization
                        .as_ref()
                        .and_then(|body| body.get("model"))
                        .and_then(Value::as_str)
                        .map(|model| model.strip_prefix("models/").unwrap_or(model).to_string())
                        .unwrap_or_else(|| sumpter_core::routing::RESOURCE_ROUTING_MODEL.into())
                } else {
                    sumpter_core::routing::RESOURCE_ROUTING_MODEL.into()
                },
                stream: kind == PassthroughKind::GeminiResource
                    && (path_and_query.split_once('?').is_some_and(|(path, q)| {
                        path.contains("/interactions/")
                            && decoded_query_value(q, "stream").as_deref() == Some("true")
                    }) || metadata_body_before_normalization
                        .as_ref()
                        .and_then(|body| body.get("stream"))
                        .and_then(Value::as_bool)
                        == Some(true)),
            }
        } else if kind == PassthroughKind::Raw {
            // Raw requests are relayed byte-for-byte.  We only perform a
            // bounded, read-only JSON sniff to discover a top-level `model`
            // used for selecting the mapping; the original bytes are passed
            // unchanged to `request_build`.
            let body_model = raw_body_model_hint(&body, content_type.as_deref());
            let model = path_and_query
                .split_once('?')
                .and_then(|(_, query)| decoded_query_value(query, "model"))
                .map(|model| model.trim().to_string())
                .filter(|model| !model.is_empty())
                .or(body_model);
            let Some(model) = model else {
                let reason = "model is required for raw passthrough";
                self.record_rejected_client_with_metadata(
                    400,
                    reason,
                    None,
                    Some(purpose),
                    client_kind,
                    codex_metadata.clone(),
                    ClientDeclaredMetadata::from_headers(&headers),
                    Some(source_format),
                );
                return error_response(
                    StatusCode::BAD_REQUEST,
                    &[("error", "invalid_request"), ("message", reason)],
                );
            };
            NativePassthroughFields {
                model,
                stream: false,
            }
        } else if kind == PassthroughKind::Realtime {
            // CPA Live/Realtime bootstrap always uses Codex OAuth and maps
            // empty/`gpt-realtime*` names to `gpt-live-1-codex`. Sumpter uses
            // the Live capability to select providers, so voice bootstrap
            // must not inherit the surrounding chat model (the original
            // fable-5 failure).
            let query_model = path_and_query
                .split_once('?')
                .and_then(|(_, query)| decoded_query_value(query, "model"))
                .map(|model| model.trim().to_string())
                .filter(|model| !model.is_empty());
            let body_model = realtime_body_model(&body, content_type.as_deref());
            let sideband_model = self.live_session_model(path_and_query).flatten();
            let secret_model = self.realtime_client_secret_model(&headers);
            let intent = classify_realtime_intent(
                method,
                path_and_query,
                query_model.as_deref().or(body_model.as_deref()),
                sideband_model.as_deref(),
                secret_model.as_deref(),
                client_kind,
                body_indicates_codex_live(&body, content_type.as_deref()),
            );
            set_current_route_intent(match intent {
                RealtimeRouteIntent::CodexLive => "live",
                RealtimeRouteIntent::StandardRealtime => "realtime",
            });
            let model = resolve_realtime_route_model(
                config,
                method,
                path_and_query,
                query_model.or_else(|| realtime_body_model(&body, content_type.as_deref())),
                sideband_model,
                secret_model,
                intent,
            );
            NativePassthroughFields {
                model,
                stream: false,
            }
        } else if kind == PassthroughKind::Videos {
            let path = path_without_query(path_and_query);
            let multipart_model = if content_type
                .as_deref()
                .is_some_and(content_type_is_multipart)
            {
                match native_multipart_fields_with_default(
                    &body,
                    content_type.as_deref().unwrap_or(""),
                    "",
                ) {
                    Ok(fields) => Some(fields.model).filter(|model| !model.trim().is_empty()),
                    Err(reason) => {
                        self.record_rejected_client_with_metadata(
                            400,
                            reason,
                            None,
                            Some(purpose),
                            client_kind,
                            codex_metadata.clone(),
                            ClientDeclaredMetadata::from_headers(&headers),
                            Some(source_format),
                        );
                        return error_response(
                            StatusCode::BAD_REQUEST,
                            &[("error", "invalid_request"), ("message", reason)],
                        );
                    }
                }
            } else {
                None
            };
            let requested = path_and_query
                .split_once('?')
                .and_then(|(_, query)| decoded_query_value(query, "model"))
                .map(|model| model.trim().to_string())
                .filter(|model| !model.is_empty())
                .or_else(|| realtime_body_model(&body, content_type.as_deref()))
                .or(multipart_model);
            let model = if is_videos_lookup_path(path) {
                self.video_session_model(path)
                    .flatten()
                    .filter(|model| !model.trim().is_empty())
                    .or(requested)
                    .or_else(|| {
                        RoutePlanner::default_model_for_capability(
                            config,
                            sumpter_core::capability::ModelCapability::Video,
                        )
                    })
            } else {
                requested.or_else(|| {
                    RoutePlanner::default_model_for_capability(
                        config,
                        sumpter_core::capability::ModelCapability::Video,
                    )
                })
            };
            let Some(model) = model.filter(|model| !model.trim().is_empty()) else {
                let message = "no video-capable Provider";
                self.record_rejected_client_with_metadata(
                    503,
                    message,
                    None,
                    Some(purpose),
                    client_kind,
                    codex_metadata.clone(),
                    ClientDeclaredMetadata::from_headers(&headers),
                    Some(source_format),
                );
                return error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    &[("error", "no_video_provider"), ("message", message)],
                );
            };
            NativePassthroughFields {
                model,
                stream: false,
            }
        } else if content_type.as_deref().is_some_and(content_type_is_json) {
            outbound_json = metadata_body_before_normalization.or_else(|| {
                measure("json_parse", body.len(), || {
                    serde_json::from_slice::<Value>(&body)
                })
                .ok()
            });
            match outbound_json
                .as_ref()
                .ok_or("body is not JSON")
                .and_then(|value| native_json_value_fields(value, kind))
            {
                Ok(fields) => fields,
                Err(reason) => {
                    self.record_rejected_client_with_metadata(
                        400,
                        message_tokens::BODY_NOT_JSON,
                        None,
                        Some(purpose),
                        client_kind,
                        codex_metadata.clone(),
                        ClientDeclaredMetadata::from_headers(&headers),
                        Some(source_format),
                    );
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        &[("error", "invalid_request"), ("message", reason)],
                    );
                }
            }
        } else if kind == PassthroughKind::ImagesEdits
            && content_type
                .as_deref()
                .is_some_and(content_type_is_multipart)
        {
            match native_multipart_fields(&body, content_type.as_deref().unwrap_or("")) {
                Ok(fields) => fields,
                Err(reason) => {
                    self.record_rejected_client_with_metadata(
                        400,
                        reason,
                        None,
                        Some(purpose),
                        client_kind,
                        codex_metadata.clone(),
                        ClientDeclaredMetadata::from_headers(&headers),
                        Some(source_format),
                    );
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        &[("error", "invalid_request"), ("message", reason)],
                    );
                }
            }
        } else {
            let reason = "unsupported Content-Type for native OpenAI endpoint";
            self.record_rejected_client_with_metadata(
                400,
                reason,
                None,
                Some(purpose),
                client_kind,
                codex_metadata.clone(),
                ClientDeclaredMetadata::from_headers(&headers),
                Some(source_format),
            );
            return error_response(
                StatusCode::BAD_REQUEST,
                &[("error", "invalid_request"), ("message", reason)],
            );
        };

        let mut fields = fields;
        if matches!(
            kind,
            PassthroughKind::ImagesGenerations | PassthroughKind::ImagesEdits
        ) && !config.matches_model(&fields.model)
            && let Some(fallback) = RoutePlanner::default_model_for_capability(
                config,
                sumpter_core::capability::ModelCapability::Image,
            )
        {
            fields.model = fallback;
        }
        // CPA's Codex Live handler parses a multipart `session` part before
        // selecting an OAuth account and normalizes its model there.  A
        // Codex Desktop bootstrap can carry a leaked surrounding chat model
        // (for example `claude-fable-5`) in that JSON part.  The route model
        // above is already forced to `gpt-live-1-codex`, but forwarding the
        // stale multipart field would make CPA dispatch using the wrong
        // logical model.  Normalize only the Live session/model field; keep
        // SDP, MIME boundaries, and every unrelated part byte-for-byte.
        if kind == PassthroughKind::Realtime
            && fields.model == request_build::DEFAULT_CODEX_LIVE_MODEL
            && content_type
                .as_deref()
                .is_some_and(content_type_is_multipart)
        {
            body = match crate::ingress::build_bytes(
                self.inner.ingress.buffers.clone(),
                || {
                    rewrite_realtime_multipart_model(
                        &body,
                        content_type.as_deref().unwrap_or_default(),
                        &fields.model,
                    )
                },
                |body| Some(body),
            ) {
                Ok(body) => body,
                Err(reason) => {
                    return error_response(StatusCode::TOO_MANY_REQUESTS, &[("error", reason)]);
                }
            };
        }
        let routing_value = json!({
            "model": fields.model,
            "stream": fields.stream,
        });
        let request = RoutingRequest::from_value(&routing_value)
            .expect("native routing metadata is always a JSON object");
        self.handle_planned(
            config,
            request,
            source_format,
            headers,
            body.clone(),
            outbound_json.as_ref(),
            method,
            path_and_query,
            Some(ClientOut {
                dialect: None,
                passthrough_kind: kind,
                stream: fields.stream,
                passthrough: Some(body),
                content_type,
                terminal_dialect: match kind {
                    PassthroughKind::ImagesGenerations | PassthroughKind::ImagesEdits => {
                        SseDialect::OpenAiImages
                    }
                    PassthroughKind::Completions | PassthroughKind::Chat => SseDialect::OpenAiChat,
                    PassthroughKind::ClaudeCountTokens => SseDialect::Anthropic,
                    PassthroughKind::Responses
                    | PassthroughKind::ResponsesCompact
                    | PassthroughKind::AlphaSearch
                    | PassthroughKind::Raw
                    | PassthroughKind::Files
                    | PassthroughKind::Videos
                    | PassthroughKind::Realtime
                    | PassthroughKind::Models => SseDialect::OpenAiResponses,
                    PassthroughKind::GeminiGenerate
                    | PassthroughKind::GeminiSession
                    | PassthroughKind::GeminiResource => SseDialect::Gemini,
                },
                realtime_client_secret: is_realtime_client_secret_path(path_and_query),
            }),
            Some(purpose),
            client_kind,
            codex_metadata,
        )
        .await
    }
}

// Error strings never include request bytes or arbitrary header values.
async fn decode_inference_body_async(
    raw: bytes::Bytes,
    encoding: String,
) -> Result<bytes::Bytes, &'static str> {
    let resources = INBOUND_REQUEST_CONTEXT.with(|context| context.borrow().resources.clone());
    let permit = resources.decompression.acquire(1)?;
    let deadline = resources.deadline();
    let worker = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        decode_inference_body_limited(&raw, &encoding, &resources)
    });
    tokio::time::timeout_at(deadline, worker)
        .await
        .map_err(|_| "request_body_timeout")?
        .map_err(|_| "request_decompression_failed")?
}

fn decode_inference_body_limited(
    raw: &[u8],
    encoding: &str,
    resources: &crate::ingress::RequestResources,
) -> Result<bytes::Bytes, &'static str> {
    use std::io::Read;
    let mut decoder: Box<dyn Read + '_> = match encoding.trim().to_ascii_lowercase().as_str() {
        "zstd" => {
            let mut decoder =
                zstd::stream::read::Decoder::new(raw).map_err(|_| "invalid_zstd_request")?;
            let max_output = u64::from(resources.policy.max_decoded_body_mib) * 1024 * 1024;
            decoder
                .window_log_max(64 - max_output.saturating_sub(1).leading_zeros())
                .map_err(|_| "invalid_zstd_request")?;
            Box::new(decoder)
        }
        "gzip" => Box::new(flate2::read::MultiGzDecoder::new(raw)),
        _ => return Err("unsupported_request_content_encoding"),
    };
    let mut decoded = crate::ingress::Buffer::new(
        resources.buffers.clone(),
        resources.policy.max_decoded_body_mib as usize * crate::ingress::MIB,
    );
    let mut chunk = [0_u8; 64 * 1024];
    let _scratch = resources.buffers.acquire(chunk.len())?;
    loop {
        if resources.cancel.is_cancelled() {
            return Err("request_cancelled");
        }
        if tokio::time::Instant::now() >= resources.deadline() {
            return Err("request_body_timeout");
        }
        let length = decoder
            .read(&mut chunk)
            .map_err(|_| "invalid_compressed_request")?;
        if length == 0 {
            return Ok(decoded.into_bytes());
        }
        decoded.append(&chunk[..length])?;
    }
}

#[cfg(test)]
fn decode_inference_body(raw: &[u8], encoding: &str) -> Result<Vec<u8>, &'static str> {
    let policy = sumpter_core::request_policy::RequestPolicy::default();
    let resources = crate::ingress::Resources::new(&policy);
    let request = crate::ingress::RequestResources::new(policy.ingress, &resources);
    decode_inference_body_limited(raw, encoding, &request).map(|bytes| bytes.to_vec())
}

async fn read_inbound_body(body: Body) -> Result<bytes::Bytes, &'static str> {
    let resources = INBOUND_REQUEST_CONTEXT.with(|context| context.borrow().resources.clone());
    let mut timer = StageTimer::new("body_read", 0);
    let result = resources.read(body).await;
    if let Ok(bytes) = &result {
        timer.set_bytes(bytes.len());
    }
    result
}

fn inbound_body_status(message: &str) -> StatusCode {
    let normalized = message.to_ascii_lowercase();
    if normalized.contains("length limit")
        || normalized.contains("too large")
        || normalized.contains("too_large")
    {
        StatusCode::PAYLOAD_TOO_LARGE
    } else if message == "request_body_timeout" {
        StatusCode::REQUEST_TIMEOUT
    } else if message == crate::ingress::BUSY {
        StatusCode::TOO_MANY_REQUESTS
    } else {
        StatusCode::BAD_REQUEST
    }
}

fn inbound_body_error_code(message: &str) -> &str {
    if inbound_body_status(message) == StatusCode::PAYLOAD_TOO_LARGE {
        "request_body_too_large"
    } else if matches!(
        message,
        "request_body_timeout"
            | "ingress_capacity_exhausted"
            | "invalid_zstd_request"
            | "invalid_compressed_request"
            | "unsupported_request_content_encoding"
    ) {
        message
    } else {
        "request_body_read_failed"
    }
}

#[cfg(test)]
mod compression_tests {
    use super::*;
    #[test]
    fn codex_compressed_body_decodes_exact_json_and_rejects_invalid_encoding() {
        let raw = br#"{ "model":"test", "client_metadata":{"x-openai-subagent":"guardian"} }"#;
        let encoded = zstd::stream::encode_all(&raw[..], 1).unwrap();
        assert_eq!(decode_inference_body(&encoded, "zstd").unwrap(), raw);
        use std::io::Write;
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(raw).unwrap();
        assert_eq!(
            decode_inference_body(&gzip.finish().unwrap(), "gzip").unwrap(),
            raw
        );
        assert!(decode_inference_body(b"invalid", "zstd").is_err());
        assert!(decode_inference_body(b"invalid", "gzip").is_err());
        assert!(decode_inference_body(raw, "br").is_err());
    }

    #[tokio::test]
    async fn request_size_compressed_body_respects_configured_decoded_limit() {
        use crate::replay::{ReplayReply, ReplayTransport};
        use std::io::Write;
        use std::sync::Arc;
        let decoded_limit_mib = 1;
        let decoded_limit = decoded_limit_mib as usize * crate::ingress::MIB;
        let mut raw = br#"{"model":"size-model","input":""#.to_vec();
        let suffix = br#""}"#;
        raw.resize(decoded_limit - suffix.len(), b'x');
        raw.extend_from_slice(suffix);
        for encoding in ["zstd", "gzip"] {
            let policy = sumpter_core::request_policy::RequestPolicy {
                ingress: sumpter_core::request_policy::IngressPolicy {
                    max_decoded_body_mib: decoded_limit_mib,
                    ..Default::default()
                },
                ..Default::default()
            };
            let resources = crate::ingress::Resources::new(&policy);
            let request = crate::ingress::RequestResources::new(policy.ingress, &resources);
            let encode = |raw: &[u8]| {
                if encoding == "zstd" {
                    zstd::stream::encode_all(raw, 1).unwrap()
                } else {
                    let mut gzip =
                        flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                    gzip.write_all(raw).unwrap();
                    gzip.finish().unwrap()
                }
            };
            let encoded = encode(&raw);
            let decoded = decode_inference_body_limited(&encoded, encoding, &request).unwrap();
            assert!(
                decoded.as_ref() == raw.as_slice(),
                "{encoding}: exact limit"
            );
            drop(decoded);

            // The configured limit covers the entire JSON body, not only input.
            let mut oversized = raw.clone();
            oversized.insert(oversized.len() - suffix.len(), b'x');
            let encoded = encode(&oversized);
            assert_eq!(
                decode_inference_body_limited(&encoded, encoding, &request),
                Err("request_body_too_large"),
                "{encoding}: one byte above limit"
            );
            let transport = Arc::new(ReplayTransport::new([Ok(ReplayReply::ok("{}"))]));
            let config = AppConfig::from_json(
                &serde_json::json!({
                    "schemaVersion":6,
                    "listener":{"host":"127.0.0.1","port":0,"authToken":"size-test-token"},
                    "requestPolicy":{"ingress":{"maxDecodedBodyMib":decoded_limit_mib}},
                    "retry":{"maxDeferredRounds":0,"sessionStickyRetries":0},
                    "endpoints":[{"id":"size","name":"size","baseURL":"https://size.invalid",
                        "apiKey":"synthetic-token","protocol":"openai-responses","enabled":true,
                        "mappings":[{"clientPattern":"size-model","upstreamModel":"size-model"}]}]
                })
                .to_string(),
            )
            .unwrap()
            .normalized();
            let engine = Engine::new(config, None, transport.clone());
            let response = engine
                .handle_request(
                    Some("127.0.0.1".parse().unwrap()),
                    "POST",
                    "/v1/responses",
                    vec![
                        ("authorization".into(), "Bearer size-test-token".into()),
                        ("content-type".into(), "application/json".into()),
                        ("content-encoding".into(), encoding.into()),
                        ("content-length".into(), encoded.len().to_string()),
                    ],
                    Body::from(encoded),
                )
                .await;
            assert_eq!(
                response.status(),
                StatusCode::PAYLOAD_TOO_LARGE,
                "{encoding}"
            );
            let _ = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(transport.calls().is_empty());
        }
    }
}
