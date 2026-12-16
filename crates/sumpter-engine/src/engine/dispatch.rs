//! Dispatch implementation for the shared engine.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use axum::http::StatusCode;
use axum::response::Response;
use bytes::Bytes;
use rand::Rng;
use serde_json::Value;
use sumpter_core::ModelGroupSchedulingStrategy;
use sumpter_core::bridge;
use sumpter_core::config::{AppConfig, ProviderProtocol, RetryPolicy};
use sumpter_core::events::{
    ClientDeclaredMetadata, ClientKind, CodexMetadata, GrokMetadata, KIND_CLIENT, RuntimeEvent,
    RuntimeEventPhase, RuntimeFailureKind, RuntimeTransport, message_tokens, unix_to_apple_epoch,
};
use sumpter_core::routing::{
    PlannedEndpoint, RequestPurpose, RouteMode, RoutePlanError, RoutePlanner, RoutingRequest,
    inspector, sticky,
};
use sumpter_core::stream_terminal::{SseDialect, SseTerminal};

use crate::outbound::{TransportError, UpstreamTransport};
use crate::request_build::{self, PassthroughKind, PassthroughRequest};

use super::Engine;
use super::catalog::is_media_only_conversation_model;
use super::completion::CompletionGuard;
use super::context::{
    ClientMeta, ClientOut, current_request_context, header_value, observe_request_session,
    retain_codex_metadata_for_client, upstream_request_id,
};
use super::events::new_event_id;
use super::failure::FailureInfo;
use super::http_response::{error_response, proxy_failure_response};
use super::no_response::{BlockedRequest, Fingerprint, fingerprint};
use super::payload::realtime_client_secret_request_session;
use super::performance::StageTimer;
use super::protocol::{
    RealtimeRouteIntent, check_source_translation, classify_realtime_intent,
    endpoint_supports_codex_live, endpoint_supports_realtime_model, is_codex_live_family_path,
    is_codex_live_sideband_target, is_live_bootstrap_request, is_realtime_http_path,
    is_videos_lookup_path, path_without_query, realtime_client_secret_models_match,
    required_native_protocol,
};
use super::sessions::realtime_ephemeral_token;
use super::state::{RoundRobinKey, now_unix};

/// 跨轮重试退避：沿用旧 Python 版验证过的节奏，防止 0/0 无限重试在全故障时
/// 形成 busy loop。sleep future 被 drop 即取消，客户端断开不会留下后台重试。
const RETRY_BACKOFF_INITIAL_SECS: f64 = 0.5;
const RETRY_BACKOFF_FACTOR: f64 = 1.7;
const RETRY_BACKOFF_MAX_SECS: f64 = 30.0;
/// Native Realtime/Live bootstraps must not wait forever for response headers.
/// This is intentionally separate from the user-configurable ordinary request
/// timeout: `null` keeps the historical "client decides" behavior for text
/// and streaming APIs, while voice setup needs a proxy-side safety bound so a
/// dead upstream cannot leave an `inFlight` event forever.
const REALTIME_RESPONSE_TIMEOUT_SECS: f64 = 15.0;
pub(super) const MAX_RETRY_AFTER_SECS: f64 = 300.0;

type EndpointGroupOrder = (String, usize, i64, usize);

fn rotate_random_sticky_bucket(
    groups: &mut [EndpointGroupOrder],
    endpoints: &[PlannedEndpoint],
    sticky_preferred: Option<&str>,
    choose: impl FnOnce(usize) -> usize,
) {
    if sticky_preferred.is_some() {
        return;
    }
    let Some((first_group, rank, priority, _)) = groups.first() else {
        return;
    };
    let random_sticky = endpoints
        .iter()
        .find(|endpoint| endpoint.scheduling_group() == first_group)
        .is_some_and(|endpoint| {
            endpoint.scheduling_strategy == ModelGroupSchedulingStrategy::RandomSticky
        });
    if !random_sticky {
        return;
    }
    let bucket_len = groups
        .iter()
        .take_while(|(_, group_rank, group_priority, _)| {
            group_rank == rank && group_priority == priority
        })
        .count();
    if bucket_len > 1 {
        let offset = choose(bucket_len);
        groups[..bucket_len].rotate_left(offset % bucket_len);
    }
}

/// 首响应截止 = min(全局 responseTimeout, 映射级 failoverTimeout);皆 None 则不限。
fn effective_response_timeout(retry: &RetryPolicy, endpoint: &PlannedEndpoint) -> Option<f64> {
    match (
        retry.response_timeout_seconds,
        endpoint.failover_timeout_seconds,
    ) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Resolve the response-header deadline for one outbound request.  Ordinary
/// requests preserve the configured `null` semantics; native Realtime/Live
/// requests always receive a bounded fallback so a provider that accepts the
/// TCP connection but never emits headers cannot strand the client request.
fn effective_response_timeout_for_request(
    retry: &RetryPolicy,
    endpoint: &PlannedEndpoint,
    realtime_request: bool,
) -> Option<f64> {
    let configured = effective_response_timeout(retry, endpoint);
    if !realtime_request {
        return configured;
    }
    Some(
        configured
            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
            .unwrap_or(REALTIME_RESPONSE_TIMEOUT_SECS),
    )
}

/// Realtime/Live HTTP bootstraps are short setup exchanges, not long-lived
/// token streams.  Give their response body the same bounded idle guard when
/// the global stream setting is `null`; otherwise a provider that sends 200
/// headers and then stalls would still leave the client waiting forever.
pub(super) fn effective_stream_idle_timeout_for_request(
    retry: &RetryPolicy,
    realtime_request: bool,
) -> Option<f64> {
    if realtime_request {
        Some(
            retry
                .stream_idle_timeout_seconds
                .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
                .unwrap_or(REALTIME_RESPONSE_TIMEOUT_SECS),
        )
    } else {
        retry.stream_idle_timeout_seconds
    }
}

/// Enforce the response-header deadline at the engine boundary as well as in
/// the concrete transport.  The built-in reqwest transport already honors the
/// argument, but keeping this guard here makes the contract robust for replay
/// and platform test transports too: a provider future that ignores the hint
/// still cannot keep a Live request in flight forever.
async fn send_streaming_with_deadline(
    transport: &Arc<dyn UpstreamTransport>,
    request: crate::outbound::OutboundRequest,
    timeout_seconds: Option<f64>,
    upload_stall_timeout_seconds: u32,
) -> Result<crate::outbound::UpstreamResponse, TransportError> {
    let timeout = timeout_seconds.and_then(|seconds| {
        (seconds.is_finite() && seconds >= 0.0).then(|| Duration::from_secs_f64(seconds))
    });
    let upload_stall = (upload_stall_timeout_seconds > 0)
        .then(|| Duration::from_secs(u64::from(upload_stall_timeout_seconds)));
    let send = transport.send_streaming_with_stall(request, timeout, upload_stall);
    match timeout {
        Some(deadline) => tokio::time::timeout(deadline, send)
            .await
            .map_err(|_| TransportError::Timeout)?,
        None => send.await,
    }
}

/// 一轮 failover 遍历的聚合状态。
struct RoundState {
    retryable_failures: u64,
    /// 除 HTTP 500 外触发 `sessionStickyRetries` 的故障数。
    sticky_retryable_failures: u64,
    /// 当前轮上游返回的数字 Retry-After，取最大值并与指数退避共同生效。
    retry_after_seconds: Option<f64>,
    /// 本轮所有 429 尝试中的最小冷却秒数；用于判断多入口是否全部处于超长冷却。
    min_429_retry_after_seconds: Option<f64>,
    /// 本轮是否存在非超长冷却 429 的失败（如短冷却 429、503 或连接错误）。
    had_non_far_429_failure: bool,
    /// 本轮是否存在 429/503 之外的失败（连接错误、5xx、本地拒绝等）。
    /// 仅当本轮全部失败都是可延迟的上游限流/暂不可用时，时长闸才接管轮数限制。
    had_non_rate_limit_failure: bool,
    /// 最后一次真实失败决定最终 API 反馈；不能让较早的 HTTP 502 覆盖随后发生的
    /// DNS/TCP/TLS 失败，也不能把本地传输错误冒充成“上游返回 502”。
    last_failure: Option<FailureInfo>,
}

const FAR_RESET_RETRY_THRESHOLD_SECS: f64 = 300.0;

impl RoundState {
    fn note_retry_after(&mut self, headers: &[(String, String)]) {
        let Some(seconds) = retry_after_seconds(headers) else {
            return;
        };
        self.retry_after_seconds = Some(
            self.retry_after_seconds
                .map_or(seconds, |current| current.max(seconds)),
        );
    }

    fn far_reset_429_only(&self) -> bool {
        !self.had_non_far_429_failure && self.min_429_retry_after_seconds.is_some()
    }

    fn note_failure(&mut self, status: Option<u16>, retry_after: Option<f64>) {
        if !matches!(status, Some(429 | 503)) {
            self.had_non_rate_limit_failure = true;
        }
        if status == Some(429)
            && let Some(seconds) = retry_after
            && seconds.is_finite()
            && seconds > FAR_RESET_RETRY_THRESHOLD_SECS
        {
            self.min_429_retry_after_seconds = Some(
                self.min_429_retry_after_seconds
                    .map_or(seconds, |current| current.min(seconds)),
            );
        } else {
            self.had_non_far_429_failure = true;
        }
    }
}

pub(super) fn retry_after_seconds(headers: &[(String, String)]) -> Option<f64> {
    retry_after_seconds_at(headers, now_unix())
}

pub(super) fn raw_retry_after_seconds(headers: &[(String, String)]) -> Option<f64> {
    raw_retry_after_seconds_at(headers, now_unix())
}

/// Parse both RFC 7231 delta-seconds and HTTP-date forms. Values are bounded
/// before they enter retry sleeps or client responses, so a malicious upstream
/// cannot stall the sidecar for hours. The `now` parameter keeps unit tests
/// deterministic and makes the date-vs-delta distinction explicit.
fn retry_after_seconds_at(headers: &[(String, String)], now: f64) -> Option<f64> {
    raw_retry_after_seconds_at(headers, now).map(|seconds| seconds.min(MAX_RETRY_AFTER_SECS))
}

fn raw_retry_after_seconds_at(headers: &[(String, String)], now: f64) -> Option<f64> {
    const MAX_FINITE_RETRY_AFTER_SECS: f64 = 86_400.0 * 365.0;
    headers
        .iter()
        .filter(|(name, _)| {
            name.eq_ignore_ascii_case("retry-after") || name.eq_ignore_ascii_case("retry-after-ms")
        })
        .filter_map(|(name, value)| {
            let value = value.trim();
            if name.eq_ignore_ascii_case("retry-after-ms") {
                return value
                    .parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite() && *n >= 0.0)
                    .map(|n| (n / 1000.0).min(MAX_FINITE_RETRY_AFTER_SECS));
            }
            let seconds = value
                .parse::<f64>()
                .ok()
                .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
                .or_else(|| {
                    let timestamp = httpdate::parse_http_date(value)
                        .ok()?
                        .duration_since(UNIX_EPOCH)
                        .ok()?
                        .as_secs_f64();
                    Some((timestamp - now).max(0.0))
                })?;
            Some(seconds.min(MAX_FINITE_RETRY_AFTER_SECS))
        })
        .reduce(f64::max)
}

pub(super) fn retry_backoff_delay(round: i64, retry_after_seconds: Option<f64>) -> Duration {
    use rand::Rng;
    retry_backoff_with_jitter(
        round,
        retry_after_seconds,
        rand::rng().random_range(0.0..=1.0),
    )
}

pub(super) fn retry_backoff_with_jitter(
    round: i64,
    retry_after_seconds: Option<f64>,
    fraction: f64,
) -> Duration {
    let exponent = (round - 1).clamp(0, 64) as i32;
    let exponential = (RETRY_BACKOFF_INITIAL_SECS * RETRY_BACKOFF_FACTOR.powi(exponent))
        .min(RETRY_BACKOFF_MAX_SECS);
    let retry_after = retry_after_seconds
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .unwrap_or(0.0)
        .min(MAX_RETRY_AFTER_SECS);
    // Positive jitter never retries before the provider's minimum delay.
    let minimum = exponential.max(retry_after);
    Duration::from_secs_f64(
        (minimum + fraction.clamp(0.0, 1.0) * (minimum * 0.2).min(1.0)).min(MAX_RETRY_AFTER_SECS),
    )
}

fn retry_fits_budget(started: tokio::time::Instant, limit: f64, delay: Duration) -> bool {
    limit <= 0.0 || started.elapsed().as_secs_f64() + delay.as_secs_f64() < limit
}

fn is_pre_execution_rejection(failure: Option<&FailureInfo>) -> bool {
    failure
        .is_some_and(|failure| matches!(failure.upstream_status_code, Some(401 | 402 | 403 | 429)))
}

