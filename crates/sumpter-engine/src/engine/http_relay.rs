//! Http relay implementation for the shared engine.

use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use serde_json::Value;
use sumpter_core::bridge::{self, SseBridge};
use sumpter_core::bridge_gemini;
use sumpter_core::bridge_in::{self, ClientDialect};
use sumpter_core::config::{AppConfig, ProviderProtocol};
use sumpter_core::events::{RuntimeEventPhase, message_tokens};
use sumpter_core::routing::PlannedEndpoint;
use sumpter_core::stream_terminal::{SseDialect, SseTerminal, SseTerminalTracker};

use crate::outbound::TransportError;
use crate::request_build::PassthroughKind;

use super::Engine;
use super::completion::{CompletionGuard, UpstreamAttempt};
use super::context::{ClientOut, upstream_request_id};
use super::dispatch::{effective_stream_idle_timeout_for_request, retry_after_seconds};
use super::events::{new_event_id, protocol_token};
use super::failure::StreamReadError;
use super::http_response::error_response;
use super::protocol::{
    is_live_bootstrap_request, is_videos_create_request, live_call_id_from_headers,
    live_call_id_from_payload, video_id_from_headers, video_id_from_payload,
};
use super::response_decode::{ObservationIssue, ResponseDecoder};
use crate::http_headers::{connection_fields, is_hop_by_hop};

struct RelayState {
    upstream: BoxStream<'static, Result<Bytes, TransportError>>,
    bridge: Option<Box<dyn SseBridge>>,
    /// 入站 OpenAI 兼容层的客户端方言桥(Anthropic SSE → chat/Responses)。
    client_bridge: Option<Box<dyn SseBridge>>,
    /// 观察客户端实际收到的 SSE，不改变转发字节。
    terminal_tracker: Option<SseTerminalTracker>,
    /// 观察协议转换前的上游响应，保证 usage 是 Provider 实际返回值。
    upstream_summary_tracker: Option<SseTerminalTracker>,
    upstream_dialect: Option<SseDialect>,
    response_decoder: Option<ResponseDecoder>,
    compressed: bool,
    observation_issue: Option<ObservationIssue>,
    deferred_terminal: Option<SseTerminal>,
    /// Only terminals in output already yielded to the client can settle Drop.
    delivered_terminal: Option<SseTerminal>,
    /// Converted terminal output waits for validation of the compressed source.
    held_bridge_output: Vec<u8>,
    observe_sse: bool,
    upstream_observe_sse: bool,
    /// 严格协议边界：流式响应必须有 SSE 终止事件，严格非流式对话 JSON
    /// 必须有可识别的终态；EOF 只能作为其他旧路径的兼容兜底。
    strict_terminal: bool,
    /// Bounded response capture used only for Realtime client-secret
    /// registration; ordinary resource payloads remain byte-for-byte streamed.
    realtime_secret_body: Option<Vec<u8>>,
    realtime_secret_endpoint_id: Option<String>,
    realtime_secret_model: Option<String>,
    realtime_secret_session: Option<Value>,
    live_session_body: Option<Vec<u8>>,
    live_session_endpoint_id: Option<String>,
    live_session_model: Option<String>,
    video_session_body: Option<Vec<u8>>,
    video_session_endpoint_id: Option<String>,
    video_session_model: Option<String>,
    compaction_seal_buffer: Option<Vec<u8>>,
    compaction_seal_line_overflow: bool,
    compaction_seal_endpoint_id: Option<String>,
    idle_timeout: Option<Duration>,
    prefetched: Option<(usize, tokio::time::Instant)>,
    guard: CompletionGuard,
    finished: bool,
    upstream_eof: bool,
}

const UPSTREAM_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
const UPSTREAM_DRAIN_MAX_BYTES: usize = 4096;

/// 当下游客户端已经拿到协议终态并结束流时，在后台有界读取上游剩余尾部字节
/// （例如 chunked terminator 或延迟到达的尾帧），让 `reqwest` 能将连接安全归还
/// Keep-Alive 池而完全不阻塞客户端响应完成。不携带 `CompletionGuard`。
fn spawn_bounded_upstream_drain(mut upstream: BoxStream<'static, Result<Bytes, TransportError>>) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        let deadline = tokio::time::Instant::now() + UPSTREAM_DRAIN_TIMEOUT;
        let mut drained_bytes = 0usize;
        while drained_bytes < UPSTREAM_DRAIN_MAX_BYTES {
            let Ok(item) = tokio::time::timeout_at(deadline, upstream.next()).await else {
                break;
            };
            match item {
                Some(Ok(chunk)) => {
                    drained_bytes = drained_bytes.saturating_add(chunk.len());
                }
                Some(Err(_)) | None => break,
            }
        }
    });
}

impl RelayState {
    fn observed_client_terminal(&self) -> Option<SseTerminal> {
        self.deferred_terminal.clone().or_else(|| {
            self.terminal_tracker
                .as_ref()
                .and_then(|tracker| tracker.pending_terminal().cloned())
        })
    }

    fn bridge_observation_error(&mut self) -> Option<std::io::Error> {
        if self.bridge.is_none() && self.client_bridge.is_none() {
            return None;
        }
        let issue = self.observation_issue?;
        self.finished = true;
        self.upstream_eof = true;
        self.held_bridge_output.clear();
        self.mark_observation_incomplete();
        self.finalize_response_metadata();
        let error = StreamReadError::ObservationFailed(issue.token());
        let detail = error.to_string();
        self.guard.complete_from_stream(Some(error));
        Some(std::io::Error::other(detail))
    }

