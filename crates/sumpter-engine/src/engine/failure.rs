//! Failure implementation for the shared engine.

use std::time::Duration;

use sumpter_core::events::{
    RuntimeEvent, RuntimeEventOutcome, RuntimeFailureKind, RuntimeFailurePhase,
};
use sumpter_core::stream_terminal::SseTerminal;

use crate::outbound::TransportError;

const MAX_FAILURE_INSPECT_BYTES: usize = 64 * 1024;
const MAX_FAILURE_INSPECT_CHUNKS: usize = 32;

fn body_looks_like_complete_json(body: &[u8]) -> bool {
    let trimmed = body.trim_ascii_end();
    (trimmed.ends_with(b"}") || trimmed.ends_with(b"]"))
        && serde_json::from_slice::<serde_json::Value>(body).is_ok()
}

/// Inspect a small error prefix, then restore every byte for normal relay.
pub(super) async fn inspect_response_failure(
    response: &mut crate::outbound::UpstreamResponse,
) -> sumpter_core::request_policy::FailureDecision {
    use futures_util::{StreamExt, stream};
    if !matches!(response.status, 401 | 402 | 403 | 429 | 499 | 503) {
        return sumpter_core::request_policy::classify_failure(response.status, &[]);
    }
    let mut decoder = super::response_decode::ResponseDecoder::new(&response.headers);
    if decoder.issue().is_some() {
        return sumpter_core::request_policy::classify_failure(response.status, &[]);
    }
    decoder.set_limit(MAX_FAILURE_INSPECT_BYTES);
    let mut prefix = Vec::new();
    let mut raw_bytes = 0usize;
    let mut body = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while raw_bytes < MAX_FAILURE_INSPECT_BYTES && prefix.len() < MAX_FAILURE_INSPECT_CHUNKS {
        let Ok(Some(chunk)) = tokio::time::timeout_at(deadline, response.stream.next()).await
        else {
            break;
        };
        let mut stop = chunk.is_err();
        if let Ok(bytes) = &chunk {
            raw_bytes = raw_bytes.saturating_add(bytes.len());
            if decoder.is_compressed() {
                decoder.feed(bytes, |decoded| {
                    let remaining = MAX_FAILURE_INSPECT_BYTES.saturating_sub(body.len());
                    if remaining > 0 {
                        body.extend_from_slice(&decoded[..decoded.len().min(remaining)]);
                    }
                });
                stop |= decoder.issue().is_some()
                    || body.len() >= MAX_FAILURE_INSPECT_BYTES
                    || body_looks_like_complete_json(&body);
            } else {
                let remaining = MAX_FAILURE_INSPECT_BYTES.saturating_sub(body.len());
                if remaining > 0 {
                    body.extend_from_slice(&bytes[..bytes.len().min(remaining)]);
                }
                stop |=
                    body.len() >= MAX_FAILURE_INSPECT_BYTES || body_looks_like_complete_json(&body);
            }
        }
        prefix.push(chunk);
        if stop {
            break;
        }
    }
    if decoder.is_compressed()
        && decoder.issue().is_none()
        && body.len() < MAX_FAILURE_INSPECT_BYTES
    {
        decoder.finish(|decoded| {
            let remaining = MAX_FAILURE_INSPECT_BYTES.saturating_sub(body.len());
            if remaining > 0 {
                body.extend_from_slice(&decoded[..decoded.len().min(remaining)]);
            }
        });
    }
    let upstream = std::mem::replace(&mut response.stream, stream::empty().boxed());
    response.stream = stream::iter(prefix).chain(upstream).boxed();
    sumpter_core::request_policy::classify_failure(response.status, &body)
}