pub(super) fn prioritize_compaction_seal_endpoint(
    endpoints: &mut [PlannedEndpoint],
    preferred_endpoint_id: Option<&str>,
) {
    let Some(preferred) = preferred_endpoint_id else {
        return;
    };
    if let Some(pos) = endpoints
        .iter()
        .position(|endpoint| endpoint.endpoint_id == preferred)
        && pos > 0
    {
        endpoints[..=pos].rotate_right(1);
    }
}
impl Engine {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn handle_planned(
        &self,
        config: &AppConfig,
        request: RoutingRequest,
        source_format: ProviderProtocol,
        headers: Vec<(String, String)>,
        inbound_body: Bytes,
        translation_body: Option<&Value>,
        method: &str,
        path_and_query: &str,
        client_out: Option<ClientOut>,
        purpose_override: Option<RequestPurpose>,
        client_kind: ClientKind,
        codex_metadata: Option<CodexMetadata>,
    ) -> Response {
        if let Some(context) = super::context::current_request_context() {
            context.resources.finish_preprocessing();
        }
        let route_timer = StageTimer::new("route_check", inbound_body.len());
        let mut request = request;
        let mut suffix = None;
        if request.model.ends_with(')')
            && matches!(
                source_format,
                ProviderProtocol::OpenAI | ProviderProtocol::OpenAIResponses
            )
            && let Some((base, effort)) = super::catalog::extension_suffix(
                config,
                &request.model,
                &self.inner.endpoint_capabilities.read().unwrap(),
                source_format,
            )
        {
            request.model = base;
            suffix = Some(effort);
        }
        let observed_session = observe_request_session(client_kind, &headers, &request.raw);
        let purpose = purpose_override.unwrap_or_else(|| inspector::request_purpose(&request));
        // 该形状告警只用于 Claude Code 的 Anthropic 内部辅助请求。
        // Codex/Responses 转成 Anthropic 后同样可能是「system + 单条 user + 无 tools」,
        // 但这是正常的 OpenAI 请求形状，不能误报为 Claude 指纹失配。
        let unmatched_no_tools =
            client_kind == ClientKind::ClaudeCode && inspector::is_unmatched_no_tools(&request);
        let media_passthrough = client_out.as_ref().is_some_and(|client| {
            matches!(
                client.passthrough_kind,
                PassthroughKind::ImagesGenerations
                    | PassthroughKind::ImagesEdits
                    | PassthroughKind::Videos
                    | PassthroughKind::Files
                    | PassthroughKind::Realtime
                    | PassthroughKind::Models
                    | PassthroughKind::GeminiGenerate
                    | PassthroughKind::GeminiSession
                    | PassthroughKind::GeminiResource
                    | PassthroughKind::Raw
            )
        });
        if !media_passthrough && is_media_only_conversation_model(&request.model) {
            let message = "image and video models are only supported on /v1/images and /v1/videos";
            self.record_rejected_client_with_metadata(
                400,
                message,
                Some(request.model.clone()),
                Some(purpose),
                client_kind,
                codex_metadata.clone(),
                ClientDeclaredMetadata::from_headers(&headers),
                Some(source_format),
            );
            return error_response(
                StatusCode::BAD_REQUEST,
                &[("error", "invalid_request"), ("message", message)],
            );
        }
        if !media_passthrough && !config.request_policy.tool_loop.is_default() {
            let fallback_raw = if request.messages.is_empty() && translation_body.is_none() {
                serde_json::from_slice::<Value>(&inbound_body).ok()
            } else {
                None
            };
            let raw_ref = translation_body.or(fallback_raw.as_ref());
            if let Some(detected) = sumpter_core::tool_loop::detect_tool_loop_with_raw(
                &request,
                raw_ref,
                &config.request_policy.tool_loop,
            ) {
                let message = format!(
                    "repeated tool invocation detected ({}, count={})",
                    detected.tool_name, detected.repeat_count
                );
                self.record_rejected_client_with_metadata(
                    422,
                    &message,
                    Some(request.model.clone()),
                    Some(purpose),
                    client_kind,
                    codex_metadata.clone(),
                    ClientDeclaredMetadata::from_headers(&headers),
                    Some(source_format),
                );
                return super::http_response::json_response(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    &serde_json::json!({
                        "error": "tool_loop_detected",
                        "reason": detected.reason,
                        "tool": detected.tool_name,
                        "repeatCount": detected.repeat_count,
                        "message": message,
                    }),
                );
            }
        }
        // dialect 入站(OpenAI chat/Responses)有两种归宿:落到同协议上游可以按字节
        // 透传,落到 Anthropic 上游必须走翻译面。所以不能一看到 passthrough body 就
        // 认定透传 —— `plan_for_passthrough` 不做协议 gate,会把 route_mode 恒定压成
        // Native,翻译面永远走不到,客户端拿到的是上游原始 SSE 而不是自己协议的响应。
        //
        // 先按协议 gate 规划一次探真实 route_mode,只有首选入口确实是 Native 才透传。
        // 这份计划随后**原样复用**给下面的调度:重新用 `plan_for_passthrough` 规划会把
        // 严格规划已排除的异协议入口重新放回候选并标成 Native,于是优先级或旧粘性可以
        // 让请求原生发往一个不同协议的入口(客户端拿到看不懂的响应体)。
        let mut client_out = client_out;
        let dialect_plan = client_out
            .as_ref()
            .filter(|client| client.dialect.is_some())
            .map(|_| RoutePlanner::plan_for_source(&request, config, source_format));
        let passthrough_intent = client_out.as_ref().is_some_and(|client| {
            client.passthrough.is_some()
                && match &dialect_plan {
                    // 没有方言要转换(原生 Anthropic 入站):按字节转发是原语义。
                    None => true,
                    Some(Ok(plan)) => {
                        plan.endpoints.first().map(|endpoint| endpoint.route_mode)
                            == Some(RouteMode::Native)
                    }
                    Some(Err(_)) => false,
                }
        });
        // 判定为翻译面时把 passthrough body 一并清掉:下游还有多处直接看
        // `client.passthrough`(最关键的是 `bridging`,它决定响应 content-type 与
        // 是否启用客户端桥),留着会让那些地方继续以为这是按字节透传。
        if !passthrough_intent && let Some(client) = &mut client_out {
            client.passthrough = None;
        }
        if matches!(self.live_session_endpoint(path_and_query), Some(None)) {
            let is_live = is_codex_live_sideband_target(path_and_query);
            let message = "Realtime session is unknown or expired";
            let status = if is_live {
                StatusCode::GONE
            } else {
                StatusCode::NOT_FOUND
            };
            let error = if is_live {
                "live_session_expired"
            } else {
                "realtime_call_not_found"
            };
            self.record_rejected_client_with_metadata(
                status.as_u16().into(),
                message,
                Some(request.model.clone()),
                Some(purpose),
                client_kind,
                codex_metadata.clone(),
                ClientDeclaredMetadata::from_headers(&headers),
                Some(source_format),
            );
            return error_response(status, &[("error", error), ("message", message)]);
        }
        let passthrough_kind = client_out.as_ref().map(|client| client.passthrough_kind);
        let mut plan = match if passthrough_kind == Some(PassthroughKind::GeminiResource) {
            RoutePlanner::plan_for_gemini_resource(
                config,
                super::context::header_value(&headers, "x-sumpter-endpoint-id"),
                path_without_query(path_and_query)
                    .split('/')
                    .any(|part| part == "files" || part.starts_with("files:"))
                    .then_some(sumpter_core::capability::ModelCapability::Files),
                Some(&request),
            )
        } else if passthrough_kind == Some(PassthroughKind::Files) {
            RoutePlanner::plan_for_resource_capability(
                config,
                source_format,
                sumpter_core::capability::ModelCapability::Files,
            )
        } else if passthrough_kind == Some(PassthroughKind::Models) {
            RoutePlanner::plan_for_resource(config, source_format)
        } else if matches!(
            passthrough_kind,
            Some(PassthroughKind::ImagesGenerations | PassthroughKind::ImagesEdits)
        ) {
            RoutePlanner::plan_for_capability(
                &request,
                config,
                source_format,
                sumpter_core::capability::ModelCapability::Image,
            )
        } else if passthrough_kind == Some(PassthroughKind::Videos) {
            RoutePlanner::plan_for_capability(
                &request,
                config,
                source_format,
                sumpter_core::capability::ModelCapability::Video,
            )
        } else if passthrough_kind == Some(PassthroughKind::Realtime) {
            // Both public Realtime and Codex Live use the voice capability;
            // the classifier below decides the protocol variant, while the
            // planner must select a capability-qualified endpoint first.
            RoutePlanner::plan_for_capability(
                &request,
                config,
                source_format,
                sumpter_core::capability::ModelCapability::Live,
            )
        } else if let Some(plan) = dialect_plan {
            // dialect 入站复用上面那份严格计划:候选集合、协议判定与透传判断
            // 必须来自同一次规划,否则两者会给出互相矛盾的结论。
            plan
        } else if passthrough_intent {
            RoutePlanner::plan_for_passthrough(&request, config, source_format)
        } else {
            RoutePlanner::plan_for_source(&request, config, source_format)
        } {
            Ok(plan) => plan,
            Err(e) => {
                let capability_error = match &e {
                    RoutePlanError::NoProviderForCapability { capability } => {
                        Some(capability.as_str())
                    }
                    _ => None,
                };
                let is_live = client_out.as_ref().is_some_and(|client| {
                    client.passthrough_kind == PassthroughKind::Realtime
                        && classify_realtime_intent(
                            method,
                            path_and_query,
                            Some(&request.model),
                            None,
                            None,
                            client_kind,
                            false,
                        ) == RealtimeRouteIntent::CodexLive
                });
                let (status, error) = if is_live {
                    (StatusCode::SERVICE_UNAVAILABLE, "no_live_provider")
                } else if capability_error == Some("video") {
                    (StatusCode::SERVICE_UNAVAILABLE, "no_video_provider")
                } else if capability_error == Some("image") {
                    (StatusCode::BAD_REQUEST, "no_image_provider")
                } else if capability_error == Some("files") {
                    (StatusCode::SERVICE_UNAVAILABLE, "no_files_provider")
                } else {
                    (StatusCode::BAD_REQUEST, "route_planning")
                };
                self.record_rejected_client_with_metadata(
                    status.as_u16().into(),
                    &e.to_string(),
                    Some(request.model.clone()),
                    Some(purpose),
                    client_kind,
                    codex_metadata.clone(),
                    ClientDeclaredMetadata::from_headers(&headers),
                    Some(source_format),
                );
                return error_response(status, &[("error", error), ("message", &e.to_string())]);
            }
        };
        if let Some(effort) = suffix {
            for endpoint in &mut plan.endpoints {
                endpoint.effort_override.get_or_insert(effort);
            }
        }
        let realtime_intent = client_out.as_ref().is_some_and(|client| {
            client.passthrough.is_some() && client.passthrough_kind == PassthroughKind::Realtime
        });
        // 判据是**目标协议**而不是入站 kind:会话操作现在也能落到 Gemini 入口
        // (反之亦然),只看入站 kind 会漏掉「OpenAI 入站 → Gemini 入口」这条路。
        // 映射写错会让请求在上游变成一次莫名其妙的 404,不如在这里直接拒绝。
        if plan.endpoints.iter().any(|endpoint| {
            endpoint.protocol == ProviderProtocol::Gemini
                && !request_build::valid_gemini_model(&endpoint.upstream_model)
        }) {
            let message = "Gemini upstream model must be a safe model ID or namespace/model ID, optionally prefixed with models/";
            self.record_rejected_client_with_metadata(
                400,
                message,
                Some(request.model.clone()),
                Some(purpose),
                client_kind,
                None,
                ClientDeclaredMetadata::from_headers(&headers),
                Some(source_format),
            );
            return error_response(
                StatusCode::BAD_REQUEST,
                &[("error", "invalid_gemini_mapping"), ("message", message)],
            );
        }
        if realtime_intent {
            // A text-only Anthropic endpoint must never receive an OpenAI
            // Realtime/Quicksilver request merely because it has a broad or
            // stale model mapping (the original fable-5 failure mode).
            let codex_live = classify_realtime_intent(
                method,
                path_and_query,
                Some(&request.model),
                self.live_session_model(path_and_query).flatten().as_deref(),
                self.realtime_client_secret_model(&headers).as_deref(),
                client_kind,
                false,
            ) == RealtimeRouteIntent::CodexLive;
            plan.endpoints.retain(|endpoint| {
                endpoint.protocol != ProviderProtocol::Anthropic
                    && endpoint_supports_realtime_model(
                        config,
                        &endpoint.endpoint_id,
                        &request.model,
                    )
                    && (!codex_live || endpoint_supports_codex_live(config, &endpoint.endpoint_id))
            });
            if plan.endpoints.is_empty() {
                let is_live = codex_live;
                let message = "no Realtime-compatible Provider";
                self.record_rejected_client_with_metadata(
                    if is_live { 503 } else { 400 },
                    message,
                    Some(request.model.clone()),
                    Some(purpose),
                    client_kind,
                    codex_metadata.clone(),
                    ClientDeclaredMetadata::from_headers(&headers),
                    Some(source_format),
                );
                return error_response(
                    if is_live {
                        StatusCode::SERVICE_UNAVAILABLE
                    } else {
                        StatusCode::BAD_REQUEST
                    },
                    &[
                        (
                            "error",
                            if is_live {
                                "no_live_provider"
                            } else {
                                "no_compatible_protocol"
                            },
                        ),
                        ("message", message),
                    ],
                );
            }
        }
        if let Some(session) = self.live_session_endpoint(path_and_query) {
            let is_live = is_codex_live_sideband_target(path_and_query);
            match session {
                Some(endpoint_id) => {
                    plan.endpoints
                        .retain(|endpoint| endpoint.endpoint_id == endpoint_id);
                    if plan.endpoints.is_empty() {
                        let message =
                            "Realtime session is no longer available on its originating endpoint";
                        self.record_rejected_client_with_metadata(
                            410,
                            message,
                            Some(request.model.clone()),
                            Some(purpose),
                            client_kind,
                            codex_metadata.clone(),
                            ClientDeclaredMetadata::from_headers(&headers),
                            Some(source_format),
                        );
                        return error_response(
                            StatusCode::GONE,
                            &[
                                (
                                    "error",
                                    if is_live {
                                        "live_session_expired"
                                    } else {
                                        "realtime_call_not_found"
                                    },
                                ),
                                ("message", message),
                            ],
                        );
                    }
                }
                None => {
                    let message = "Realtime session is unknown or expired";
                    let status = if is_live {
                        StatusCode::GONE
                    } else {
                        StatusCode::NOT_FOUND
                    };
                    let error = if is_live {
                        "live_session_expired"
                    } else {
                        "realtime_call_not_found"
                    };
                    self.record_rejected_client_with_metadata(
                        status.as_u16().into(),
                        message,
                        Some(request.model.clone()),
                        Some(purpose),
                        client_kind,
                        codex_metadata.clone(),
                        ClientDeclaredMetadata::from_headers(&headers),
                        Some(source_format),
                    );
                    return error_response(status, &[("error", error), ("message", message)]);
                }
            }
        }
        if passthrough_kind == Some(PassthroughKind::Videos) {
            let video_path = path_without_query(path_and_query);
            if is_videos_lookup_path(video_path) {
                match self.video_session_endpoint(video_path) {
                    Some(Some(endpoint_id)) => {
                        plan.endpoints
                            .retain(|endpoint| endpoint.endpoint_id == endpoint_id);
                        if plan.endpoints.is_empty() {
                            let message =
                                "Video session is no longer available on its originating endpoint";
                            self.record_rejected_client_with_metadata(
                                410,
                                message,
                                Some(request.model.clone()),
                                Some(purpose),
                                client_kind,
                                codex_metadata.clone(),
                                ClientDeclaredMetadata::from_headers(&headers),
                                Some(source_format),
                            );
                            return error_response(
                                StatusCode::GONE,
                                &[("error", "video_session_expired"), ("message", message)],
                            );
                        }
                    }
                    Some(None) => {
                        let message = "Video session is unknown or expired";
                        self.record_rejected_client_with_metadata(
                            404,
                            message,
                            Some(request.model.clone()),
                            Some(purpose),
                            client_kind,
                            codex_metadata.clone(),
                            ClientDeclaredMetadata::from_headers(&headers),
                            Some(source_format),
                        );
                        return error_response(
                            StatusCode::NOT_FOUND,
                            &[("error", "video_session_not_found"), ("message", message)],
                        );
                    }
                    None => {}
                }
            }
        }
        if passthrough_intent
            && is_realtime_http_path(path_without_query(path_and_query))
            && let Some(expected_model) = self.realtime_client_secret_model(&headers)
            && !realtime_client_secret_models_match(&expected_model, &request.model)
        {
            let message = "Realtime client secret is not valid for the requested model";
            self.record_rejected_client_with_metadata(
                403,
                message,
                Some(request.model.clone()),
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
        if passthrough_intent
            && is_realtime_http_path(path_without_query(path_and_query))
            && let Some(endpoint_id) = self.realtime_client_secret_endpoint(&headers)
        {
            plan.endpoints
                .retain(|endpoint| endpoint.endpoint_id == endpoint_id);
            if plan.endpoints.is_empty() {
                let message = "Realtime client secret is not valid for the requested endpoint";
                self.record_rejected_client_with_metadata(
                    403,
                    message,
                    Some(request.model.clone()),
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

        // 原生专用请求(Compact、count_tokens、Gemini 辅助操作等)在目标协议上必须
        // 原生承接:它们没有转换面。有转换面的会话请求由各自的 kind 返回 None。
        if let Some(required) = client_out
            .as_ref()
            .and_then(|client| required_native_protocol(client.passthrough_kind))
        {
            plan.endpoints.retain(|endpoint| {
                endpoint.route_mode == RouteMode::Native && endpoint.protocol == required
            });
            if plan.endpoints.is_empty() {
                let message = format!("no compatible Provider for {}", required.token());
                self.record_rejected_client_with_metadata(
                    400,
                    &message,
                    Some(request.model.clone()),
                    Some(purpose),
                    client_kind,
                    codex_metadata.clone(),
                    ClientDeclaredMetadata::from_headers(&headers),
                    Some(source_format),
                );
                return error_response(
                    StatusCode::BAD_REQUEST,
                    &[("error", "no_compatible_protocol"), ("message", &message)],
                );
            }
        }

        // Raw data-plane requests bypass the legacy bridge capability checker:
        // the selected Provider owns the protocol contract and receives the
        // original request. The branch remains for internal non-raw callers.
        if client_out
            .as_ref()
            .is_none_or(|client| client.dialect.is_some())
        {
            // Lazy cross-protocol conversion: OpenAI Chat / Responses requests
            // arrive with a lightweight `RoutingRequest` when planned; only
            // execute full `*_to_anthropic` conversion when at least one
            // candidate uses `RouteMode::Translated`.
            if plan
                .endpoints
                .iter()
                .any(|endpoint| endpoint.route_mode == RouteMode::Translated)
                && let Some(body) = translation_body
                && matches!(
                    source_format,
                    ProviderProtocol::OpenAI | ProviderProtocol::OpenAIResponses
                )
            {
                let conversion_timer = StageTimer::new("protocol_conversion", inbound_body.len());
                let converted = match source_format {
                    ProviderProtocol::OpenAI => sumpter_core::bridge_in::chat_to_anthropic(body),
                    ProviderProtocol::OpenAIResponses => {
                        sumpter_core::bridge_in::responses_to_anthropic(body)
                    }
                    _ => unreachable!(),
                };
                drop(conversion_timer);
                if let Ok(value) = converted
                    && let Some(mut full_req) = RoutingRequest::from_value_owned(value)
                {
                    full_req.model = request.model;
                    request = full_req;
                }
            }
            if source_format == ProviderProtocol::OpenAIResponses
                && let Some(body) = translation_body
                && let Err(bridge::TranslationError::UnsupportedField(field)) =
                    sumpter_core::bridge_in::check_responses_native_only(body)
            {
                let target = plan
                    .endpoints
                    .first()
                    .map(|endpoint| endpoint.protocol.token())
                    .unwrap_or("unknown");
                if !plan
                    .endpoints
                    .iter()
                    .any(|endpoint| endpoint.route_mode == RouteMode::Native)
                {
                    let message = format!(
                        "unsupported_field {field} ({} -> {target})",
                        source_format.token()
                    );
                    self.record_rejected_client_with_metadata(
                        400,
                        &message,
                        Some(request.model.clone()),
                        Some(purpose),
                        client_kind,
                        None,
                        ClientDeclaredMetadata::from_headers(&headers),
                        Some(source_format),
                    );
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        &[
                            ("error", "unsupported_field"),
                            ("field", &field),
                            ("sourceFormat", source_format.token()),
                            ("targetFormat", target),
                            ("message", &message),
                        ],
                    );
                }
            }
            // 候选被剔除时保留**第一条**具体原因。转换失败与「没有入口承接这个模型」
            // 是两类问题:前者要告诉用户是哪个字段表达不了,否则客户端只看到
            // 「no compatible Provider」,无法判断到底是配置问题还是能力缺口。
            let mut capability_error: Option<bridge::TranslationError> = None;
            let mut source_check = None;
            let mut capability_cache: HashMap<
                (&'static str, bool),
                Result<(), bridge::TranslationError>,
            > = HashMap::new();
            plan.endpoints.retain(|endpoint| {
                if endpoint.route_mode == RouteMode::Native {
                    return true;
                }
                if let Err(error) =
                    request_build::translation_controls(endpoint, &request, translation_body)
                {
                    capability_error.get_or_insert(error);
                    return false;
                }
                let server_retrieval =
                    request_build::server_retrieval_enabled(endpoint, &request, purpose);
                let key = (endpoint.protocol.token(), server_retrieval);
                let result = capability_cache.entry(key).or_insert_with(|| {
                    source_check
                        .get_or_insert_with(|| {
                            check_source_translation(
                                source_format,
                                path_without_query(path_and_query),
                                &request,
                                translation_body,
                            )
                        })
                        .clone()?;
                    bridge::check_anthropic_translation(
                        &request,
                        endpoint.protocol,
                        server_retrieval,
                    )
                });
                match result {
                    Ok(()) => true,
                    Err(error) => {
                        capability_error.get_or_insert_with(|| error.clone());
                        false
                    }
                }
            });
            if plan.endpoints.is_empty() {
                let (error_code, message) = match capability_error {
                    Some(error) => ("unsupported_translation", error.to_string()),
                    None => (
                        "no_compatible_protocol",
                        format!("no compatible Provider for {}", source_format.token()),
                    ),
                };
                self.record_rejected_client_with_metadata(
                    400,
                    &message,
                    Some(request.model.clone()),
                    Some(purpose),
                    client_kind,
                    codex_metadata.clone(),
                    ClientDeclaredMetadata::from_headers(&headers),
                    Some(source_format),
                );
                return error_response(
                    StatusCode::BAD_REQUEST,
                    &[("error", error_code), ("message", &message)],
                );
            }
        }

        // 「首选是 Translated 就清 client.passthrough」的补救原本在这里,已前移到
        // passthrough_intent:排在 plan 之后时,route_mode 已经被 plan_for_passthrough
        // 压成 Native,条件永不成立。

        // 入站 Token 配额与模型白名单在路由定型后按 effective_model 校验（覆盖分流规则改写），
        // 无具体模型的资源透传请求跳过白名单只校验 RPM/日配额。
        if let Some(token) =
            current_request_context().and_then(|context| context.inbound_token.clone())
            && let Some(limits) = config.request_policy.inbound_tokens.get(&token.id)
        {
            let synthetic_resource = plan.effective_model.is_empty()
                || plan.effective_model == sumpter_core::routing::RESOURCE_ROUTING_MODEL;
            let effective_limits = if synthetic_resource && !limits.allowed_models.is_empty() {
                let mut cloned = limits.clone();
                cloned.allowed_models.clear();
                std::borrow::Cow::Owned(cloned)
            } else {
                std::borrow::Cow::Borrowed(limits)
            };
            if let Err(rejection) = self.inner.quota.check_and_record_request(
                &format!("token:{}", token.id),
                &plan.effective_model,
                effective_limits.as_ref(),
            ) {
                let status = rejection.status_code();
                let message = rejection.message();
                self.record_rejected_client_with_metadata(
                    status.as_u16().into(),
                    message,
                    Some(plan.effective_model.clone()),
                    Some(purpose),
                    client_kind,
                    codex_metadata.clone(),
                    ClientDeclaredMetadata::from_headers(&headers),
                    Some(source_format),
                );
                let mut response = super::http_response::json_response(
                    status,
                    &serde_json::json!({
                        "error": rejection.error_code(),
                        "message": message,
                    }),
                );
                if let Some(retry_after) = rejection.retry_after_secs() {
                    let cap = config
                        .request_policy
                        .effective_client_retry_after_cap(MAX_RETRY_AFTER_SECS)
                        .ceil()
                        .max(1.0) as u64;
                    let capped = retry_after.min(cap);
                    if let Ok(value) = axum::http::HeaderValue::from_str(&capped.to_string()) {
                        response.headers_mut().insert("retry-after", value);
                    }
                }
                return response;
            }
        }

        let observed_session_id = observed_session.map(|(id, _)| id);
        let session_identity =
            sticky::resolve_session_identity(&request, observed_session_id.as_deref());
        let sticky_key = sticky::StickyKey::new(
            session_identity,
            plan.effective_model.clone(),
            plan.feature_rule_id.clone(),
        );
        let session_key = sticky_key.session_key();
        // Conversation candidates have already passed source and target checks
        // above. Opaque resources are native and need no bridge validation.
        let compaction_seal_endpoint = if matches!(
            passthrough_kind,
            Some(PassthroughKind::Responses | PassthroughKind::ResponsesCompact)
        ) {
            let owned_body = if translation_body.is_none()
                && inbound_body
                    .windows(b"compaction".len())
                    .any(|window| window == b"compaction")
            {
                serde_json::from_slice::<Value>(&inbound_body).ok()
            } else {
                None
            };
            translation_body
                .or(owned_body.as_ref())
                .and_then(|body| body.get("input"))
                .or_else(|| request.raw.get("input"))
                .and_then(Value::as_array)
                .and_then(|items| self.compaction_seal_endpoint_for_input(items))
        } else {
            None
        };
        let seal_matches_candidate = compaction_seal_endpoint
            .as_deref()
            .is_some_and(|id| plan.endpoints.iter().any(|e| e.endpoint_id == id));
        prioritize_compaction_seal_endpoint(
            &mut plan.endpoints,
            compaction_seal_endpoint.as_deref(),
        );
        let candidates = plan.endpoints.clone();
        // When a compaction seal pins the first candidate, do not advance unrelated RR cursors.
        let mut initial_ordered =
            self.ordered_endpoint_candidates(&candidates, &session_key, !seal_matches_candidate);
        prioritize_compaction_seal_endpoint(
            &mut initial_ordered,
            compaction_seal_endpoint.as_deref(),
        );
        // 路由计划定型且粘性排序已完成：此时首选入口已经确定，虽然尚未真正
        // 发起网络尝试。先写入候选协议，accepted/failover 后仍由 guard 用实际
        // 胜出入口覆盖，避免长时间等待首响应时三元组一直为空。
        let preferred_endpoint = initial_ordered.first();

        // 路由定型后先插 in-flight client 事件(不计数),长流请求即时可见。
        let client_event_id = new_event_id();
        let client_started = Instant::now();
        // 事件与 guard 共享同一开始时刻:accepted 回填时 timestamp 必须原样保留,
        // UI 用它显示流式「已持续秒数」,变了会清零重走。
        let client_timestamp = unix_to_apple_epoch(now_unix());
        let client_meta = ClientMeta {
            client_kind,
            source_format,
            target_format: preferred_endpoint.map(|endpoint| endpoint.protocol),
            route_mode: preferred_endpoint.map(|endpoint| endpoint.route_mode),
            transport: Some(
                if client_out.as_ref().map_or_else(
                    || {
                        request
                            .raw
                            .get("stream")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                    },
                    |client| client.stream,
                ) {
                    RuntimeTransport::Sse
                } else {
                    RuntimeTransport::Http
                },
            ),
            client_model: plan.client_model.clone(),
            effective_model: plan.effective_model.clone(),
            feature_rule_id: plan.feature_rule_id.clone(),
            purpose,
            unmatched_no_tools,
            session_id: observed_session_id.clone(),
            sticky_key: Some(session_key.value.clone()),
            codex_metadata: retain_codex_metadata_for_client(client_kind, codex_metadata),
            client_declared: ClientDeclaredMetadata::from_headers(&headers),
            grok_metadata: GrokMetadata::from_headers(&headers),
            request_context: current_request_context(),
        };
        drop(route_timer);
        self.capture_start(
            &client_event_id,
            method,
            path_and_query,
            &headers,
            &inbound_body,
            &client_meta,
        );
        self.record_event(RuntimeEvent {
            inbound_token: None,
            request_kind: None,
            client_attribution: None,
            request_trace: None,
            source_ip: None,
            session_source: None,
            hook_event: None,
            cache_read: None,
            client_kind: Some(client_kind),
            client_variant: None,
            agent_role: None,
            agent_name: None,
            parent_thread_id: None,
            parent_turn_id: None,
            root_turn_id: None,
            client_model: Some(plan.client_model.clone()),
            source_format: Some(source_format),
            target_format: preferred_endpoint.map(|endpoint| endpoint.protocol),
            route_mode: preferred_endpoint.map(|endpoint| endpoint.route_mode),
            transport: client_meta.transport,
            duration_ms: 0,
            effective_model: Some(plan.effective_model.clone()),
            endpoint_id: None,
            endpoint_name: None,
            model_group_id: None,
            model_group_name: None,
            failover: false,
            feature_rule_id: plan.feature_rule_id.clone(),
            failure_detail: None,
            failure_kind: None,
            failure_phase: None,
            id: client_event_id.clone(),
            kind: KIND_CLIENT.into(),
            message: None,
            tool_calls: None,
            codex_metadata: client_meta.codex_metadata.clone(),
            client_declared: client_meta.client_declared.clone(),
            grok_metadata: client_meta.grok_metadata.clone(),
            outcome: None,
            phase: Some(RuntimeEventPhase::InFlight),
            request_purpose: Some(purpose),
            request_id: Some(client_event_id.clone()),
            request_method: client_meta
                .request_context
                .as_ref()
                .map(|context| context.method.clone()),
            request_path: client_meta
                .request_context
                .as_ref()
                .map(|context| context.path.clone()),
            route_intent: client_meta
                .request_context
                .as_ref()
                .map(|context| context.route_intent.clone()),
            session_id: observed_session_id,
            sticky_key: Some(session_key.value.clone()),
            status_code: 0,
            timestamp: client_timestamp,
            // 尚未选定入口,首字节由 accepted 时的回填补上。
            ttfb_ms: None,
            upstream_duration_ms: None,
            upstream_ttfb_ms: None,
            stream_trace: None,
            timeout_ms: None,
            upstream_host: None,
            upstream_model: Some(plan.effective_model.clone()),
            upstream_request_id: None,
            upstream_status_code: None,
        });

        let guard = CompletionGuard::new(
            self.clone(),
            client_event_id,
            client_started,
            client_timestamp,
            client_meta,
        );

        // Keep completion outside the cancellable forward future: a local deadline
        // must be recorded as a failure, not as a client disconnect on Drop.
        let mut completion = Some(guard);
        let forward = self.forward(
            config,
            &request,
            initial_ordered,
            session_key,
            compaction_seal_endpoint.as_deref(),
            &mut completion,
            method,
            path_and_query,
            &headers,
            client_out,
            translation_body,
        );
        let seconds = config.request_policy.response_wait_timeout_seconds;
        if seconds == 0 {
            return forward.await;
        }
        match tokio::time::timeout(Duration::from_secs(u64::from(seconds)), forward).await {
            Ok(response) => response,
            Err(_) => {
                let mut guard = completion
                    .take()
                    .expect("forward has not committed a response");
                let failure = FailureInfo::response_wait_timeout(seconds);
                let request_id = guard.request_id().to_owned();
                guard.trace("stop", None, "response_wait_timeout", None);
                guard.complete(504, failure.detail.clone(), failure.clone());
                proxy_failure_response(
                    StatusCode::GATEWAY_TIMEOUT,
                    "response_wait_timeout",
                    &request_id,
                    &failure,
                    config.retry.retry_delay_seconds,
                    config.retry.pass_through_retry_delay,
                    config.request_policy.max_client_retry_after_seconds,
                    false,
                )
            }
        }
    }

    /// Apply sticky-group ordering to a stable route candidate list.
    pub(super) fn ordered_endpoint_candidates(
        &self,
        candidates: &[PlannedEndpoint],
        session_key: &sticky::SessionKey,
        select_initial: bool,
    ) -> Vec<PlannedEndpoint> {
        if candidates.is_empty() {
            return Vec::new();
        }
        let now = now_unix();
        // Admission, cursor advancement and the initial session claim must
        // share a lock: concurrent requests for one session consume one slot.
        let mut state = self.inner.state.lock().unwrap();
        let sticky_preferred = state
            .session_sticky
            .get(&session_key.value)
            .map(|entry| entry.label.clone())
            .filter(|group| {
                candidates.iter().any(|endpoint| {
                    endpoint.scheduling_group() == group
                        && (session_key.persistent
                            || !matches!(
                                endpoint.scheduling_strategy,
                                ModelGroupSchedulingStrategy::RandomSticky
                                    | ModelGroupSchedulingStrategy::RoundRobinSticky
                            ))
                })
            });
        let eligible_endpoints = candidates;
        let mut groups: Vec<EndpointGroupOrder> = Vec::new();
        for (index, endpoint) in eligible_endpoints.iter().enumerate() {
            let group = endpoint.scheduling_group().to_string();
            if let Some(existing) = groups.iter_mut().find(|item| item.0 == group) {
                existing.2 = existing.2.min(endpoint.priority);
            } else {
                groups.push((group, endpoint.model_group_rank, endpoint.priority, index));
            }
        }
        groups.sort_by(|a, b| {
            let a_preferred = sticky_preferred.as_deref() == Some(a.0.as_str());
            let b_preferred = sticky_preferred.as_deref() == Some(b.0.as_str());
            b_preferred
                .cmp(&a_preferred)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.3.cmp(&b.3))
        });

        let mut claimed = false;
        // Select only on admission, never while reordering retries.
        if select_initial {
            let first_strategy = groups.first().and_then(|(group, _, _, _)| {
                eligible_endpoints
                    .iter()
                    .find(|endpoint| endpoint.scheduling_group() == group)
                    .map(|endpoint| endpoint.scheduling_strategy)
            });
            match first_strategy {
                Some(ModelGroupSchedulingStrategy::RandomSticky) => {
                    rotate_random_sticky_bucket(
                        &mut groups,
                        eligible_endpoints,
                        sticky_preferred.as_deref(),
                        |length| rand::rng().random_range(0..length),
                    );
                }
                Some(ModelGroupSchedulingStrategy::RoundRobinSticky)
                    if sticky_preferred.is_none() =>
                {
                    if let Some((first_group, rank, priority, _)) = groups.first() {
                        let bucket_len = groups
                            .iter()
                            .take_while(|(_, group_rank, group_priority, _)| {
                                group_rank == rank && group_priority == priority
                            })
                            .count();
                        let first = eligible_endpoints
                            .iter()
                            .find(|endpoint| endpoint.scheduling_group() == first_group)
                            .expect("each scheduling group has an endpoint");
                        let key = RoundRobinKey {
                            model_group_id: first.model_group_id.clone(),
                            model: first.routed_model.clone(),
                            priority: *priority,
                        };
                        let cursor = state.round_robin_cursors.entry(key).or_default();
                        let offset = *cursor % bucket_len;
                        *cursor = (offset + 1) % bucket_len;
                        // Promote only the selected group; all remaining
                        // groups retain their configuration order for failover.
                        groups[..=offset].rotate_right(1);
                        let eligible = groups
                            .iter()
                            .map(|group| group.0.clone())
                            .collect::<Vec<_>>();
                        claimed = self.claim_session_assignment(
                            &mut state,
                            session_key,
                            &groups[0].0,
                            &eligible,
                            now,
                        );
                    }
                }
                _ => {}
            }
        }
        drop(state);
        if claimed {
            self.schedule_session_affinity_flush();
        }

        let mut output: Vec<PlannedEndpoint> = Vec::with_capacity(candidates.len());
        for (group, _, _, _) in &groups {
            for endpoint in eligible_endpoints {
                if endpoint.scheduling_group() == group {
                    output.push(endpoint.clone());
                }
            }
        }
        output
    }

    #[allow(clippy::too_many_arguments)]
    async fn forward(
        &self,
        config: &AppConfig,
        request: &RoutingRequest,
        candidates: Vec<PlannedEndpoint>,
        session_key: sticky::SessionKey,
        compaction_seal_endpoint: Option<&str>,
        completion: &mut Option<CompletionGuard>,
        method: &str,
        path_and_query: &str,
        headers: &[(String, String)],
        client_out: Option<ClientOut>,
        parsed_json: Option<&Value>,
    ) -> Response {
        let guard = completion.as_mut().expect("request completion guard");
        let retry = &config.retry;
        let request_replay_safe = client_out
            .as_ref()
            .and_then(|client| client.passthrough.as_ref())
            .map_or_else(
                || {
                    parsed_json.and_then(Value::as_object).map_or_else(
                        || super::stream_retry::value_allows_retry(&request.raw),
                        super::stream_retry::value_allows_retry,
                    )
                },
                |body| {
                    (body.is_empty() && matches!(method, "GET" | "HEAD" | "OPTIONS"))
                        || parsed_json.and_then(Value::as_object).map_or_else(
                            || super::stream_retry::request_allows_retry(body),
                            super::stream_retry::value_allows_retry,
                        )
                },
            )
            && !client_out.as_ref().is_some_and(|client| {
                matches!(
                    client.passthrough_kind,
                    PassthroughKind::Files
                        | PassthroughKind::Videos
                        | PassthroughKind::Raw
                        | PassthroughKind::GeminiResource
                ) && !matches!(method, "GET" | "HEAD" | "OPTIONS")
            });
        let stream_retry_enabled = request_replay_safe
            && (retry.max_stream_error_retries > 0 || retry.failover_on_stream_error);
        let request_id = guard.request_id().to_string();
        guard.trace(
            "plan",
            None,
            &format!("{} 个候选，最多展示前 12 个", candidates.len()),
            None,
        );
        for endpoint in candidates.iter().take(12) {
            guard.trace(
                "candidate",
                Some(&endpoint.endpoint_id),
                match endpoint.route_mode {
                    RouteMode::Native => "native",
                    RouteMode::Translated => "translated",
                },
                None,
            );
        }
        let client_stream = client_out.as_ref().map_or_else(
            || {
                request
                    .raw
                    .get("stream")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            },
            |client| client.stream,
        );
        let realtime_request = client_out
            .as_ref()
            .is_some_and(|client| client.passthrough_kind == PassthroughKind::Realtime);
        let no_response_scope = (config.request_policy.max_consecutive_no_response > 0
            && method == "POST"
            && client_out.as_ref().is_none_or(|client| {
                matches!(
                    client.passthrough_kind,
                    PassthroughKind::Chat
                        | PassthroughKind::Completions
                        | PassthroughKind::Responses
                        | PassthroughKind::ResponsesCompact
                        | PassthroughKind::GeminiSession
                )
            }))
        .then(|| {
            // Use the cached configuration generation instead of serializing and
            // hashing the full AppConfig on every request.
            let generation = self.generation();
            let context = guard.meta.request_context.as_ref();
            let token = context.and_then(|context| context.inbound_token.as_ref());
            fingerprint(&[
                generation.as_bytes(),
                session_key.value.as_bytes(),
                token.map_or("", |token| token.id.as_str()).as_bytes(),
                context
                    .and_then(|context| context.source_ip.as_deref())
                    .unwrap_or("")
                    .as_bytes(),
                guard.meta.client_kind.as_str().as_bytes(),
                guard.meta.source_format.token().as_bytes(),
                method.as_bytes(),
                path_and_query.as_bytes(),
                header_value(headers, "anthropic-version")
                    .unwrap_or("")
                    .as_bytes(),
                header_value(headers, "anthropic-beta")
                    .unwrap_or("")
                    .as_bytes(),
                header_value(headers, "openai-beta")
                    .unwrap_or("")
                    .as_bytes(),
            ])
        });
        let mut passthrough_body_digest: Option<(usize, usize, super::no_response::Fingerprint)> =
            None;
        // Only a Codex Live/Quicksilver bootstrap is safe to replay inside
        // the same admitted request.  Public Realtime control/sideband
        // requests must remain single-shot because replaying them can create
        // duplicate sessions or mutate an already established call.
        let live_bootstrap_request =
            realtime_request && is_live_bootstrap_request(method, path_and_query);
        guard.set_passthrough(
            client_out
                .as_ref()
                .and_then(|client| client.passthrough.as_ref().map(|_| client.passthrough_kind)),
        );
        let mut ordered = self.ordered_endpoint_candidates(&candidates, &session_key, false);
        prioritize_compaction_seal_endpoint(&mut ordered, compaction_seal_endpoint);
        let initial_group = ordered
            .first()
            .map(|endpoint| endpoint.scheduling_group().to_string())
            .unwrap_or_default();
        let eligible_groups = ordered.iter().fold(Vec::new(), |mut groups, endpoint| {
            let group = endpoint.scheduling_group().to_string();
            if !groups.contains(&group) {
                groups.push(group);
            }
            groups
        });
        // 所有 Provider 入口统一参与会话粘性与调度组故障转移。
        let sticky_enabled = !ordered.is_empty();
        if sticky_enabled {
            self.ensure_session_assignment_async(
                &session_key,
                &initial_group,
                &eligible_groups,
                now_unix(),
            )
            .await;
        }
        // A concurrent first request may have established another assignment.
        // Re-read it before calculating this request's retry-group boundary.
        let mut ordered = self.ordered_endpoint_candidates(&candidates, &session_key, false);
        prioritize_compaction_seal_endpoint(&mut ordered, compaction_seal_endpoint);
        let initial_group = ordered
            .first()
            .map(|endpoint| endpoint.scheduling_group().to_string())
            .unwrap_or_default();
        // `ordered_endpoints` 保证调度组连续。粘性组的每一轮先完整尝试，再按
        // sessionStickyRetries 重新执行整个组；HTTP 500 由独立次数控制，不触发整组重试。
        let sticky_endpoint_count = if sticky_enabled {
            ordered
                .iter()
                .take_while(|endpoint| endpoint.scheduling_group() == initial_group)
                .count()
        } else {
            0
        };
        let sticky_retry_limit =
            if sticky_endpoint_count > 0 && (!realtime_request || live_bootstrap_request) {
                // CPA's Live handler owns OAuth-account selection.  Replaying a
                // failed bootstrap gives CPA a chance to exclude the revoked
                // OAuth credential and select the next account, while retaining
                // the configured finite bound.  Other Realtime requests remain
                // single-shot (see `live_bootstrap_request` above).
                retry.session_sticky_retries.max(0)
            } else {
                0
            };
        if let Some(endpoint) = ordered.first() {
            guard.trace(
                "affinity",
                Some(&endpoint.endpoint_id),
                "session_group",
                None,
            );
        }
        if let Some(rule_id) = guard.meta.feature_rule_id.clone() {
            guard.trace("rule", None, &rule_id, None);
        }
        let forward_started = tokio::time::Instant::now();
        let mut last_attempt_endpoint: Option<String> = None;
        let mut round: i64 = 0;
        let mut consecutive_500_endpoint: Option<String> = None;
        let mut consecutive_500_retries = 0_i64;
        let mut total_attempts = 0_u32;
        let mut legacy_gemini = HashSet::new();
        let mut translation_rejected = false;
        let mut policy_rejection: Option<&'static str> = None;
        // These budgets span the entire request, including sticky/deferred
        // passes caused by unrelated HTTP failures on another endpoint.
        let mut stream_error_retries: HashMap<String, i64> = HashMap::new();
        let mut exhausted_stream_endpoints = HashSet::new();
        let mut no_response_blocked_endpoints = HashSet::new();
        let mut ineligible_endpoints = HashSet::new();
        let mut no_response_blocked: HashMap<String, BlockedRequest> = HashMap::new();
        let mut no_response_failures: HashMap<String, (Fingerprint, u32)> = HashMap::new();
        let is_endpoint_excluded =
            |endpoint_id: &str,
             stream_exhausted: &HashSet<String>,
             no_resp: &HashSet<String>,
             ineligible: &HashSet<String>| {
                stream_exhausted.contains(endpoint_id)
                    || no_resp.contains(endpoint_id)
                    || ineligible.contains(endpoint_id)
            };
        // chat 桥 stop_reason 回映射依据(见 bridge::OpenAiStreamBridge)。
        let declared_stop_sequences = request
            .raw
            .get("stop_sequences")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|a| !a.is_empty());
        let realtime_secret_request_session = client_out
            .as_ref()
            .filter(|client| client.realtime_client_secret)
            .and_then(|client| client.passthrough.as_ref())
            .and_then(|body| realtime_client_secret_request_session(path_and_query, body));

        // 开启 retryRateLimitUntilAvailable 后，只要已发生的失败全部是 429/503
        // 上游限流/暂不可用，就持续退避重试且不把 429/503 透传给客户端；
        // 任何其它失败（连接错误、5xx、凭据等）会关闭这项豁免并按配置上限终止。
        // 上游明确给出远期冷却（Retry-After > 5 分钟）的 429 仍走快速失败路径。
        let mut request_only_transient_failures = retry.retry_rate_limit_until_available;
        loop {
            round += 1;
            guard.set_round(round);
            let mut round_ordered =
                self.ordered_endpoint_candidates(&candidates, &session_key, false);
            prioritize_compaction_seal_endpoint(&mut round_ordered, compaction_seal_endpoint);
            let round_sticky_endpoint_count = if sticky_enabled {
                round_ordered
                    .iter()
                    .take_while(|endpoint| endpoint.scheduling_group() == initial_group)
                    .count()
            } else {
                0
            };
            let mut round_state = RoundState {
                retryable_failures: 0,
                sticky_retryable_failures: 0,
                retry_after_seconds: None,
                min_429_retry_after_seconds: None,
                had_non_far_429_failure: false,
                had_non_rate_limit_failure: false,
                last_failure: None,
            };
            // 本轮已返回 429 的入口:同轮内不再由粘性重试重复命中,等本轮退避后下一轮再试。
            let mut rate_limited_endpoints: HashSet<String> = HashSet::new();

            let mut endpoint_index = 0usize;
            let mut sticky_retry_number = 0i64;
            let mut sticky_pass_checkpoint = round_state.sticky_retryable_failures;
            while endpoint_index < round_ordered.len() {
                let transient_only_so_far = request_only_transient_failures
                    && !round_state.had_non_rate_limit_failure
                    && !round_state.far_reset_429_only();
                if !transient_only_so_far
                    && config.request_policy.max_total_attempts > 0
                    && total_attempts >= config.request_policy.max_total_attempts
                {
                    guard.trace("stop", None, "attempt_budget", None);
                    break;
                }
                if !transient_only_so_far
                    && last_attempt_endpoint.is_some()
                    && !retry_fits_budget(
                        forward_started,
                        retry.max_retry_duration_seconds,
                        Duration::ZERO,
                    )
                {
                    break;
                }
                // 即使组内某个候选因桥能力被跳过，也要在进入其它组前执行边界判断。
                if round_sticky_endpoint_count > 0
                    && endpoint_index == round_sticky_endpoint_count
                    && sticky_retry_number < sticky_retry_limit
                    && round_state.sticky_retryable_failures > sticky_pass_checkpoint
                    && round_ordered
                        .iter()
                        .take(round_sticky_endpoint_count)
                        .any(|endpoint| {
                            !rate_limited_endpoints.contains(&endpoint.endpoint_id)
                                && !is_endpoint_excluded(
                                    &endpoint.endpoint_id,
                                    &exhausted_stream_endpoints,
                                    &no_response_blocked_endpoints,
                                    &ineligible_endpoints,
                                )
                        })
                {
                    sticky_retry_number += 1;
                    let delay =
                        retry_backoff_delay(sticky_retry_number, round_state.retry_after_seconds);
                    let transient_only_now = request_only_transient_failures
                        && !round_state.had_non_rate_limit_failure
                        && !round_state.far_reset_429_only();
                    if !transient_only_now
                        && !retry_fits_budget(
                            forward_started,
                            retry.max_retry_duration_seconds,
                            delay,
                        )
                    {
                        break;
                    }
                    guard.wait_retry(delay).await;
                    sticky_pass_checkpoint = round_state.sticky_retryable_failures;
                    endpoint_index = 0;
                    continue;
                }
                let current = &round_ordered[endpoint_index];
                if !self
                    .inner
                    .admission
                    .available(&current.endpoint_id, &config.request_policy)
                    && let Some(available) =
                        ((endpoint_index + 1)..round_ordered.len()).find(|index| {
                            let candidate = &round_ordered[*index];
                            candidate.scheduling_group() == current.scheduling_group()
                                && !rate_limited_endpoints.contains(&candidate.endpoint_id)
                                && !is_endpoint_excluded(
                                    &candidate.endpoint_id,
                                    &exhausted_stream_endpoints,
                                    &no_response_blocked_endpoints,
                                    &ineligible_endpoints,
                                )
                                && self
                                    .inner
                                    .admission
                                    .available(&candidate.endpoint_id, &config.request_policy)
                        })
                {
                    guard.trace(
                        "skip",
                        Some(&current.endpoint_id),
                        "same_group_capacity",
                        None,
                    );
                    round_ordered.swap(endpoint_index, available);
                }
                let endpoint = &round_ordered[endpoint_index];
                endpoint_index += 1;
                if rate_limited_endpoints.contains(&endpoint.endpoint_id)
                    || is_endpoint_excluded(
                        &endpoint.endpoint_id,
                        &exhausted_stream_endpoints,
                        &no_response_blocked_endpoints,
                        &ineligible_endpoints,
                    )
                {
                    continue;
                }
                // client 完成事件只有一个协议三元组：尚未 accepted 时记录最后一个
                // 实际进入调度判断的入口；accepted 后 attach_upstream 会覆盖为胜出入口。
                guard.note_endpoint(endpoint);
                // 这里曾有「openai 系入口 + 请求带 tools → 跳过」的守卫,前提是桥接
                // 会丢工具。四座会话桥现在都映射工具定义、调用与结果,而且桥表达不了
                // 的内容(服务端工具、文件引用等)已经在 `translation_supported` 里按
                // 具体字段拒绝过了 —— 守卫与它重复,却会把本可处理的目标入口整体排除
                // (Claude Code 的请求恒带工具),最终报成「没有可用入口」。
                let server_retrieval =
                    request_build::server_retrieval_enabled(endpoint, request, guard.meta.purpose);
                // 【Rust 变更】空 key = 无鉴权上游(本地 LLM/内网中转):照常转发、
                // 不发鉴权头(见 request_build)。Swift 老版是 401 missing_secret 终止;
                // 配置疑似遗漏仍由 ConfigWarnings 提示,不再阻断请求。
                let configured_api_key = config
                    .endpoint(&endpoint.endpoint_id)
                    .map(|e| e.api_key.clone())
                    .unwrap_or_default();
                // A registered `ek_…` token is a valid *standard Realtime*
                // credential in its own right.  The dedicated Codex Live
                // family (`/v1/live`) is different: CPA authenticates that
                // route with the endpoint API key and selects its OAuth
                // account internally.  Forwarding a Codex client's unrelated
                // `ek_…` token to `/v1/live` makes CPA reject the request (or
                // bypass its account selection) even when the endpoint key
                // and OAuth pool are valid.  Preserve ephemeral credentials
                // only on the public Realtime surface; ordinary APIs always
                // use the configured Provider key.
                let path = path_without_query(path_and_query);
                let registered_realtime_secret = (is_realtime_http_path(path)
                    && !is_codex_live_family_path(path))
                .then(|| {
                    self.realtime_client_secret_authorized(headers)
                        .then(|| realtime_ephemeral_token(headers))
                        .flatten()
                })
                .flatten();
                let api_key = if let Some(secret) = registered_realtime_secret {
                    secret
                } else {
                    configured_api_key
                };

                let is_failover = last_attempt_endpoint
                    .as_ref()
                    .is_some_and(|prev| *prev != endpoint.endpoint_id);
                last_attempt_endpoint = Some(endpoint.endpoint_id.clone());
                if is_failover {
                    guard.mark_failover();
                }

                let response_timeout = effective_response_timeout_for_request(
                    retry,
                    endpoint,
                    client_out
                        .as_ref()
                        .is_some_and(|client| client.passthrough_kind == PassthroughKind::Realtime),
                );
                let capture_realtime_secret = client_out
                    .as_ref()
                    .is_some_and(|client| client.realtime_client_secret);
                let passthrough = client_out.as_ref().and_then(|client| {
                    // 只有原生候选能按字节转发客户端正文。严格规划器在有原生候选时
                    // 本就会丢掉全部翻译候选,所以这条判断在当前实现下不会改变结果 ——
                    // 它守的是「passthrough_intent 只保证首选原生」这个前提:一旦将来
                    // 计划里出现混合候选,把客户端原始协议的正文发给异协议上游,等于
                    // 让上游解析它不认识的结构。资源/媒体规划恒为 Native,不受影响。
                    (endpoint.route_mode == RouteMode::Native)
                        .then(|| {
                            client.passthrough.as_ref().map(|body| PassthroughRequest {
                                kind: client.passthrough_kind,
                                body: body.clone(),
                                content_type: client.content_type.as_deref(),
                                stream: client.stream,
                            })
                        })
                        .flatten()
                });
                // Gemini 的 thoughtSignature 只能按会话复用:键里同时带入口与真实
                // 上游模型,拿不到稳定会话标识时不回放(宁可少一个签名,也不能跨会话
                // 或跨入口错配)。
                let gemini_replay = if endpoint.protocol == ProviderProtocol::Gemini {
                    guard
                        .meta
                        .session_id
                        .as_deref()
                        .map(|session| {
                            self.gemini_replay_history(
                                &endpoint.endpoint_id,
                                &endpoint.upstream_model,
                                session,
                            )
                        })
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                let mut outbound_timer = StageTimer::new("outbound_build", 0);
                let mut build = match crate::ingress::build_bytes(
                    self.inner.ingress.buffers.clone(),
                    || {
                        request_build::build_outbound_with_history_and_json(
                            endpoint,
                            request,
                            headers,
                            method,
                            path_and_query,
                            &api_key,
                            guard.meta.purpose,
                            passthrough,
                            &gemini_replay,
                            legacy_gemini.contains(&endpoint.endpoint_id),
                            parsed_json,
                        )
                    },
                    |result| result.as_mut().ok().map(|build| &mut build.request.body),
                ) {
                    Ok(Ok(build)) => build,
                    Ok(Err(_)) => {
                        guard.trace(
                            "skip",
                            Some(&endpoint.endpoint_id),
                            "unsupported_translation",
                            None,
                        );
                        translation_rejected = true;
                        ineligible_endpoints.insert(endpoint.endpoint_id.clone());
                        continue;
                    }
                    Err(reason) => {
                        let mut failure = FailureInfo::endpoints_exhausted();
                        failure.kind =
                            sumpter_core::events::RuntimeFailureKind::LocalAdmissionRejected;
                        failure.detail = Some(reason.into());
                        guard.complete(429, Some(reason.into()), failure);
                        return error_response(StatusCode::TOO_MANY_REQUESTS, &[("error", reason)]);
                    }
                };
                if let Some(source) = config
                    .listener
                    .client_identity
                    .relay_endpoints
                    .get(&endpoint.endpoint_id)
                {
                    super::context::forward_client_identity(&mut build.request.headers, source);
                }
                outbound_timer.set_bytes(build.request.body.len());
                drop(outbound_timer);
                if let Some(profile) = config
                    .request_policy
                    .profile(
                        &endpoint.endpoint_id,
                        &endpoint.upstream_model,
                        endpoint.protocol,
                    )
                    .filter(|profile| profile.has_any_denial())
                {
                    let _policy_timer = StageTimer::new("policy_check", build.request.body.len());
                    let is_passthrough = client_out
                        .as_ref()
                        .and_then(|client| client.passthrough.as_ref())
                        .is_some();
                    let owned_body;
                    let body_ref = if is_passthrough && let Some(parsed) = parsed_json {
                        parsed
                    } else {
                        owned_body = serde_json::from_slice::<Value>(&build.request.body)
                            .unwrap_or(Value::Null);
                        &owned_body
                    };
                    if let Some(field) = profile.unsupported_field(body_ref) {
                        guard.trace("skip", Some(&endpoint.endpoint_id), field, None);
                        policy_rejection = Some(field);
                        ineligible_endpoints.insert(endpoint.endpoint_id.clone());
                        continue;
                    }
                }
                // Hash the actual outgoing body, so changing context or a replayed
                // signature can recover without inheriting the previous payload's block.
                // Cache the SHA-256 digest across retries when the outgoing `Bytes`
                // buffer is identical (`(ptr, len)` match).
                let no_response_key = no_response_scope.map(|scope| {
                    let _fp_timer =
                        StageTimer::new("request_fingerprint", build.request.body.len());
                    let ptr = build.request.body.as_ptr() as usize;
                    let len = build.request.body.len();
                    let body_digest = match passthrough_body_digest {
                        Some((cached_ptr, cached_len, digest))
                            if cached_ptr == ptr && cached_len == len =>
                        {
                            digest
                        }
                        _ => {
                            let digest = fingerprint(&[&build.request.body]);
                            passthrough_body_digest = Some((ptr, len, digest));
                            digest
                        }
                    };
                    fingerprint(&[
                        &scope,
                        endpoint.endpoint_id.as_bytes(),
                        endpoint.protocol.token().as_bytes(),
                        &body_digest,
                    ])
                });
                if let Some(blocked) = no_response_key
                    .and_then(|key| self.inner.no_response.lock().unwrap().blocked(&key))
                {
                    no_response_blocked_endpoints.insert(endpoint.endpoint_id.clone());
                    no_response_blocked.insert(endpoint.endpoint_id.clone(), blocked);
                    guard.trace(
                        "skip",
                        Some(&endpoint.endpoint_id),
                        "no_response_retry_exhausted",
                        None,
                    );
                    continue;
                }
                let endpoint_quota = config
                    .request_policy
                    .endpoints
                    .get(&endpoint.endpoint_id)
                    .map(|policy| &policy.quota)
                    .filter(|quota| !quota.is_default());
                // Check static model allowlist before queueing so disallowed models never consume
                // admission slots or quota counters.
                if let Some(quota) = endpoint_quota
                    && let Err(rejection) = super::quota::QuotaLedger::check_model_allowed(
                        &endpoint.upstream_model,
                        quota,
                    )
                {
                    guard.trace(
                        "skip",
                        Some(&endpoint.endpoint_id),
                        rejection.error_code(),
                        None,
                    );
                    let mut failure = FailureInfo::endpoints_exhausted();
                    failure.kind = sumpter_core::events::RuntimeFailureKind::ClientRequestRejected;
                    failure.detail = Some(rejection.error_code().into());
                    round_state.note_failure(None, None);
                    round_state.last_failure = Some(failure);
                    ineligible_endpoints.insert(endpoint.endpoint_id.clone());
                    continue;
                }
                let queue_started = Instant::now();
                let permit = match self
                    .inner
                    .admission
                    .acquire(&endpoint.endpoint_id, &config.request_policy)
                    .await
                {
                    Ok(permit) => permit,
                    Err(error) => {
                        let reason = match error {
                            super::admission::AdmissionError::QueueFull => "queue_full",
                            super::admission::AdmissionError::QueueTimeout => "queue_timeout",
                        };
                        guard.trace(
                            "admission_rejected",
                            Some(&endpoint.endpoint_id),
                            reason,
                            Some(queue_started.elapsed()),
                        );
                        let has_remaining_candidate =
                            round_ordered[endpoint_index..].iter().any(|next| {
                                next.scheduling_group() == endpoint.scheduling_group()
                                    && !is_endpoint_excluded(
                                        &next.endpoint_id,
                                        &exhausted_stream_endpoints,
                                        &no_response_blocked_endpoints,
                                        &ineligible_endpoints,
                                    )
                            });
                        let mut failure = FailureInfo::endpoints_exhausted();
                        failure.kind =
                            sumpter_core::events::RuntimeFailureKind::LocalAdmissionRejected;
                        failure.detail = Some(reason.into());
                        round_state.note_failure(None, None);
                        round_state.last_failure = Some(failure.clone());
                        if has_remaining_candidate {
                            continue;
                        }
                        guard.complete(429, Some(reason.into()), failure);
                        let mut response = super::http_response::json_response(
                            StatusCode::TOO_MANY_REQUESTS,
                            &serde_json::json!({"error":reason,"requestID":request_id,"scope":"local"}),
                        );
                        response
                            .headers_mut()
                            .insert("retry-after", axum::http::HeaderValue::from_static("1"));
                        return response;
                    }
                };
                // Another identical request may have opened the guard while this
                // attempt was queued. Release its permit without sending upstream.
                if let Some(blocked) = no_response_key
                    .and_then(|key| self.inner.no_response.lock().unwrap().blocked(&key))
                {
                    no_response_blocked_endpoints.insert(endpoint.endpoint_id.clone());
                    no_response_blocked.insert(endpoint.endpoint_id.clone(), blocked);
                    guard.trace(
                        "skip",
                        Some(&endpoint.endpoint_id),
                        "no_response_retry_exhausted",
                        None,
                    );
                    drop(permit);
                    continue;
                }
                // Consume endpoint RPM/daily quota only after admission and no_response checks pass.
                if let Some(quota) = endpoint_quota
                    && let Err(rejection) = self.inner.quota.check_and_record_request(
                        &format!("endpoint:{}", endpoint.endpoint_id),
                        &endpoint.upstream_model,
                        quota,
                    )
                {
                    guard.trace(
                        "skip",
                        Some(&endpoint.endpoint_id),
                        rejection.error_code(),
                        None,
                    );
                    let mut failure = FailureInfo::endpoints_exhausted();
                    failure.kind = match rejection {
                        super::quota::QuotaRejection::ModelNotAllowed => {
                            sumpter_core::events::RuntimeFailureKind::ClientRequestRejected
                        }
                        _ => sumpter_core::events::RuntimeFailureKind::LocalAdmissionRejected,
                    };
                    failure.detail = Some(rejection.error_code().into());
                    failure.retry_after_seconds = rejection.retry_after_secs().map(|s| s as f64);
                    round_state.note_failure(None, None);
                    round_state.last_failure = Some(failure);
                    ineligible_endpoints.insert(endpoint.endpoint_id.clone());
                    drop(permit);
                    continue;
                }
                guard.trace(
                    "queue",
                    Some(&endpoint.endpoint_id),
                    "admitted",
                    Some(queue_started.elapsed()),
                );
                total_attempts = total_attempts.saturating_add(1);
                guard.trace("attempt", Some(&endpoint.endpoint_id), "send", None);
                let attempt_started = Instant::now();
                let capture_attempt_id = self.capture_attempt_started(
                    &request_id,
                    endpoint,
                    &build.request,
                    attempt_started,
                );
                let translated_interaction = endpoint.protocol == ProviderProtocol::Gemini
                    && endpoint.route_mode == RouteMode::Translated
                    && build.request.path_and_query.ends_with("/interactions");
                let mut result = send_streaming_with_deadline(
                    &self.inner.transport,
                    build.request,
                    response_timeout,
                    config.request_policy.upload_stall_timeout_seconds,
                )
                .await;
                let blocked_after_failure = no_response_key.and_then(|key| {
                    let mut protection = self.inner.no_response.lock().unwrap();
                    match &result {
                        Err(error) if error.is_retryable_before_response() => {
                            let (previous, failures) = no_response_failures
                                .entry(endpoint.endpoint_id.clone())
                                .or_insert((key, 0));
                            if *previous != key {
                                *previous = key;
                                *failures = 0;
                            }
                            *failures = failures.saturating_add(1);
                            protection.note_failure(key, &config.request_policy, *failures)
                        }
                        Ok(_) => {
                            no_response_failures.remove(&endpoint.endpoint_id);
                            protection.note_response(&key);
                            None
                        }
                        Err(_) => None,
                    }
                });
                if let Some(blocked) = blocked_after_failure {
                    no_response_blocked_endpoints.insert(endpoint.endpoint_id.clone());
                    no_response_blocked.insert(endpoint.endpoint_id.clone(), blocked);
                    guard.trace(
                        "failure",
                        Some(&endpoint.endpoint_id),
                        "no_response_retry_exhausted",
                        None,
                    );
                }
                if let Ok(response) = &mut result {
                    super::admission::hold_response(response, permit);
                } else {
                    drop(permit);
                }
                let attempt_ttfb_ms = attempt_started.elapsed().as_millis() as i64;
                let is_passthrough = endpoint.route_mode == RouteMode::Native
                    && client_out
                        .as_ref()
                        .is_some_and(|client| client.passthrough.is_some());
                let raw_passthrough = client_out
                    .as_ref()
                    .is_some_and(|client| client.passthrough_kind == PassthroughKind::Raw);
                let output_timing = if raw_passthrough {
                    None
                } else {
                    let dialect = if is_passthrough {
                        client_out
                            .as_ref()
                            .map(|client| client.terminal_dialect)
                            .unwrap_or(SseDialect::Anthropic)
                    } else {
                        match endpoint.protocol {
                            ProviderProtocol::Anthropic => SseDialect::Anthropic,
                            ProviderProtocol::OpenAI => SseDialect::OpenAiChat,
                            ProviderProtocol::OpenAIResponses => SseDialect::OpenAiResponses,
                            ProviderProtocol::Gemini => SseDialect::Gemini,
                        }
                    };
                    let bridging =
                        !is_passthrough && endpoint.protocol != ProviderProtocol::Anthropic;
                    let client_bridged = client_out
                        .as_ref()
                        .is_some_and(|client| client.passthrough.is_none());
                    let expect_sse = client_stream || bridging || client_bridged;
                    result.as_mut().ok().and_then(|response| {
                        super::output_timing::observe(response, dialect, expect_sse)
                    })
                };
                if let Some(timing) = &output_timing {
                    self.register_live_telemetry(&request_id, timing.clone());
                } else {
                    self.unregister_live_telemetry(&request_id);
                }
                guard.trace(
                    "headers",
                    Some(&endpoint.endpoint_id),
                    if result.is_ok() {
                        "received"
                    } else {
                        "transport_error"
                    },
                    Some(attempt_started.elapsed()),
                );
                self.capture_attempt_result(&request_id, &capture_attempt_id, &result);
                // Only retry an unsupported operation before committing any client bytes.
                // Re-enter normal dispatch for admission, quotas, capture and retry budgets.
                if translated_interaction
                    && let Ok(response) = &result
                    && matches!(response.status, 404 | 405 | 501)
                    && (config.request_policy.max_total_attempts == 0
                        || total_attempts < config.request_policy.max_total_attempts)
                    && retry_fits_budget(
                        forward_started,
                        retry.max_retry_duration_seconds,
                        Duration::ZERO,
                    )
                    && legacy_gemini.insert(endpoint.endpoint_id.clone())
                {
                    self.unregister_live_telemetry(&request_id);
                    let mut event = self.upstream_event(
                        endpoint,
                        response.status as i64,
                        attempt_started.elapsed().as_millis() as i64,
                        is_failover,
                        None,
                        guard.meta.purpose,
                        guard.meta.client_kind,
                        &request_id,
                    );
                    FailureInfo::upstream_http(
                        response.status,
                        upstream_request_id(&response.headers),
                    )
                    .apply_to(&mut event);
                    event.ttfb_ms = Some(attempt_ttfb_ms);
                    self.complete_upstream(event);
                    guard.trace(
                        "retry",
                        Some(&endpoint.endpoint_id),
                        "gemini_generate_fallback",
                        None,
                    );
                    endpoint_index -= 1;
                    continue;
                }
                let mut prefetched = None;
                let mut stream_failure = None;
                if stream_retry_enabled
                    && !realtime_request
                    && endpoint.protocol == ProviderProtocol::OpenAIResponses
                    && result.as_ref().is_ok_and(|response| {
                        response.status == 200
                            && response.headers.iter().any(|(name, value)| {
                                name.eq_ignore_ascii_case("content-type")
                                    && value.split(';').next().is_some_and(|mime| {
                                        mime.trim().eq_ignore_ascii_case("text/event-stream")
                                    })
                            })
                            && !response.headers.iter().any(|(name, value)| {
                                name.eq_ignore_ascii_case("content-encoding")
                                    && !value.eq_ignore_ascii_case("identity")
                            })
                    })
                {
                    let buffer_started = Instant::now();
                    let probed = super::stream_retry::buffer_response_until_terminal(
                        result.expect("checked successful response"),
                        retry
                            .stream_idle_timeout_seconds
                            .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
                            .map(Duration::from_secs_f64),
                        &config.request_policy,
                        &self.inner.buffer_budget,
                    )
                    .await;
                    guard.trace(
                        "buffer",
                        Some(&endpoint.endpoint_id),
                        probed.release_reason,
                        Some(buffer_started.elapsed()),
                    );
                    prefetched = (!probed.buffered_until_terminal)
                        .then_some((probed.prefix.len(), probed.last_read_at));
                    if let Some(error) = &probed.retry_error {
                        let code = &error.code;
                        let mut failure =
                            FailureInfo::from_protocol_terminal(SseTerminal::Failed {
                                detail: format!("upstream emitted response.failed ({code})"),
                            })
                            .expect("failed terminal");
                        failure.upstream_status_code = Some(200);
                        failure.upstream_request_id = upstream_request_id(&probed.response.headers);
                        let event_headers = error
                            .retry_after
                            .iter()
                            .map(|value| ("retry-after".into(), value.clone()))
                            .collect::<Vec<_>>();
                        failure.retry_after_seconds = retry_after_seconds(&probed.response.headers)
                            .into_iter()
                            .chain(retry_after_seconds(&event_headers))
                            .reduce(f64::max);
                        let used = stream_error_retries
                            .entry(endpoint.endpoint_id.clone())
                            .or_default();
                        let delay = retry_backoff_delay(*used + 1, failure.retry_after_seconds);
                        let retry_same = (config.request_policy.max_total_attempts == 0
                            || total_attempts < config.request_policy.max_total_attempts)
                            && *used < retry.max_stream_error_retries.max(0)
                            && retry_fits_budget(
                                forward_started,
                                retry.max_retry_duration_seconds,
                                delay,
                            );
                        let can_wrap_earlier = {
                            let earlier_eligible = round_ordered
                                [..endpoint_index.saturating_sub(1)]
                                .iter()
                                .any(|prev| {
                                    !is_endpoint_excluded(
                                        &prev.endpoint_id,
                                        &exhausted_stream_endpoints,
                                        &no_response_blocked_endpoints,
                                        &ineligible_endpoints,
                                    )
                                });
                            let sticky_can_wrap = round_sticky_endpoint_count > 0
                                && endpoint_index <= round_sticky_endpoint_count
                                && sticky_retry_number < sticky_retry_limit
                                && round_state.sticky_retryable_failures > sticky_pass_checkpoint;
                            let deferred_can_wrap = !realtime_request
                                && round_state.retryable_failures > 0
                                && (retry.max_deferred_rounds <= 0
                                    || round < retry.max_deferred_rounds);
                            earlier_eligible && (sticky_can_wrap || deferred_can_wrap)
                        };
                        let failover = (config.request_policy.max_total_attempts == 0
                            || total_attempts < config.request_policy.max_total_attempts)
                            && retry.failover_on_stream_error
                            && retry_fits_budget(
                                forward_started,
                                retry.max_retry_duration_seconds,
                                Duration::ZERO,
                            )
                            && (can_wrap_earlier
                                || round_ordered[endpoint_index..].iter().any(|next| {
                                    !is_endpoint_excluded(
                                        &next.endpoint_id,
                                        &exhausted_stream_endpoints,
                                        &no_response_blocked_endpoints,
                                        &ineligible_endpoints,
                                    )
                                }));
                        if retry_same || failover {
                            self.unregister_live_telemetry(&request_id);
                            for chunk in &probed.prefix {
                                self.capture_upstream_chunk(
                                    &request_id,
                                    &capture_attempt_id,
                                    chunk,
                                    guard.started.elapsed().as_millis() as i64,
                                );
                            }
                            let mut event = self.upstream_event(
                                endpoint,
                                200,
                                attempt_started.elapsed().as_millis() as i64,
                                is_failover,
                                None,
                                guard.meta.purpose,
                                guard.meta.client_kind,
                                &request_id,
                            );
                            failure.apply_to(&mut event);
                            event.ttfb_ms = Some(attempt_ttfb_ms);
                            self.complete_upstream(event);
                            round_state.note_failure(None, None);
                            round_state.last_failure = Some(failure.clone());
                            // Cancel/drop the failed body before waiting or
                            // issuing another POST to this endpoint.
                            drop(probed);
                            if retry_same {
                                *used += 1;
                                endpoint_index -= 1;
                                guard.wait_retry(delay).await;
                            } else {
                                exhausted_stream_endpoints.insert(endpoint.endpoint_id.clone());
                            }
                            continue;
                        }
                        stream_failure = Some(failure);
                    }
                    if probed.retry_error.is_none()
                        && let Some(error) = &probed.prelude_error
                    {
                        // A transport failure while the probe still contains
                        // only lifecycle frames has not committed anything to
                        // the client. It is safe to replay the request under
                        // the same stream-error budget.
                        let stream_error = if error.code == "stream_idle_timeout_before_completion"
                        {
                            super::failure::StreamReadError::IdleTimeout(Duration::from_secs_f64(
                                retry.stream_idle_timeout_seconds.unwrap(),
                            ))
                        } else {
                            super::failure::StreamReadError::Upstream(
                                TransportError::ConnectionFailed(error.code.clone()),
                            )
                        };
                        let mut failure = FailureInfo::from_stream(&stream_error);
                        failure.upstream_status_code = Some(200);
                        failure.upstream_request_id = upstream_request_id(&probed.response.headers);
                        failure.retry_after_seconds = retry_after_seconds(&probed.response.headers);
                        let used = stream_error_retries
                            .entry(endpoint.endpoint_id.clone())
                            .or_default();
                        let delay = retry_backoff_delay(*used + 1, failure.retry_after_seconds);
                        let retry_same = (config.request_policy.max_total_attempts == 0
                            || total_attempts < config.request_policy.max_total_attempts)
                            && *used < retry.max_stream_error_retries.max(0)
                            && retry_fits_budget(
                                forward_started,
                                retry.max_retry_duration_seconds,
                                delay,
                            );
                        let can_wrap_earlier = {
                            let earlier_eligible = round_ordered
                                [..endpoint_index.saturating_sub(1)]
                                .iter()
                                .any(|prev| {
                                    !is_endpoint_excluded(
                                        &prev.endpoint_id,
                                        &exhausted_stream_endpoints,
                                        &no_response_blocked_endpoints,
                                        &ineligible_endpoints,
                                    )
                                });
                            let sticky_can_wrap = round_sticky_endpoint_count > 0
                                && endpoint_index <= round_sticky_endpoint_count
                                && sticky_retry_number < sticky_retry_limit
                                && round_state.sticky_retryable_failures > sticky_pass_checkpoint;
                            let deferred_can_wrap = !realtime_request
                                && round_state.retryable_failures > 0
                                && (retry.max_deferred_rounds <= 0
                                    || round < retry.max_deferred_rounds);
                            earlier_eligible && (sticky_can_wrap || deferred_can_wrap)
                        };
                        let failover = (config.request_policy.max_total_attempts == 0
                            || total_attempts < config.request_policy.max_total_attempts)
                            && retry.failover_on_stream_error
                            && retry_fits_budget(
                                forward_started,
                                retry.max_retry_duration_seconds,
                                Duration::ZERO,
                            )
                            && (can_wrap_earlier
                                || round_ordered[endpoint_index..].iter().any(|next| {
                                    !is_endpoint_excluded(
                                        &next.endpoint_id,
                                        &exhausted_stream_endpoints,
                                        &no_response_blocked_endpoints,
                                        &ineligible_endpoints,
                                    )
                                }));
                        for chunk in &probed.prefix {
                            self.capture_upstream_chunk(
                                &request_id,
                                &capture_attempt_id,
                                chunk,
                                guard.started.elapsed().as_millis() as i64,
                            );
                        }
                        let mut event = self.upstream_event(
                            endpoint,
                            200,
                            attempt_started.elapsed().as_millis() as i64,
                            is_failover,
                            None,
                            guard.meta.purpose,
                            guard.meta.client_kind,
                            &request_id,
                        );
                        failure.apply_to(&mut event);
                        event.upstream_status_code = Some(200);
                        event.ttfb_ms = Some(attempt_ttfb_ms);
                        self.complete_upstream(event);
                        round_state.note_failure(None, None);
                        round_state.last_failure = Some(failure);
                        self.unregister_live_telemetry(&request_id);
                        drop(probed);
                        if retry_same {
                            *used += 1;
                            endpoint_index -= 1;
                            guard.wait_retry(delay).await;
                        } else {
                            exhausted_stream_endpoints.insert(endpoint.endpoint_id.clone());
                            if !failover {
                                // No response bytes were committed, so return a
                                // normal proxy error instead of a broken 200 SSE
                                // body that makes the client report a disconnect.
                                endpoint_index = round_ordered.len();
                            }
                        }
                        continue;
                    }
                    result = Ok(probed.response);
                }
                // The final failed stream is relayed intact; do not mark its
                // endpoint healthy or bind the session merely because HTTP=200.
                let decision = if let Ok(response) = &mut result {
                    let decision = super::failure::inspect_response_failure(response).await;
                    if let Some(seconds) = decision.retry_after_seconds {
                        response
                            .headers
                            .push(("retry-after".into(), seconds.to_string()));
                    }
                    if !decision.retry_same && !live_bootstrap_request {
                        ineligible_endpoints.insert(endpoint.endpoint_id.clone());
                    }
                    if response.status >= 400 {
                        guard.trace(
                            "failure",
                            Some(&endpoint.endpoint_id),
                            match decision.class {
                                sumpter_core::request_policy::FailureClass::QuotaExhausted => {
                                    "quota_exhausted"
                                }
                                sumpter_core::request_policy::FailureClass::Credential => {
                                    "credential"
                                }
                                sumpter_core::request_policy::FailureClass::ModelUnsupported => {
                                    "model_unsupported"
                                }
                                sumpter_core::request_policy::FailureClass::RateLimit => {
                                    "rate_limit"
                                }
                                _ => "upstream_error",
                            },
                            None,
                        );
                    }
                    Some(decision)
                } else {
                    None
                };
                let before_retryable = (
                    round_state.retryable_failures,
                    round_state.sticky_retryable_failures,
                );
                let attempt = if stream_failure.is_some() {
                    result.ok()
                } else {
                    self.note_attempt(
                        endpoint,
                        attempt_started,
                        is_failover,
                        guard.meta.purpose,
                        guard.meta.client_kind,
                        &request_id,
                        response_timeout,
                        result,
                        decision.and_then(|d| d.raw_retry_after_seconds),
                        &mut round_state,
                    )
                };
                if (decision.is_some_and(|d| !d.retry_same) && !live_bootstrap_request)
                    || blocked_after_failure.is_some()
                {
                    (
                        round_state.retryable_failures,
                        round_state.sticky_retryable_failures,
                    ) = before_retryable;
                }

                if attempt.is_none() {
                    self.unregister_live_telemetry(&request_id);
                    if retry.retry_rate_limit_until_available
                        && round_state
                            .last_failure
                            .as_ref()
                            .is_some_and(|failure| failure.upstream_status_code == Some(429))
                    {
                        rate_limited_endpoints.insert(endpoint.endpoint_id.clone());
                    }
                }
                if let Some(response) = attempt {
                    // accepted:头未回写前的重试机会到此为止。
                    if response.status == 200 && stream_failure.is_none() {
                        self.touch_session_success(
                            endpoint.scheduling_group(),
                            &session_key,
                            &initial_group,
                            &eligible_groups,
                            sticky_enabled,
                            now_unix(),
                        );
                    }
                    return self.relay(
                        config,
                        endpoint,
                        response,
                        completion
                            .take()
                            .expect("response takes completion ownership"),
                        method,
                        path_and_query,
                        attempt_started,
                        attempt_ttfb_ms,
                        output_timing,
                        prefetched,
                        is_failover,
                        capture_attempt_id,
                        declared_stop_sequences,
                        server_retrieval,
                        client_out,
                        client_stream,
                        capture_realtime_secret,
                        realtime_secret_request_session.clone(),
                    );
                }
                // 标准 Realtime 的任何失败都不可重放，包括独立 HTTP 500 重试与
                // 后备入口；只有已识别的 Codex Live bootstrap 允许有界重试。
                let transient_only_now = request_only_transient_failures
                    && !round_state.had_non_rate_limit_failure
                    && !round_state.far_reset_429_only();
                let can_retry_failure = request_replay_safe
                    || is_pre_execution_rejection(round_state.last_failure.as_ref());
                if !can_retry_failure
                    || (realtime_request && !live_bootstrap_request)
                    || (!transient_only_now
                        && config.request_policy.max_total_attempts > 0
                        && total_attempts >= config.request_policy.max_total_attempts)
                {
                    break;
                }
                if blocked_after_failure.is_some() {
                    continue;
                }
                // HTTP 500 使用独立的入口内重试次数，不参与 sessionStickyRetries。
                // 达到次数后默认继续遍历下一个入口；关闭 failoverOn500 时在当前入口终止。
                let last_was_500 = round_state
                    .last_failure
                    .as_ref()
                    .is_some_and(|failure| failure.upstream_status_code == Some(500));
                if last_was_500 {
                    if consecutive_500_endpoint.as_deref() != Some(endpoint.endpoint_id.as_str()) {
                        consecutive_500_endpoint = Some(endpoint.endpoint_id.clone());
                        consecutive_500_retries = 0;
                    }
                    if consecutive_500_retries < retry.max_500_retries.max(0) {
                        consecutive_500_retries += 1;
                        endpoint_index -= 1;
                        let delay = retry_backoff_delay(
                            consecutive_500_retries,
                            round_state.retry_after_seconds,
                        );
                        if !retry_fits_budget(
                            forward_started,
                            retry.max_retry_duration_seconds,
                            delay,
                        ) {
                            break;
                        }
                        guard.wait_retry(delay).await;
                        continue;
                    }
                    consecutive_500_retries = 0;
                    if !retry.failover_on_500 {
                        // 保留当前入口的最终 500，跳过其它入口与跨轮重试。
                        endpoint_index = round_ordered.len();
                    }
                } else {
                    consecutive_500_endpoint = None;
                    consecutive_500_retries = 0;
                }
                if round_sticky_endpoint_count > 0
                    && endpoint_index == round_sticky_endpoint_count
                    && sticky_retry_number < sticky_retry_limit
                    && round_state.sticky_retryable_failures > sticky_pass_checkpoint
                    && round_ordered
                        .iter()
                        .take(round_sticky_endpoint_count)
                        .any(|endpoint| {
                            !rate_limited_endpoints.contains(&endpoint.endpoint_id)
                                && !is_endpoint_excluded(
                                    &endpoint.endpoint_id,
                                    &exhausted_stream_endpoints,
                                    &no_response_blocked_endpoints,
                                    &ineligible_endpoints,
                                )
                        })
                {
                    sticky_retry_number += 1;
                    let delay =
                        retry_backoff_delay(sticky_retry_number, round_state.retry_after_seconds);
                    let transient_only_now = request_only_transient_failures
                        && !round_state.had_non_rate_limit_failure
                        && !round_state.far_reset_429_only();
                    if !transient_only_now
                        && !retry_fits_budget(
                            forward_started,
                            retry.max_retry_duration_seconds,
                            delay,
                        )
                    {
                        break;
                    }
                    // 复用跨轮退避，避免原入口故障时瞬间轰击；sleep 可随客户端取消。
                    guard.wait_retry(delay).await;
                    sticky_pass_checkpoint = round_state.sticky_retryable_failures;
                    endpoint_index = 0;
                }
            }

            // 整轮结束：只要出现过明确可重试 HTTP 状态或首响应前网络故障，就可
            // 跨轮重试。历史字段 maxDeferredRounds 保留磁盘兼容，现约束全部可重试故障。
            // Realtime/Live bootstrap requests create or negotiate a call and
            // must terminate after the endpoint candidates in this round have
            // been exhausted.  Allowing the ordinary `maxDeferredRounds: 0`
            // default here would turn a dead voice Provider into an endless
            // sequence of retries, leaving the client waiting forever.
            // 开启 retryRateLimitUntilAvailable 且整轮失败全部是 429/503（上游限流或
            // 暂时不可用）时，不把 429/503 透传给客户端:持续指数退避重试直到上游恢复
            // 或客户端断开，不受 maxDeferredRounds / maxRetryDurationSeconds /
            // maxTotalAttempts 限制（显式 responseWaitTimeoutSeconds 仍可终止）。
            // 未开启或请求经历过其它失败（连接错误、5xx、凭据等）、远期冷却 429 时，
            // 按配置的轮数、时长与总尝试上限终止。
            if round_state.had_non_rate_limit_failure {
                request_only_transient_failures = false;
            }
            let transient_only_round = request_only_transient_failures
                && round_state.retryable_failures > 0
                && !round_state.had_non_rate_limit_failure
                && !round_state.far_reset_429_only();
            let rounds_gate_open = transient_only_round
                || retry.max_deferred_rounds <= 0
                || round < retry.max_deferred_rounds;
            let retry_allowed = (request_replay_safe
                || is_pre_execution_rejection(round_state.last_failure.as_ref()))
                && !realtime_request
                && (transient_only_round
                    || config.request_policy.max_total_attempts == 0
                    || total_attempts < config.request_policy.max_total_attempts)
                && candidates.iter().any(|e| {
                    !is_endpoint_excluded(
                        &e.endpoint_id,
                        &exhausted_stream_endpoints,
                        &no_response_blocked_endpoints,
                        &ineligible_endpoints,
                    )
                })
                && round_state.retryable_failures > 0
                && rounds_gate_open
                && (transient_only_round
                    || retry.max_retry_duration_seconds <= 0.0
                    || forward_started.elapsed().as_secs_f64() < retry.max_retry_duration_seconds);
            if retry_allowed {
                let delay = retry_backoff_delay(round, round_state.retry_after_seconds);
                let fits_time_cap = transient_only_round
                    || retry_fits_budget(forward_started, retry.max_retry_duration_seconds, delay);
                if fits_time_cap {
                    guard.wait_retry(delay).await;
                    continue;
                }
            }

            let mut failure = round_state
                .last_failure
                .unwrap_or_else(FailureInfo::endpoints_exhausted);
            let all_no_response_blocked = !candidates.is_empty()
                && candidates
                    .iter()
                    .all(|endpoint| no_response_blocked_endpoints.contains(&endpoint.endpoint_id));
            if ((!request_replay_safe
                && last_attempt_endpoint
                    .as_ref()
                    .is_some_and(|endpoint| no_response_blocked.contains_key(endpoint)))
                || all_no_response_blocked)
                && let Some(blocked) = no_response_blocked
                    .values()
                    .min_by_key(|blocked| blocked.until)
            {
                let cooldown_seconds = blocked.remaining_seconds();
                let failure = FailureInfo::no_response_retry_exhausted(cooldown_seconds);
                guard.trace("stop", None, "no_response_retry_exhausted", None);
                guard.complete(422, failure.detail.clone(), failure.clone());
                return super::http_response::no_response_failure_response(
                    &request_id,
                    &failure,
                    cooldown_seconds,
                );
            }
            if failure.kind == RuntimeFailureKind::LocalAdmissionRejected {
                let reason = failure
                    .detail
                    .clone()
                    .unwrap_or_else(|| "queue_full".to_string());
                let retry_after_secs = failure
                    .retry_after_seconds
                    .filter(|s| s.is_finite() && *s > 0.0)
                    .map(|s| {
                        let cap = config
                            .request_policy
                            .effective_client_retry_after_cap(MAX_RETRY_AFTER_SECS);
                        s.min(cap).ceil().max(1.0) as u64
                    })
                    .unwrap_or(1);
                guard.complete(429, Some(reason.clone()), failure);
                let mut response = super::http_response::json_response(
                    StatusCode::TOO_MANY_REQUESTS,
                    &serde_json::json!({"error":reason,"requestID":request_id,"scope":"local"}),
                );
                if let Ok(value) = axum::http::HeaderValue::from_str(&retry_after_secs.to_string())
                {
                    response.headers_mut().insert("retry-after", value);
                }
                return response;
            }
            if failure.kind == RuntimeFailureKind::ClientRequestRejected
                && failure.detail.as_deref() == Some("model_not_allowed")
            {
                let message = "requested model is not permitted by policy allowlist";
                guard.complete(403, Some(message.into()), failure);
                return super::http_response::json_response(
                    StatusCode::FORBIDDEN,
                    &serde_json::json!({
                        "error": "model_not_allowed",
                        "message": message,
                        "requestID": request_id,
                        "scope": "local",
                    }),
                );
            }
            if total_attempts == 0 && translation_rejected {
                failure.kind = sumpter_core::events::RuntimeFailureKind::ClientRequestRejected;
                guard.complete(400, Some("unsupported_translation".into()), failure);
                return error_response(
                    StatusCode::BAD_REQUEST,
                    &[("error", "unsupported_translation")],
                );
            }
            if total_attempts == 0
                && let Some(field) = policy_rejection
            {
                failure.kind = sumpter_core::events::RuntimeFailureKind::ClientRequestRejected;
                failure.detail = Some(format!(
                    "explicit compatibility profile does not support {field}"
                ));
                guard.complete(400, failure.detail.clone(), failure);
                return super::http_response::json_response(
                    StatusCode::BAD_REQUEST,
                    &serde_json::json!({"error":"unsupported_compatibility","field":field,"requestID":request_id}),
                );
            }
            // If the final transport failure followed a retryable response,
            // retain the largest bounded provider hint for the client-facing
            // error instead of dropping it at the round boundary.
            if failure.retry_after_seconds.is_none() {
                failure.retry_after_seconds = round_state.retry_after_seconds;
            }
            let (status, error, message) = match failure
                .upstream_status_code
                .filter(|status| RetryPolicy::is_endpoint_retryable_status(*status as u16))
            {
                Some(upstream_status) => (
                    StatusCode::from_u16(upstream_status as u16).unwrap_or(StatusCode::BAD_GATEWAY),
                    message_tokens::UPSTREAM_RETRYABLE_STATUS,
                    message_tokens::UPSTREAM_RETRYABLE_STATUS.to_string(),
                ),
                None => (
                    StatusCode::BAD_GATEWAY,
                    "upstream_unavailable",
                    match failure.kind {
                        RuntimeFailureKind::EndpointsExhausted => {
                            message_tokens::ALL_ENDPOINTS_FAILED.to_string()
                        }
                        RuntimeFailureKind::ResponseTimeout => "timeout".into(),
                        RuntimeFailureKind::ConnectionFailed => format!(
                            "connection failed: {}",
                            failure
                                .detail
                                .as_deref()
                                .unwrap_or("unknown transport error")
                        ),
                        RuntimeFailureKind::InvalidResponse => format!(
                            "invalid response: {}",
                            failure
                                .detail
                                .as_deref()
                                .unwrap_or("unknown response error")
                        ),
                        _ => failure
                            .detail
                            .clone()
                            .unwrap_or_else(|| message_tokens::ALL_ENDPOINTS_FAILED.into()),
                    },
                ),
            };
            let request_id = guard.request_id().to_string();
            guard.complete(status.as_u16() as i64, Some(message), failure.clone());
            let far_reset_no_retry = status == StatusCode::TOO_MANY_REQUESTS
                && !round_state.had_non_far_429_failure
                && round_state
                    .min_429_retry_after_seconds
                    .is_some_and(|seconds| seconds > FAR_RESET_RETRY_THRESHOLD_SECS);
            return proxy_failure_response(
                status,
                error,
                &request_id,
                &failure,
                retry.retry_delay_seconds,
                retry.pass_through_retry_delay,
                config.request_policy.max_client_retry_after_seconds,
                far_reset_no_retry,
            );
        }
    }

    /// 单次尝试的统一记账:accepted 返回响应;可重试/失败记入 round_state 并返回 None。
    /// 失败事件保留上游状态、传输错误与重试上下文。
    #[allow(clippy::too_many_arguments)]
    fn note_attempt(
        &self,
        endpoint: &PlannedEndpoint,
        attempt_started: Instant,
        is_failover: bool,
        purpose: RequestPurpose,
        client_kind: ClientKind,
        request_id: &str,
        response_timeout: Option<f64>,
        result: Result<crate::outbound::UpstreamResponse, TransportError>,
        body_raw_retry_after: Option<f64>,
        round_state: &mut RoundState,
    ) -> Option<crate::outbound::UpstreamResponse> {
        match result {
            Err(e) => {
                let failure = FailureInfo::from_transport(&e, response_timeout);
                let mut event = self.upstream_event(
                    endpoint,
                    502,
                    attempt_started.elapsed().as_millis() as i64,
                    is_failover,
                    Some(e.to_string()),
                    purpose,
                    client_kind,
                    request_id,
                );
                failure.apply_to(&mut event);
                self.complete_upstream(event);
                if e.is_retryable_before_response() {
                    round_state.retryable_failures += 1;
                    round_state.sticky_retryable_failures += 1;
                }
                round_state.note_failure(None, None);
                round_state.last_failure = Some(failure);
                None
            }
            Ok(response) => {
                if RetryPolicy::is_endpoint_retryable_status(response.status) {
                    let attempt_ttfb_ms = attempt_started.elapsed().as_millis() as i64;
                    let retry_after = retry_after_seconds(&response.headers);
                    let raw_retry_after = match (
                        raw_retry_after_seconds(&response.headers),
                        body_raw_retry_after,
                    ) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (a, b) => a.or(b),
                    };
                    let failure = FailureInfo::upstream_http(
                        response.status,
                        upstream_request_id(&response.headers),
                    );
                    let mut failure = failure;
                    failure.retry_after_seconds = retry_after;
                    let mut event = self.upstream_event(
                        endpoint,
                        response.status as i64,
                        attempt_ttfb_ms,
                        is_failover,
                        None,
                        purpose,
                        client_kind,
                        request_id,
                    );
                    failure.apply_to(&mut event);
                    event.ttfb_ms = Some(attempt_ttfb_ms);
                    self.complete_upstream(event);
                    if response.status != 500 {
                        round_state.retryable_failures += 1;
                        round_state.sticky_retryable_failures += 1;
                    }
                    round_state.note_retry_after(&response.headers);
                    round_state.note_failure(Some(response.status), raw_retry_after);
                    round_state.last_failure = Some(failure);
                    return None;
                }
                Some(response)
            }
        }
    }
}

#[cfg(test)]
mod random_sticky_tests {
    use super::*;
    use sumpter_core::config::{ContextMode, EndpointProtocolMode, ThinkingMode};

    fn endpoint(
        id: &str,
        priority: i64,
        strategy: ModelGroupSchedulingStrategy,
    ) -> PlannedEndpoint {
        PlannedEndpoint {
            endpoint_id: id.into(),
            endpoint_name: id.into(),
            model_group_id: Some("main".into()),
            model_group_name: Some("main".into()),
            model_group_rank: 0,
            scheduling_strategy: strategy,
            base_url: "https://example.invalid".into(),
            proxy_url: String::new(),
            custom_headers: Default::default(),
            resolve_ip: String::new(),
            configured_protocol: EndpointProtocolMode::OpenAI,
            source_format: ProviderProtocol::OpenAI,
            protocol: ProviderProtocol::OpenAI,
            user_agent: Default::default(),
            route_mode: RouteMode::Native,
            routed_model: "gpt-x".into(),
            upstream_model: "gpt-x".into(),
            priority,
            sticky_group: None,
            thinking: ThinkingMode::Adaptive,
            context: ContextMode::Standard,
            effort_override: None,
            failover_timeout_seconds: None,
            keep_alive: false,
        }
    }

    #[test]
    fn rotates_only_the_lowest_priority_random_sticky_bucket() {
        let endpoints = vec![
            endpoint("a", 0, ModelGroupSchedulingStrategy::RandomSticky),
            endpoint("b", 0, ModelGroupSchedulingStrategy::RandomSticky),
            endpoint("c", 10, ModelGroupSchedulingStrategy::RandomSticky),
        ];
        let mut groups = vec![
            ("a".into(), 0, 0, 0),
            ("b".into(), 0, 0, 1),
            ("c".into(), 0, 10, 2),
        ];
        rotate_random_sticky_bucket(&mut groups, &endpoints, None, |_| 1);
        assert_eq!(
            groups
                .iter()
                .map(|group| group.0.as_str())
                .collect::<Vec<_>>(),
            ["b", "a", "c"]
        );
    }

    #[test]
    fn existing_sticky_assignment_disables_random_rotation() {
        let endpoints = vec![
            endpoint("a", 0, ModelGroupSchedulingStrategy::RandomSticky),
            endpoint("b", 0, ModelGroupSchedulingStrategy::RandomSticky),
        ];
        let mut groups = vec![("a".into(), 0, 0, 0), ("b".into(), 0, 0, 1)];
        rotate_random_sticky_bucket(&mut groups, &endpoints, Some("a"), |_| {
            panic!("must not draw")
        });
        assert_eq!(
            groups
                .iter()
                .map(|group| group.0.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
    }

    fn engine(dir: Option<sumpter_core::config_store::ConfigDir>) -> Engine {
        Engine::new(
            AppConfig::bootstrap(),
            dir,
            Arc::new(crate::outbound::ReqwestTransport::new()),
        )
    }

    #[test]
    fn temporary_sessions_keep_the_admitted_order_without_reusing_old_affinity() {
        let engine = engine(None);
        let key = sticky::SessionKey {
            value: "temporary".into(),
            persistent: false,
        };
        let candidates = vec![
            endpoint("b", 0, ModelGroupSchedulingStrategy::RandomSticky),
            endpoint("a", 0, ModelGroupSchedulingStrategy::RandomSticky),
        ];
        engine.touch_session_success("a", &key, "a", &["a".into(), "b".into()], true, now_unix());
        for _ in 0..3 {
            let ordered = engine.ordered_endpoint_candidates(&candidates, &key, false);
            assert_eq!(ordered[0].endpoint_id, "b");
        }
    }

    #[test]
    fn persistent_claim_and_failover_survive_restart_and_clear() {
        let root = std::env::temp_dir().join(format!("sumpter-random-sticky-{}", new_event_id()));
        let dir = sumpter_core::config_store::ConfigDir::new(root.clone());
        let key = sticky::SessionKey {
            value: "a".repeat(64),
            persistent: true,
        };
        let candidates = vec![
            endpoint("a", 0, ModelGroupSchedulingStrategy::RandomSticky),
            endpoint("b", 0, ModelGroupSchedulingStrategy::RandomSticky),
        ];
        let eligible = vec!["a".into(), "b".into()];
        let first = engine(Some(dir.clone()));
        first.ensure_session_assignment(&key, "b", &eligible, now_unix());
        // A competing first request must use the winner's assignment.
        first.ensure_session_assignment(&key, "a", &eligible, now_unix());
        assert_eq!(
            first.ordered_endpoint_candidates(&candidates, &key, false)[0].endpoint_id,
            "b"
        );
        first.touch_session_success("a", &key, "b", &eligible, true, now_unix());
        drop(first);
        let restored = engine(Some(dir.clone()));
        assert_eq!(
            restored.ordered_endpoint_candidates(&candidates, &key, true)[0].endpoint_id,
            "a"
        );
        assert_eq!(
            restored
                .clear_session_sticky(std::slice::from_ref(&key.value))
                .unwrap(),
            1
        );
        assert!(dir.load_session_affinity().unwrap().is_empty());
        drop(restored);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shared_groups_stay_contiguous_and_missing_assignments_can_reselect() {
        let engine = engine(None);
        let key = sticky::SessionKey {
            value: "b".repeat(64),
            persistent: true,
        };
        let mut a = endpoint("a", 0, ModelGroupSchedulingStrategy::RandomSticky);
        let mut b = endpoint("b", 0, ModelGroupSchedulingStrategy::RandomSticky);
        a.sticky_group = Some("shared".into());
        b.sticky_group = Some("shared".into());
        engine.ensure_session_assignment(&key, "deleted", &["deleted".into()], now_unix());
        let ordered = engine.ordered_endpoint_candidates(&[a, b], &key, true);
        assert_eq!(
            ordered
                .iter()
                .map(|e| e.endpoint_id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        engine.ensure_session_assignment(&key, "shared", &["shared".into()], now_unix());
        assert_eq!(
            engine.inner.state.lock().unwrap().session_sticky[&key.value].label,
            "shared"
        );
    }

    #[test]
    fn round_robin_assigns_five_new_sessions_in_order_then_wraps() {
        let engine = engine(None);
        let candidates = ["a", "b", "c", "d", "e"]
            .into_iter()
            .map(|id| endpoint(id, 0, ModelGroupSchedulingStrategy::RoundRobinSticky))
            .collect::<Vec<_>>();
        let eligible = ["a", "b", "c", "d", "e"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>();
        let mut assigned = Vec::new();
        for index in 0..5 {
            let key = sticky::SessionKey {
                value: format!("session-{index}"),
                persistent: true,
            };
            let ordered = engine.ordered_endpoint_candidates(&candidates, &key, true);
            let selected = ordered[0].endpoint_id.clone();
            engine.ensure_session_assignment(&key, &selected, &eligible, now_unix());
            assigned.push(selected);
        }
        assert_eq!(assigned, ["a", "b", "c", "d", "e"]);
        let wrapped = sticky::SessionKey {
            value: "session-wrap".into(),
            persistent: true,
        };
        assert_eq!(
            engine.ordered_endpoint_candidates(&candidates, &wrapped, true)[0].endpoint_id,
            "a"
        );
    }

    #[test]
    fn round_robin_reuses_sticky_assignment_without_advancing_cursor() {
        let engine = engine(None);
        let candidates = vec![
            endpoint("a", 0, ModelGroupSchedulingStrategy::RoundRobinSticky),
            endpoint("b", 0, ModelGroupSchedulingStrategy::RoundRobinSticky),
        ];
        let key = sticky::SessionKey {
            value: "sticky-round-robin".into(),
            persistent: true,
        };
        let first = engine.ordered_endpoint_candidates(&candidates, &key, true);
        let first_group = first[0].scheduling_group().to_string();
        engine.ensure_session_assignment(&key, &first_group, &["a".into(), "b".into()], now_unix());
        assert_eq!(
            engine.ordered_endpoint_candidates(&candidates, &key, true)[0].endpoint_id,
            first[0].endpoint_id
        );
        assert!(
            !engine
                .inner
                .state
                .lock()
                .unwrap()
                .round_robin_cursors
                .is_empty()
        );
        engine.replace_config(AppConfig::bootstrap());
        assert!(
            engine
                .inner
                .state
                .lock()
                .unwrap()
                .round_robin_cursors
                .is_empty()
        );
    }

    #[test]
    fn concurrent_new_sessions_get_distinct_round_robin_slots() {
        let engine = Arc::new(engine(None));
        let candidates = Arc::new(
            ["a", "b", "c", "d", "e"]
                .into_iter()
                .map(|id| endpoint(id, 0, ModelGroupSchedulingStrategy::RoundRobinSticky))
                .collect::<Vec<_>>(),
        );
        let barrier = Arc::new(std::sync::Barrier::new(5));
        let handles = (0..5)
            .map(|index| {
                let engine = Arc::clone(&engine);
                let candidates = Arc::clone(&candidates);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    let key = sticky::SessionKey {
                        value: format!("concurrent-session-{index}"),
                        persistent: true,
                    };
                    engine.ordered_endpoint_candidates(&candidates, &key, true)[0]
                        .endpoint_id
                        .clone()
                })
            })
            .collect::<Vec<_>>();
        let selected = handles
            .into_iter()
            .map(|handle| handle.join().expect("round-robin worker panicked"))
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(
            selected,
            ["a", "b", "c", "d", "e"]
                .into_iter()
                .map(String::from)
                .collect()
        );
    }

    #[test]
    fn round_robin_cursors_are_isolated_by_model_and_priority() {
        let engine = engine(None);
        let base = ["a", "b"]
            .into_iter()
            .map(|id| endpoint(id, 0, ModelGroupSchedulingStrategy::RoundRobinSticky))
            .collect::<Vec<_>>();
        let key = |suffix: &str| sticky::SessionKey {
            value: format!("isolated-{suffix}"),
            persistent: true,
        };
        assert_eq!(
            engine.ordered_endpoint_candidates(&base, &key("gpt-1"), true)[0].endpoint_id,
            "a"
        );
        assert_eq!(
            engine.ordered_endpoint_candidates(&base, &key("gpt-2"), true)[0].endpoint_id,
            "b"
        );

        let mut other_model = base.clone();
        for endpoint in &mut other_model {
            endpoint.routed_model = "claude-x".into();
        }
        assert_eq!(
            engine.ordered_endpoint_candidates(&other_model, &key("claude"), true)[0].endpoint_id,
            "a"
        );

        let other_priority = base
            .iter()
            .cloned()
            .map(|mut endpoint| {
                endpoint.priority = 10;
                endpoint
            })
            .collect::<Vec<_>>();
        assert_eq!(
            engine.ordered_endpoint_candidates(&other_priority, &key("priority"), true)[0]
                .endpoint_id,
            "a"
        );
        let mut other_group = base.clone();
        for endpoint in &mut other_group {
            endpoint.model_group_id = Some("other".into());
        }
        assert_eq!(
            engine.ordered_endpoint_candidates(&other_group, &key("group"), true)[0].endpoint_id,
            "a"
        );
        assert_eq!(
            engine.inner.state.lock().unwrap().round_robin_cursors.len(),
            4
        );
    }

    #[test]
    fn concurrent_requests_for_one_session_consume_only_one_slot() {
        let engine = engine(None);
        let candidates = ["a", "b", "c", "d", "e"]
            .map(|id| endpoint(id, 0, ModelGroupSchedulingStrategy::RoundRobinSticky));
        let key = sticky::SessionKey {
            value: "same-conversation".into(),
            persistent: true,
        };
        let barrier = std::sync::Barrier::new(5);
        std::thread::scope(|scope| {
            let workers = (0..5)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        engine.ordered_endpoint_candidates(&candidates, &key, true)[0]
                            .endpoint_id
                            .clone()
                    })
                })
                .collect::<Vec<_>>();
            for worker in workers {
                assert_eq!(worker.join().unwrap(), "a");
            }
        });
        let next = sticky::SessionKey {
            value: "next-conversation".into(),
            persistent: true,
        };
        assert_eq!(
            engine.ordered_endpoint_candidates(&candidates, &next, true)[0].endpoint_id,
            "b"
        );
    }

    #[test]
    fn round_robin_retry_order_does_not_advance_cursor() {
        let engine = engine(None);
        let mut candidates = ["a", "b", "c", "d"]
            .map(|id| endpoint(id, 0, ModelGroupSchedulingStrategy::RoundRobinSticky));
        candidates[3].priority = 10;
        let key = sticky::SessionKey {
            value: "no-session-id".into(),
            persistent: false,
        };
        engine.ordered_endpoint_candidates(&candidates, &key, true);
        engine.ordered_endpoint_candidates(&candidates, &key, true);
        let admitted = engine.ordered_endpoint_candidates(&candidates, &key, true);
        assert_eq!(
            admitted
                .iter()
                .map(|e| e.endpoint_id.as_str())
                .collect::<Vec<_>>(),
            ["c", "a", "b", "d"]
        );
        assert_eq!(
            engine.ordered_endpoint_candidates(&admitted, &key, false),
            admitted
        );
        assert_eq!(
            engine.ordered_endpoint_candidates(&candidates, &key, true)[0].endpoint_id,
            "a"
        );
        assert!(engine.inner.state.lock().unwrap().session_sticky.is_empty());
    }

    #[test]
    fn round_robin_restart_restores_affinity_but_starts_fresh_cursor() {
        let root = std::env::temp_dir().join(format!("sumpter-round-robin-{}", new_event_id()));
        let dir = sumpter_core::config_store::ConfigDir::new(root.clone());
        let candidates = ["a", "b", "c"]
            .map(|id| endpoint(id, 0, ModelGroupSchedulingStrategy::RoundRobinSticky));
        let key = |index| sticky::SessionKey {
            value: format!("{index:064x}"),
            persistent: true,
        };
        let first = engine(Some(dir.clone()));
        assert_eq!(
            first.ordered_endpoint_candidates(&candidates, &key(1), true)[0].endpoint_id,
            "a"
        );
        assert_eq!(
            first.ordered_endpoint_candidates(&candidates, &key(2), true)[0].endpoint_id,
            "b"
        );
        let wire: Value =
            serde_json::from_slice(&std::fs::read(root.join("session_affinity.json")).unwrap())
                .unwrap();
        assert_eq!(wire.as_object().unwrap().len(), 2);
        assert_eq!(
            wire["sessions"][&key(2).value].as_object().unwrap().len(),
            2
        );
        drop(first);
        let restored = engine(Some(dir));
        assert_eq!(
            restored.ordered_endpoint_candidates(&candidates, &key(2), true)[0].endpoint_id,
            "b"
        );
        assert_eq!(
            restored.ordered_endpoint_candidates(&candidates, &key(3), true)[0].endpoint_id,
            "a"
        );
        restored.clear_session_sticky(&[key(2).value]).unwrap();
        assert_eq!(
            restored.ordered_endpoint_candidates(&candidates, &key(2), true)[0].endpoint_id,
            "b"
        );
        let remaining = [candidates[0].clone(), candidates[2].clone()];
        let reselected = restored.ordered_endpoint_candidates(&remaining, &key(2), true);
        assert_eq!(reselected[0].endpoint_id, "a");
        drop(restored);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn compaction_seal_affinity_promotes_origin_endpoint_first_stably() {
        let mut candidates = [
            endpoint("ep_a", 0, ModelGroupSchedulingStrategy::RoundRobinSticky),
            endpoint("ep_b", 0, ModelGroupSchedulingStrategy::RoundRobinSticky),
            endpoint("ep_c", 1, ModelGroupSchedulingStrategy::RoundRobinSticky),
        ];
        prioritize_compaction_seal_endpoint(&mut candidates, Some("ep_b"));
        assert_eq!(
            candidates
                .iter()
                .map(|ep| ep.endpoint_id.as_str())
                .collect::<Vec<_>>(),
            ["ep_b", "ep_a", "ep_c"]
        );

        prioritize_compaction_seal_endpoint(&mut candidates, Some("missing"));
        assert_eq!(
            candidates
                .iter()
                .map(|ep| ep.endpoint_id.as_str())
                .collect::<Vec<_>>(),
            ["ep_b", "ep_a", "ep_c"]
        );
    }
}