    fn observe_client_bytes(&mut self, data: &[u8]) {
        let terminal = self.terminal_tracker.as_mut().and_then(|tracker| {
            if self.observe_sse {
                tracker.push(data)
            } else {
                tracker.observe_json(data)
            }
        });
        if let Some(terminal) = terminal {
            self.deferred_terminal = Some(terminal);
        }
        if let Some(tracker) = &self.terminal_tracker {
            self.guard.set_tool_calls(tracker.tool_calls());
        }
    }

    fn observe_compaction_bytes(&mut self, data: &[u8]) {
        const MAX_COMPACTION_CAPTURE_BYTES: usize = 4 * 1024 * 1024;
        if self.compaction_seal_buffer.is_none() || self.compaction_seal_endpoint_id.is_none() {
            return;
        }
        if !self.observe_sse {
            if let Some(buffer) = &mut self.compaction_seal_buffer
                && !self.compaction_seal_line_overflow
            {
                if buffer.len().saturating_add(data.len()) <= MAX_COMPACTION_CAPTURE_BYTES {
                    buffer.extend_from_slice(data);
                } else {
                    buffer.clear();
                    self.compaction_seal_line_overflow = true;
                }
            }
            return;
        }
        // SSE 流按完整事件块（空行分隔）提取 compaction 密文，支持多行 `data:` 帧。
        let mut completed_events: Vec<Vec<u8>> = Vec::new();
        if let Some(buffer) = &mut self.compaction_seal_buffer {
            for &byte in data {
                if byte == b'\r' {
                    continue;
                }
                if !self.compaction_seal_line_overflow {
                    if buffer.len() < MAX_COMPACTION_CAPTURE_BYTES {
                        buffer.push(byte);
                    } else {
                        buffer.clear();
                        self.compaction_seal_line_overflow = true;
                    }
                }
                if byte == b'\n' {
                    if self.compaction_seal_line_overflow {
                        // Reset overflow on blank-line boundary `\n\n`.
                        if buffer.last() == Some(&b'\n') {
                            buffer.clear();
                            self.compaction_seal_line_overflow = false;
                        } else {
                            buffer.push(b'\n');
                        }
                    } else if buffer.ends_with(b"\n\n") {
                        let event = std::mem::take(buffer);
                        if event.len() > 2 {
                            completed_events.push(event);
                        }
                    }
                }
            }
        }
        if let Some(endpoint_id) = self.compaction_seal_endpoint_id.as_deref() {
            for event in completed_events {
                self.guard.engine.register_compaction_seals_from_response(
                    &event,
                    true,
                    endpoint_id,
                );
            }
        }
    }

    fn process_decoded(&mut self, data: &[u8], output: &mut Vec<u8>) {
        if let Some(tracker) = &mut self.upstream_summary_tracker {
            if self.upstream_observe_sse {
                let _ = tracker.push(data);
            } else {
                tracker.observe_json(data);
            }
            self.guard.record_response_summary(tracker);
        }
        self.observe_compaction_bytes(data);
        if self.bridge.is_some() || self.client_bridge.is_some() {
            let mut out = self
                .bridge
                .as_mut()
                .map_or_else(|| data.to_vec(), |bridge| bridge.feed(data));
            if let Some(client) = &mut self.client_bridge {
                out = client.feed(&out);
            }
            self.observe_client_bytes(&out);
            if self.compressed && self.observed_client_terminal().is_some() {
                // Do not send a converted success marker before a late CRC or
                // truncated trailer can turn this attempt into a decode error.
                const MAX_HELD_BYTES: usize = 64 * 1024 * 1024;
                if out.len() > MAX_HELD_BYTES.saturating_sub(self.held_bridge_output.len()) {
                    self.observation_issue
                        .get_or_insert(ObservationIssue::BridgeOutputLimitExceeded);
                } else {
                    self.held_bridge_output.extend_from_slice(&out);
                }
            } else {
                output.extend_from_slice(&out);
            }
        } else {
            // Native relay: inspect the decoded view but forward the wire view.
            self.observe_client_bytes(data);
        }
    }

    fn decode_observation(&mut self, wire: Option<&Bytes>) -> Vec<u8> {
        let mut output = Vec::new();
        if let Some(mut decoder) = self.response_decoder.take() {
            match wire {
                Some(bytes) => decoder.feed(bytes, |data| self.process_decoded(data, &mut output)),
                None => decoder.finish(|data| self.process_decoded(data, &mut output)),
            }
            self.observation_issue = self.observation_issue.or(decoder.issue());
            self.response_decoder = Some(decoder);
        }
        if self.observation_issue.is_some() {
            self.mark_observation_incomplete();
        }
        output
    }

    fn mark_observation_incomplete(&mut self) {
        if let Some(tracker) = &mut self.upstream_summary_tracker {
            tracker.mark_observation_incomplete();
            self.guard.record_response_summary(tracker);
        }
        if let Some(tracker) = &mut self.terminal_tracker {
            tracker.mark_observation_incomplete();
        }
    }