#[derive(Debug, thiserror::Error)]
pub(super) enum StreamReadError {
    #[error("stream idle timeout")]
    IdleTimeout(Duration),
    #[error("{0}")]
    Upstream(TransportError),
    #[error("missing protocol terminal event")]
    MissingTerminal,
    #[error("response observation failed: {0}")]
    ObservationFailed(&'static str),
}

#[derive(Clone)]
pub(super) struct FailureInfo {
    pub(super) kind: RuntimeFailureKind,
    pub(super) phase: RuntimeFailurePhase,
    pub(super) detail: Option<String>,
    pub(super) timeout_ms: Option<i64>,
    pub(super) upstream_status_code: Option<i64>,
    pub(super) upstream_request_id: Option<String>,
    pub(super) retry_after_seconds: Option<f64>,
}

impl FailureInfo {
    pub(super) fn from_transport(error: &TransportError, response_timeout: Option<f64>) -> Self {
        let (kind, detail, timeout_ms) = match error {
            TransportError::Timeout => (
                RuntimeFailureKind::ResponseTimeout,
                Some(
                    "upstream response headers were not received before the effective deadline"
                        .into(),
                ),
                response_timeout.map(timeout_ms),
            ),
            TransportError::UploadStall => (
                RuntimeFailureKind::ConnectionFailed,
                Some("upstream request body upload stalled before receiving a response".into()),
                None,
            ),
            TransportError::ConnectionFailed(detail) => (
                RuntimeFailureKind::ConnectionFailed,
                Some(detail.clone()),
                None,
            ),
            TransportError::InvalidResponse(detail) => (
                RuntimeFailureKind::InvalidResponse,
                Some(detail.clone()),
                None,
            ),
        };
        Self {
            kind,
            phase: RuntimeFailurePhase::BeforeResponse,
            detail,
            timeout_ms,
            upstream_status_code: None,
            upstream_request_id: None,
            retry_after_seconds: None,
        }
    }

    pub(super) fn upstream_http(status: u16, request_id: Option<String>) -> Self {
        Self {
            kind: RuntimeFailureKind::UpstreamHttpStatus,
            phase: RuntimeFailurePhase::ResponseHeaders,
            detail: Some(format!("upstream returned HTTP {status}")),
            timeout_ms: None,
            upstream_status_code: Some(status as i64),
            upstream_request_id: request_id,
            retry_after_seconds: None,
        }
    }

    pub(super) fn endpoints_exhausted() -> Self {
        Self {
            kind: RuntimeFailureKind::EndpointsExhausted,
            phase: RuntimeFailurePhase::BeforeResponse,
            detail: Some("no eligible upstream endpoint produced a response".into()),
            timeout_ms: None,
            upstream_status_code: None,
            upstream_request_id: None,
            retry_after_seconds: None,
        }
    }

    pub(super) fn from_stream(error: &StreamReadError) -> Self {
        match error {
            StreamReadError::IdleTimeout(deadline) => Self {
                kind: RuntimeFailureKind::StreamIdleTimeout,
                phase: RuntimeFailurePhase::ResponseStream,
                detail: Some(
                    "upstream response stream exceeded the configured idle deadline".into(),
                ),
                timeout_ms: Some(deadline.as_millis().min(i64::MAX as u128) as i64),
                upstream_status_code: None,
                upstream_request_id: None,
                retry_after_seconds: None,
            },
            StreamReadError::Upstream(error) => Self {
                kind: RuntimeFailureKind::StreamInterrupted,
                phase: RuntimeFailurePhase::ResponseStream,
                detail: Some(error.to_string()),
                timeout_ms: None,
                upstream_status_code: None,
                upstream_request_id: None,
                retry_after_seconds: None,
            },
            StreamReadError::ObservationFailed(issue) => Self {
                kind: RuntimeFailureKind::ResponseObservationFailed,
                phase: RuntimeFailurePhase::ResponseStream,
                detail: Some((*issue).into()),
                timeout_ms: None,
                upstream_status_code: None,
                upstream_request_id: None,
                retry_after_seconds: None,
            },
            StreamReadError::MissingTerminal => Self {
                kind: RuntimeFailureKind::StreamInterrupted,
                phase: RuntimeFailurePhase::ResponseStream,
                detail: Some(
                    "upstream response stream ended before a protocol terminal event".into(),
                ),
                timeout_ms: None,
                upstream_status_code: None,
                upstream_request_id: None,
                retry_after_seconds: None,
            },
        }
    }

    pub(super) fn from_protocol_terminal(terminal: SseTerminal) -> Option<Self> {
        let (kind, detail) = match terminal {
            SseTerminal::Completed => return None,
            SseTerminal::Incomplete { detail } => {
                (RuntimeFailureKind::UpstreamResponseIncomplete, detail)
            }
            SseTerminal::Failed { detail } => (RuntimeFailureKind::UpstreamResponseFailed, detail),
        };
        Some(Self {
            kind,
            phase: RuntimeFailurePhase::ResponseStream,
            detail: Some(detail),
            timeout_ms: None,
            upstream_status_code: None,
            upstream_request_id: None,
            retry_after_seconds: None,
        })
    }

    pub(super) fn client_disconnected(response_started: bool) -> Self {
        Self {
            kind: RuntimeFailureKind::ClientDisconnected,
            phase: if response_started {
                RuntimeFailurePhase::ResponseStream
            } else {
                RuntimeFailurePhase::BeforeResponse
            },
            detail: Some("HTTP request handler or response body dropped before completion; initiator unknown (connection loss, client timeout/retry, or service cancellation)".into()),
            timeout_ms: None,
            upstream_status_code: None,
            upstream_request_id: None,
            retry_after_seconds: None,
        }
    }

    pub(super) fn response_wait_timeout(seconds: u32) -> Self {
        Self {
            kind: RuntimeFailureKind::ResponseWaitTimeout,
            phase: RuntimeFailurePhase::BeforeResponse,
            detail: Some(
                "proxy response wait deadline expired before committing client response headers"
                    .into(),
            ),
            timeout_ms: Some(i64::from(seconds) * 1000),
            upstream_status_code: None,
            upstream_request_id: None,
            retry_after_seconds: None,
        }
    }

    pub(super) fn no_response_retry_exhausted(cooldown_seconds: u64) -> Self {
        Self {
            kind: RuntimeFailureKind::NoResponseRetryExhausted,
            phase: RuntimeFailurePhase::BeforeResponse,
            detail: Some(format!(
                "Automatic retries stopped after repeated connection failures or timeouts before upstream response headers. Check the upstream gateway or reduce the request context before retrying. The earliest blocked route can be retried after {cooldown_seconds} seconds."
            )),
            timeout_ms: None,
            upstream_status_code: None,
            upstream_request_id: None,
            retry_after_seconds: None,
        }
    }

    pub(super) fn apply_to(&self, event: &mut RuntimeEvent) {
        event.outcome = Some(RuntimeEventOutcome::Failed);
        event.failure_kind = Some(self.kind);
        event.failure_phase = Some(self.phase);
        event.failure_detail = self.detail.clone();
        event.timeout_ms = self.timeout_ms;
        event.upstream_status_code = self.upstream_status_code;
        event.upstream_request_id = self.upstream_request_id.clone();
    }
}

fn timeout_ms(seconds: f64) -> i64 {
    Duration::from_secs_f64(seconds)
        .as_millis()
        .min(i64::MAX as u128) as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_compression::tokio::write::GzipEncoder;
    use bytes::Bytes;
    use futures_util::{StreamExt, stream};
    use sumpter_core::request_policy::FailureClass;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn inspect_response_failure_decodes_gzip_error_and_preserves_wire_bytes() {
        let json = br#"{"error":{"code":"insufficient_quota","details":[{"retryDelay":"5s"}]}}"#;
        let mut encoder = GzipEncoder::new(Vec::new());
        encoder.write_all(json).await.unwrap();
        encoder.shutdown().await.unwrap();
        let gz = encoder.into_inner();
        let split = gz.len() / 2;
        let mut response = crate::outbound::UpstreamResponse {
            status: 403,
            headers: vec![("Content-Encoding".into(), "gzip".into())],
            stream: stream::iter(vec![
                Ok(Bytes::copy_from_slice(&gz[..split])),
                Ok(Bytes::copy_from_slice(&gz[split..])),
            ])
            .boxed(),
        };

        let decision = inspect_response_failure(&mut response).await;
        assert_eq!(decision.class, FailureClass::QuotaExhausted);
        assert!(!decision.retry_same);
        assert_eq!(decision.retry_after_seconds, Some(5.0));

        let mut replayed = Vec::new();
        while let Some(chunk) = response.stream.next().await {
            replayed.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(replayed, gz);
    }
}