    /// Inspect a newly received resource chunk as soon as it arrives.  Live
    /// and Video providers are not consistent about framing: some return one
    /// JSON object, others emit SSE/NDJSON and may split the id across many
    /// chunks.  The bounded capture buffers let us recognize all of those
    /// forms without changing the bytes sent to the caller.
    fn observe_resource_metadata(&mut self) {
        if let Some(body) = self.video_session_body.as_deref()
            && let Some(video_id) = video_id_from_payload(body)
            && let (Some(endpoint_id), Some(model)) = (
                self.video_session_endpoint_id.as_deref(),
                self.video_session_model.as_deref(),
            )
        {
            let endpoint_id = endpoint_id.to_string();
            let model = model.to_string();
            self.video_session_body = None;
            self.guard
                .engine
                .register_video_session(&video_id, &endpoint_id, &model);
        }
        if let Some(body) = self.live_session_body.as_deref()
            && let Some(call_id) = live_call_id_from_payload(body)
            && let (Some(endpoint_id), Some(model)) = (
                self.live_session_endpoint_id.as_deref(),
                self.live_session_model.as_deref(),
            )
        {
            let endpoint_id = endpoint_id.to_string();
            let model = model.to_string();
            self.live_session_body = None;
            self.guard
                .engine
                .register_live_session(&call_id, &endpoint_id, &model);
        }
    }

    /// Finalize bounded response metadata exactly once.
    ///
    /// Native resource responses can be delivered as a single chunk that
    /// already contains a protocol terminal event.  The relay marks itself
    /// finished before yielding that chunk, which means a later poll may not
    /// reach the ordinary EOF branch.  Taking each capture buffer here makes
    /// registration independent of chunking and keeps duplicate header/body
    /// observations harmless.
    fn finalize_response_metadata(&mut self) {
        if let Some(secret_body) = self.realtime_secret_body.take() {
            self.guard.engine.register_realtime_client_secret_from_body(
                &secret_body,
                self.realtime_secret_endpoint_id.as_deref(),
                self.realtime_secret_model.as_deref(),
                self.realtime_secret_session.take(),
                self.guard
                    .meta
                    .request_context
                    .as_ref()
                    .and_then(|context| context.inbound_token.clone()),
            );
        }
        if let Some(video_body) = self.video_session_body.take()
            && let (Some(endpoint_id), Some(model)) = (
                self.video_session_endpoint_id.as_deref(),
                self.video_session_model.as_deref(),
            )
            && let Some(video_id) = video_id_from_payload(&video_body)
        {
            self.guard
                .engine
                .register_video_session(&video_id, endpoint_id, model);
        }
        if let Some(live_body) = self.live_session_body.take()
            && let (Some(endpoint_id), Some(model)) = (
                self.live_session_endpoint_id.as_deref(),
                self.live_session_model.as_deref(),
            )
            && let Some(call_id) = live_call_id_from_payload(&live_body)
        {
            self.guard
                .engine
                .register_live_session(&call_id, endpoint_id, model);
        }
        if let (Some(buffer), Some(endpoint_id)) = (
            self.compaction_seal_buffer.take(),
            self.compaction_seal_endpoint_id.take(),
        ) && !self.compaction_seal_line_overflow
            && !buffer.is_empty()
        {
            self.guard.engine.register_compaction_seals_from_response(
                &buffer,
                self.observe_sse,
                &endpoint_id,
            );
        }
        self.compaction_seal_line_overflow = false;
    }
}

async fn read_next(state: &mut RelayState) -> Result<Option<Bytes>, StreamReadError> {
    let prefetched_at = match state.prefetched.as_mut() {
        Some((remaining, _)) if *remaining > 0 => {
            *remaining -= 1;
            let next = state.upstream.next().await;
            if !matches!(next, Some(Ok(_))) {
                state.upstream_eof = true;
            }
            return next.transpose().map_err(StreamReadError::Upstream);
        }
        _ => state.prefetched.take().map(|(_, at)| at),
    };
    let next = state.upstream.next();
    match state.idle_timeout {
        Some(deadline) => match tokio::time::timeout(
            prefetched_at.map_or(deadline, |at| deadline.saturating_sub(at.elapsed())),
            next,
        )
        .await
        {
            Ok(item) => {
                if !matches!(item, Some(Ok(_))) {
                    state.upstream_eof = true;
                }
                item.transpose().map_err(StreamReadError::Upstream)
            }
            Err(_) => {
                state.upstream_eof = true;
                Err(StreamReadError::IdleTimeout(deadline))
            }
        },
        None => {
            let item = next.await;
            if !matches!(item, Some(Ok(_))) {
                state.upstream_eof = true;
            }
            item.transpose().map_err(StreamReadError::Upstream)
        }
    }
}
impl Drop for RelayState {
    fn drop(&mut self) {
        if self.finished {
            if !self.upstream_eof && tokio::runtime::Handle::try_current().is_ok() {
                self.upstream_eof = true;
                let upstream =
                    std::mem::replace(&mut self.upstream, futures_util::stream::empty().boxed());
                spawn_bounded_upstream_drain(upstream);
            }
            return;
        }
        let Some(terminal) = self.delivered_terminal.take() else {
            return; // CompletionGuard retains the genuine mid-stream cancellation path.
        };
        // Validate only bytes already received. Never read more upstream data,
        // invent HTTP EOF, or observe additional output the client did not get.
        let mut issue = self.observation_issue;
        if issue.is_none()
            && self.compressed
            && let Some(decoder) = &mut self.response_decoder
        {
            decoder.finish(|_| {});
            issue = decoder.issue().map(|error| match error {
                ObservationIssue::TruncatedCompressedData => {
                    ObservationIssue::ClientClosedBeforeValidation
                }
                other => other,
            });
        }
        self.mark_observation_incomplete();
        if issue.is_some() || self.upstream_dialect == Some(SseDialect::Gemini) {
            self.guard.mark_output_timing_incomplete();
        }
        self.guard.trace(
            "client_closed_after_terminal",
            None,
            issue.map_or(
                "received_bytes_validated_without_http_eof",
                ObservationIssue::token,
            ),
            None,
        );
        self.guard.record_stream_terminal(&terminal);
        self.finalize_response_metadata();
        if let Some(issue) = issue {
            self.guard
                .complete_from_stream(Some(StreamReadError::ObservationFailed(issue.token())));
        } else {
            self.guard.complete_from_protocol_terminal(terminal);
        }
    }
}

impl Engine {
    /// accepted 之后的 relay:直连剥 hop-by-hop 原样转;桥接改写 200 + SSE 头。
    /// 完成/中断/断开的记账全部挂在响应体流的生命周期上。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn relay(
        &self,
        config: &AppConfig,
        endpoint: &PlannedEndpoint,
        response: crate::outbound::UpstreamResponse,
        mut guard: CompletionGuard,
        method: &str,
        path_and_query: &str,
        attempt_started: Instant,
        attempt_ttfb_ms: i64,
        output_timing: Option<super::output_timing::ObservedOutputTiming>,
        prefetched: Option<(usize, tokio::time::Instant)>,
        is_failover: bool,
        capture_attempt_id: String,
        request_declared_stop_sequences: bool,
        server_retrieval: bool,
        client_out: Option<ClientOut>,
        client_stream: bool,
        capture_realtime_secret: bool,
        realtime_secret_request_session: Option<Value>,
    ) -> Response {
        let live_bootstrap = is_live_bootstrap_request(method, path_and_query);
        let video_create = is_videos_create_request(method, path_and_query);
        let live_header_id = if live_bootstrap && (200..=299).contains(&response.status) {
            live_call_id_from_headers(&response.headers)
        } else {
            None
        };
        if live_bootstrap
            && (200..=299).contains(&response.status)
            && let Some(call_id) = live_header_id.as_deref()
        {
            self.register_live_session(call_id, &endpoint.endpoint_id, &endpoint.routed_model);
        }
        let video_header_id = if video_create && (200..=299).contains(&response.status) {
            video_id_from_headers(&response.headers)
        } else {
            None
        };
        if let Some(video_id) = video_header_id.as_deref() {
            self.register_video_session(video_id, &endpoint.endpoint_id, &endpoint.routed_model);
        }
        let passthrough = client_out
            .as_ref()
            .is_some_and(|client| client.passthrough.is_some());
        let bridging = !passthrough
            && endpoint.protocol != ProviderProtocol::Anthropic
            && response.status == 200;
        let upstream_request_id = upstream_request_id(&response.headers);
        let response_retry_after = retry_after_seconds(&response.headers);
        let request_id = guard.request_id().to_string();

        // in-flight upstream 事件:响应头一到即可见;消息先带上直连/桥接信息,
        // 完成时由 guard 按同一词表重建覆盖。
        let upstream_event_id = new_event_id();
        let in_flight_message = message_tokens::join(&[
            match client_out
                .as_ref()
                .filter(|client| client.passthrough.is_some())
            {
                Some(client) => (response.status == 200).then(|| {
                    format!(
                        "{}{}",
                        message_tokens::PASSTHROUGH_PREFIX,
                        client.passthrough_kind.token()
                    )
                }),
                None => bridging.then(|| {
                    format!(
                        "{}{}",
                        message_tokens::BRIDGE_PREFIX,
                        protocol_token(endpoint.protocol)
                    )
                }),
            },
        ]);
        // 响应头延迟由 dispatch 记录，不包含可选流前奏检查的等待时间。
        let mut in_flight = self.upstream_event(
            endpoint,
            response.status as i64,
            0,
            is_failover,
            in_flight_message.clone(),
            guard.meta.purpose,
            guard.meta.client_kind,
            &request_id,
        );
        in_flight.id = upstream_event_id.clone();
        in_flight.phase = Some(RuntimeEventPhase::InFlight);
        in_flight.transport = guard.meta.transport;
        in_flight.outcome = None;
        in_flight.ttfb_ms = Some(attempt_ttfb_ms);
        in_flight.upstream_status_code = Some(response.status as i64);
        in_flight.upstream_request_id = upstream_request_id.clone();
        in_flight.client_model = Some(guard.meta.client_model.clone());
        in_flight.effective_model = Some(guard.meta.effective_model.clone());
        in_flight.feature_rule_id = guard.meta.feature_rule_id.clone();
        in_flight.codex_metadata = guard.meta.codex_metadata.clone();
        in_flight.client_declared = guard.meta.client_declared.clone();
        in_flight.grok_metadata = guard.meta.grok_metadata.clone();
        self.record_event(in_flight);

        guard.attach_upstream(UpstreamAttempt {
            event_id: upstream_event_id,
            endpoint: endpoint.clone(),
            started: attempt_started,
            ttfb_ms: attempt_ttfb_ms,
            output_timing,
            is_failover,
            upstream_request_id,
            retry_after_seconds: response_retry_after,
            capture_attempt_id,
        });
        guard.set_status(response.status as i64);
        // client in-flight 事件同步补上入口归属与直连/桥接信息。
        // unmatched_no_tools 是请求自身属性(与入口无关),只进 client 侧;
        // 这里就带上,免得流式期间不显示、完成后才冒出来。
        let client_in_flight_message = message_tokens::join(&[
            in_flight_message,
            guard
                .meta
                .unmatched_no_tools
                .then(|| message_tokens::UNMATCHED_NO_TOOLS.to_string()),
        ]);
        guard.record_streaming_started(client_in_flight_message);

        let bridge: Option<Box<dyn SseBridge>> = if bridging {
            let message_id = bridge::new_message_id();
            // 如果还要经过客户端方言桥,上游桥必须继续输出 Anthropic SSE;
            // 客户端桥才有事件可消费。只有单桥(Anthropic 入站)的非流式请求
            // 才允许由上游桥直接聚合成 JSON。
            let bridge_stream = client_stream
                || client_out
                    .as_ref()
                    .is_some_and(|client| client.passthrough.is_none());
            // 请求侧是否声明 stop_sequences:chat 桥回映射 stop_reason 用。
            let declared_stops = request_declared_stop_sequences;
            // 服务端检索模式：WebSearch/WebFetch 的上游搜索调用和引用需桥回 Anthropic SSE。
            match endpoint.protocol {
                ProviderProtocol::OpenAI => {
                    Some(Box::new(bridge::OpenAiStreamBridge::new_with_stream(
                        message_id,
                        endpoint.upstream_model.clone(),
                        declared_stops,
                        server_retrieval,
                        bridge_stream,
                    )))
                }
                ProviderProtocol::OpenAIResponses => {
                    Some(Box::new(bridge::ResponsesStreamBridge::new_with_stream(
                        message_id,
                        endpoint.upstream_model.clone(),
                        server_retrieval,
                        bridge_stream,
                    )))
                }
                // Gemini 上游:在流中把 Interactions 或 generateContent 的结果桥回 Anthropic SSE。
                // 该桥同时记录真实的 assistant parts(含 thoughtSignature),供本轮
                // 结束时写入会话回放状态。
                ProviderProtocol::Gemini => Some(Box::new(bridge_gemini::GeminiStreamBridge::new(
                    message_id,
                    endpoint.upstream_model.clone(),
                    bridge_stream,
                ))),
                ProviderProtocol::Anthropic => None,
            }
        } else {
            None
        };

        // 客户端方言桥:统一 Anthropic SSE → chat/Responses SSE 或非流式 JSON。
        let client_bridge: Option<Box<dyn SseBridge>> = match (&client_out, response.status) {
            (Some(client), 200) if client.passthrough.is_none() => {
                let message_id = bridge::new_message_id();
                Some(
                    match client.dialect.expect("bridged OpenAI client has a dialect") {
                        ClientDialect::Chat => Box::new(bridge_in::ChatClientBridge::new(
                            message_id,
                            endpoint.upstream_model.clone(),
                            client.stream,
                        )) as Box<dyn SseBridge>,
                        ClientDialect::Responses => {
                            Box::new(bridge_in::ResponsesClientBridge::new(
                                message_id,
                                endpoint.upstream_model.clone(),
                                client.stream,
                            ))
                        }
                        ClientDialect::Gemini
                            if super::protocol::is_interactions_path(
                                super::protocol::path_without_query(path_and_query),
                            ) =>
                        {
                            Box::new(bridge_gemini::GeminiClientBridge::interactions(
                                endpoint.upstream_model.clone(),
                                client.stream,
                                message_id,
                            ))
                        }
                        ClientDialect::Gemini => Box::new(bridge_gemini::GeminiClientBridge::new(
                            endpoint.upstream_model.clone(),
                            client.stream,
                        )),
                    },
                )
            }
            _ => None,
        };
        let client_streaming =
            client_bridge.is_some() && client_out.as_ref().is_some_and(|client| client.stream);
        let client_json = client_bridge.is_some() && !client_streaming;
        // Observe both SSE and non-stream JSON at the client boundary. The
        // latter is required for non-stream tool calls and structured failed /
        // incomplete statuses; the observer only emits a terminal once the
        // complete bounded JSON object has arrived.
        // Raw relay must never terminate early based on a JSON field that only
        // happens to resemble a known protocol terminal event. Known native
        // protocol paths still need their terminal tracker for correct stream
        // lifecycle accounting; only the explicit Raw marker disables it.
        let raw_passthrough = client_out
            .as_ref()
            .is_some_and(|client| client.passthrough_kind == PassthroughKind::Raw);
        let terminal_tracker = (!raw_passthrough && response.status == 200).then(|| {
            let dialect = client_out
                .as_ref()
                .map(|client| client.terminal_dialect)
                .unwrap_or(SseDialect::Anthropic);
            SseTerminalTracker::new(dialect)
        });
        let upstream_dialect = (response.status == 200).then(|| {
            if passthrough {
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
            }
        });
        let upstream_summary_tracker = upstream_dialect.map(SseTerminalTracker::new);

        let realtime_request = client_out
            .as_ref()
            .is_some_and(|client| client.passthrough_kind == PassthroughKind::Realtime);
        let idle_timeout =
            effective_stream_idle_timeout_for_request(&config.retry, realtime_request)
                .map(Duration::from_secs_f64);
        // Native conversation endpoints have a JSON-level terminal contract
        // even when the caller requested `stream: false`.  A 200 response
        // whose body is malformed, truncated, or still in progress must not
        // be counted as a successful request merely because the transport
        // reached EOF.  Keep the stricter check scoped to Messages and native
        // Chat/Responses; compact, images, completions, count_tokens and
        // alpha-search use independent unary schemas without a shared
        // terminal field.
        let strict_terminal = response.status == 200
            && if passthrough && !client_stream {
                client_out.as_ref().is_some_and(|client| {
                    matches!(
                        client.passthrough_kind,
                        PassthroughKind::Chat
                            | PassthroughKind::Responses
                            | PassthroughKind::GeminiGenerate
                            | PassthroughKind::GeminiSession
                    )
                })
            } else if !passthrough && client_out.is_none() && !client_stream {
                // Native Anthropic Messages (`/v1/messages`).
                true
            } else {
                passthrough && client_stream
            };
        let response_decoder = (!raw_passthrough && response.status == 200)
            .then(|| ResponseDecoder::new(&response.headers));
        let compressed = response_decoder
            .as_ref()
            .is_some_and(ResponseDecoder::is_compressed);
        let capture_compaction_seal = response.status == 200
            && endpoint.protocol == ProviderProtocol::OpenAIResponses
            && passthrough
            && client_out.as_ref().is_some_and(|client| {
                matches!(
                    client.passthrough_kind,
                    PassthroughKind::Responses | PassthroughKind::ResponsesCompact
                )
            });
        let state = RelayState {
            upstream: response.stream,
            response_decoder,
            compressed,
            observation_issue: None,
            deferred_terminal: None,
            delivered_terminal: None,
            held_bridge_output: Vec::new(),
            bridge,
            client_bridge,
            terminal_tracker,
            upstream_summary_tracker,
            upstream_dialect,
            observe_sse: client_stream,
            upstream_observe_sse: client_stream || bridging || client_json || client_streaming,
            strict_terminal,
            realtime_secret_body: (capture_realtime_secret
                && (200..=299).contains(&response.status))
            .then(Vec::new),
            realtime_secret_endpoint_id: capture_realtime_secret
                .then(|| endpoint.endpoint_id.clone()),
            realtime_secret_model: capture_realtime_secret.then(|| endpoint.routed_model.clone()),
            realtime_secret_session: realtime_secret_request_session,
            live_session_body: (live_bootstrap
                && (200..=299).contains(&response.status)
                && live_header_id.is_none())
            .then(Vec::new),
            live_session_endpoint_id: live_bootstrap.then(|| endpoint.endpoint_id.clone()),
            live_session_model: live_bootstrap.then(|| endpoint.routed_model.clone()),
            video_session_body: (video_create
                && (200..=299).contains(&response.status)
                && video_header_id.is_none())
            .then(Vec::new),
            video_session_endpoint_id: video_create.then(|| endpoint.endpoint_id.clone()),
            video_session_model: video_create.then(|| endpoint.routed_model.clone()),
            compaction_seal_buffer: capture_compaction_seal.then(Vec::new),
            compaction_seal_line_overflow: false,
            compaction_seal_endpoint_id: capture_compaction_seal
                .then(|| endpoint.endpoint_id.clone()),
            idle_timeout,
            prefetched,
            guard,
            finished: false,
            upstream_eof: false,
        };
        let body_stream = futures_util::stream::unfold(state, move |mut st| async move {
            if st.finished {
                // A protocol terminal may have been observed in the same
                // chunk that was returned to the client.  In that case the
                // next poll reaches this fast path instead of the EOF arm;
                // finalize bounded response metadata here as an idempotent
                // safety net so Live/Video bindings (and client secrets) are
                // not lost.
                st.finalize_response_metadata();
                if !st.upstream_eof {
                    st.upstream_eof = true;
                    let upstream =
                        std::mem::replace(&mut st.upstream, futures_util::stream::empty().boxed());
                    spawn_bounded_upstream_drain(upstream);
                }
                return None;
            }
            loop {
                let next = read_next(&mut st).await;
                match next {
                    Ok(Some(chunk)) => {
                        st.guard.record_stream_chunk(chunk.len());
                        if let Some(secret_body) = &mut st.realtime_secret_body {
                            const MAX_SECRET_RESPONSE_BYTES: usize = 64 * 1024;
                            let remaining =
                                MAX_SECRET_RESPONSE_BYTES.saturating_sub(secret_body.len());
                            if remaining > 0 {
                                secret_body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                            }
                        }
                        if let Some(video_body) = &mut st.video_session_body {
                            const MAX_VIDEO_RESPONSE_BYTES: usize = 64 * 1024;
                            let remaining =
                                MAX_VIDEO_RESPONSE_BYTES.saturating_sub(video_body.len());
                            if remaining > 0 {
                                video_body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                            }
                        }
                        if let Some(live_body) = &mut st.live_session_body {
                            const MAX_LIVE_RESPONSE_BYTES: usize = 64 * 1024;
                            let remaining = MAX_LIVE_RESPONSE_BYTES.saturating_sub(live_body.len());
                            if remaining > 0 {
                                live_body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                            }
                        }
                        // Register stateful resource bindings at first
                        // observation rather than waiting for EOF.  A client
                        // may disconnect immediately after receiving the
                        // creation object; the binding must still be usable
                        // for its subsequent lookup/sideband request.
                        st.observe_resource_metadata();
                        if let Some(attempt_id) = st.guard.capture_attempt_id() {
                            st.guard.engine.capture_upstream_chunk(
                                st.guard.request_id(),
                                attempt_id,
                                &chunk,
                                st.guard.started.elapsed().as_millis() as i64,
                            );
                        }
                        let transformed = st.bridge.is_some() || st.client_bridge.is_some();
                        let decoded_output =
                            super::performance::measure("response_observe", chunk.len(), || {
                                st.decode_observation(Some(&chunk))
                            });
                        if let Some(error) = st.bridge_observation_error() {
                            return Some((Err(error), st));
                        }
                        let out = if transformed {
                            Bytes::from(decoded_output)
                        } else {
                            chunk
                        };
                        let terminal = if !st.compressed && st.observation_issue.is_none() {
                            st.deferred_terminal.take()
                        } else {
                            None
                        };
                        if let Some(terminal) = terminal {
                            // 协议终止事件已经包含在本次返回给客户端的字节中。先完成
                            // 记账，再让下一次 poll 结束 body；客户端此时释放流不再是 499。
                            st.finished = true;
                            st.guard.record_stream_terminal(&terminal);
                            st.guard.complete_from_protocol_terminal(terminal);
                            // `finished` is set before the chunk is yielded,
                            // so the next poll would otherwise skip the EOF
                            // finalizer.  Register IDs immediately while the
                            // complete terminal chunk is still available.
                            st.finalize_response_metadata();
                        }
                        if !out.is_empty() {
                            st.guard.engine.capture_client_chunk(
                                st.guard.request_id(),
                                &out,
                                st.guard.started.elapsed().as_millis() as i64,
                            );
                        }
                        if out.is_empty() {
                            continue;
                        }
                        // A converted terminal may be held while an earlier
                        // decoded block from this same wire chunk is yielded.
                        if !transformed {
                            st.delivered_terminal = st.observed_client_terminal();
                        }
                        return Some((Ok(out), st));
                    }
                    Ok(None) => {
                        st.finished = true;
                        let mut decoded_tail = st.decode_observation(None);
                        if let Some(error) = st.bridge_observation_error() {
                            return Some((Err(error), st));
                        }
                        decoded_tail.extend(std::mem::take(&mut st.held_bridge_output));
                        st.finalize_response_metadata();
                        if let Some(tracker) = &mut st.upstream_summary_tracker {
                            let _ = tracker.finish();
                            st.guard.record_response_summary(tracker);
                        }
                        // EOF is a transport boundary; finalize the protocol before
                        // committing conversation state from this attempt.
                        let mut tail = if st.observation_issue.is_none() {
                            st.bridge.as_mut().map(|b| b.finish()).unwrap_or_default()
                        } else {
                            Vec::new()
                        };
                        if st.observation_issue.is_none()
                            && let Some(session) = st.guard.meta.session_id.clone()
                            && st.bridge.as_ref().is_some_and(|bridge| {
                                matches!(bridge.terminal(), bridge::BridgeTerminal::Completed)
                            })
                            && let Some(parts) =
                                st.bridge.as_ref().and_then(|bridge| bridge.replay_parts())
                            && let Some(endpoint) = st.guard.upstream_endpoint()
                        {
                            st.guard.engine.record_gemini_replay(
                                &endpoint.endpoint_id,
                                &endpoint.upstream_model,
                                &session,
                                parts,
                            );
                        }
                        if st.observation_issue.is_none()
                            && let Some(client) = &mut st.client_bridge
                        {
                            let mut client_tail = client.feed(&tail);
                            client_tail.extend(client.finish());
                            tail = client_tail;
                        }
                        st.observe_client_bytes(&tail);
                        let terminal = st.deferred_terminal.take().or_else(|| {
                            st.terminal_tracker
                                .as_mut()
                                .and_then(SseTerminalTracker::finish)
                        });
                        decoded_tail.extend_from_slice(&tail);
                        tail = decoded_tail;
                        if let Some(tracker) = &st.terminal_tracker {
                            st.guard.set_tool_calls(tracker.tool_calls());
                        }
                        if let Some(issue) = st.observation_issue.filter(|_| {
                            st.strict_terminal || st.bridge.is_some() || st.client_bridge.is_some()
                        }) {
                            st.mark_observation_incomplete();
                            st.guard.complete_from_stream(Some(
                                StreamReadError::ObservationFailed(issue.token()),
                            ));
                        } else if let Some(terminal) = terminal {
                            st.guard.record_stream_terminal(&terminal);
                            st.guard.complete_from_protocol_terminal(terminal);
                        } else if st.strict_terminal
                            && (st.observe_sse
                                || !st
                                    .terminal_tracker
                                    .as_ref()
                                    .is_some_and(SseTerminalTracker::json_observation_incomplete))
                        {
                            st.guard
                                .complete_from_stream(Some(StreamReadError::MissingTerminal));
                        } else {
                            // 非流式大正文仅耗尽观察容量；完整 EOF 不伪装成协议终止，
                            // 也不能被标记为传输截断。cache evidence 保留 truncated。
                            st.guard.complete_from_stream(None);
                        }
                        if !tail.is_empty() {
                            st.guard.engine.capture_client_chunk(
                                st.guard.request_id(),
                                &tail,
                                st.guard.started.elapsed().as_millis() as i64,
                            );
                        }
                        if tail.is_empty() {
                            return None;
                        }
                        return Some((Ok(Bytes::from(tail)), st));
                    }
                    Err(e) => {
                        st.finished = true;
                        st.mark_observation_incomplete();
                        // If a provider closed after sending a complete JSON
                        // object but before a protocol terminal/EOF, the
                        // bounded parsers can still recover a resource ID.
                        // They are deliberately idempotent and only accept a
                        // validated ID, so attempting finalization here is
                        // safe and avoids losing a binding on a late stream
                        // error.
                        st.finalize_response_metadata();
                        let display = e.to_string();
                        st.guard.complete_from_stream(Some(e));
                        return Some((Err(std::io::Error::other(display)), st));
                    }
                }
            }
        });

        let mut builder = Response::builder();
        builder = builder.header("x-sumpter-request-id", &request_id);
        if client_json || (bridging && !client_stream) {
            // 任一方向的非流式协议桥都必须返回单个 JSON 对象。
            builder = builder
                .status(StatusCode::OK)
                .header("content-type", "application/json");
            for (name, value) in &response.headers {
                if crate::http_headers::is_bridged_passthrough_response_header(name)
                    && let (Ok(n), Ok(v)) = (
                        HeaderName::from_bytes(name.as_bytes()),
                        HeaderValue::from_str(value),
                    )
                {
                    builder = builder.header(n, v);
                }
            }
        } else if bridging || client_streaming {
            builder = builder
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream; charset=utf-8")
                .header("cache-control", "no-cache");
            for (name, value) in &response.headers {
                if crate::http_headers::is_bridged_passthrough_response_header(name)
                    && let (Ok(n), Ok(v)) = (
                        HeaderName::from_bytes(name.as_bytes()),
                        HeaderValue::from_str(value),
                    )
                {
                    builder = builder.header(n, v);
                }
            }
        } else {
            builder =
                builder.status(StatusCode::from_u16(response.status).unwrap_or(StatusCode::OK));
            let connection_fields = connection_fields(&response.headers);
            for (name, value) in &response.headers {
                if connection_fields.contains(&name.to_ascii_lowercase())
                    || is_hop_by_hop(name)
                    || crate::http_headers::is_forbidden_response_header(name)
                    || name.eq_ignore_ascii_case("content-length")
                    || name.eq_ignore_ascii_case("x-sumpter-request-id")
                    || name.eq_ignore_ascii_case("retry-after")
                    || name.eq_ignore_ascii_case("retry-after-ms")
                {
                    continue;
                }
                let rewritten_upload_url = if endpoint.protocol == ProviderProtocol::Gemini
                    && name.eq_ignore_ascii_case("x-goog-upload-url")
                {
                    super::context::current_request_context()
                        .and_then(|context| context.public_origin)
                        .and_then(|origin| {
                            crate::request_build::gemini_upload_handoff_url(
                                &origin,
                                &endpoint.base_url,
                                value,
                            )
                        })
                } else {
                    None
                };
                let value = rewritten_upload_url.as_ref().unwrap_or(value);
                if let (Ok(n), Ok(v)) = (
                    HeaderName::from_bytes(name.as_bytes()),
                    HeaderValue::from_str(value),
                ) {
                    builder = builder.header(n, v);
                }
            }
            if config.retry.pass_through_retry_delay
                && let Some(seconds) = response_retry_after.filter(|s| s.is_finite() && *s > 0.0)
            {
                let capped = seconds.min(
                    config
                        .request_policy
                        .effective_client_retry_after_cap(super::dispatch::MAX_RETRY_AFTER_SECS),
                );
                builder = builder.header("retry-after", (capped.ceil() as u64).to_string());
            }
        }
        builder
            .body(Body::from_stream(body_stream))
            .unwrap_or_else(|_| {
                error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &[("error", "stream_failed")],
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    #[tokio::test]
    async fn bounded_upstream_drain_finishes_trailing_eof_and_times_out_stalled_streams() {
        // 1. 尾部仍有延迟帧/EOF 时，后台排空将其消费完毕以允许 Keep-Alive 归还连接。
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<Bytes, TransportError>>();
        let trailing_stream =
            stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|v| (v, rx)) }).boxed();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = tx.send(Ok(Bytes::from_static(b"\n")));
            drop(tx);
            let _ = done_tx.send(());
        });
        spawn_bounded_upstream_drain(trailing_stream);
        tokio::time::timeout(Duration::from_secs(1), done_rx)
            .await
            .unwrap()
            .unwrap();

        // 2. 卡住的上游流在超时上限（250ms）附近被丢弃，不会永久泄漏后台任务。
        struct DropSignal(Arc<AtomicBool>);
        impl Drop for DropSignal {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let signal = DropSignal(dropped.clone());
        let stalled = stream::once(async move {
            let _keep = signal;
            std::future::pending::<Result<Bytes, TransportError>>().await
        })
        .boxed();
        spawn_bounded_upstream_drain(stalled);
        let waited = tokio::time::timeout(Duration::from_secs(1), async {
            while !dropped.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await;
        assert!(
            waited.is_ok(),
            "stalled upstream must be dropped within drain timeout"
        );
    }
}
