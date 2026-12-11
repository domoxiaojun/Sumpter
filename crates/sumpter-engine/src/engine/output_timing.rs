//! Observe incremental output before any retry buffer or protocol bridge.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use futures_util::{StreamExt, stream};
use serde::Serialize;
use sumpter_core::stream_terminal::{SseDialect, SseTerminalTracker};

use super::response_decode::ResponseDecoder;
use crate::outbound::UpstreamResponse;

const LIVE_BUCKET_MS: i64 = 200;
const LIVE_BUCKET_COUNT: usize = 15;
const LIVE_WINDOW_MS: i64 = LIVE_BUCKET_MS * LIVE_BUCKET_COUNT as i64;
const LIVE_STALL_THRESHOLD_MS: i64 = 2_500;

pub(super) type ObservedOutputTiming = Arc<Mutex<OutputWindow>>;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveStreamTelemetry {
    #[serde(rename = "requestID")]
    pub request_id: String,
    pub stage: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens_per_second: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cumulative_tokens_per_second: Option<f64>,
    pub output_tokens: u64,
    pub is_estimated: bool,
    #[serde(rename = "stalledMS", skip_serializing_if = "Option::is_none")]
    pub stalled_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveTelemetryFrame {
    pub active_streams: usize,
    pub total_output_tokens_per_second: f64,
    pub streams: Vec<LiveStreamTelemetry>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct FinalOutputTiming {
    pub(super) output_span_ms: Option<i64>,
    pub(super) output_batch_count: Option<u64>,
    pub(super) reasoning_output_observed: Option<bool>,
    pub(super) server_tool_pause_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, Default)]
struct LiveBucket {
    bucket_id: i64,
    tokens: f64,
}

#[derive(Debug, Clone, Copy, Default)]
struct OutputObservation {
    visible_events: u64,
    reasoning_events: u64,
    estimated_tokens: f64,
    observed_usage_tokens: Option<u64>,
    server_tool_in_progress: bool,
    at_ms: i64,
    incomplete: bool,
}

pub(super) struct OutputWindow {
    started: Instant,
    first_ms: Option<i64>,
    last_ms: Option<i64>,
    visible_first_ms: Option<i64>,
    reasoning_first_ms: Option<i64>,
    output_events: u64,
    visible_events: u64,
    reasoning_events: u64,
    output_batches: u64,
    reasoning_batches: u64,
    first_batch_tokens: f64,
    estimated_tokens: f64,
    observed_usage_tokens: Option<u64>,
    estimated_at_last_usage: f64,
    last_bucketed_tokens: f64,
    server_tool_active_since_ms: Option<i64>,
    server_tool_pause_ms: i64,
    live_buckets: [LiveBucket; LIVE_BUCKET_COUNT],
    incomplete: bool,
}

impl Default for OutputWindow {
    fn default() -> Self {
        Self::new(Instant::now())
    }
}

impl OutputWindow {
    fn new(started: Instant) -> Self {
        Self {
            started,
            first_ms: None,
            last_ms: None,
            visible_first_ms: None,
            reasoning_first_ms: None,
            output_events: 0,
            visible_events: 0,
            reasoning_events: 0,
            output_batches: 0,
            reasoning_batches: 0,
            first_batch_tokens: 0.0,
            estimated_tokens: 0.0,
            observed_usage_tokens: None,
            estimated_at_last_usage: 0.0,
            last_bucketed_tokens: 0.0,
            server_tool_active_since_ms: None,
            server_tool_pause_ms: 0,
            live_buckets: [LiveBucket {
                bucket_id: -1,
                tokens: 0.0,
            }; LIVE_BUCKET_COUNT],
            incomplete: false,
        }
    }

    fn live_total_tokens(&self) -> f64 {
        match self.observed_usage_tokens {
            Some(actual) => {
                (actual as f64) + (self.estimated_tokens - self.estimated_at_last_usage).max(0.0)
            }
            None => self.estimated_tokens,
        }
    }

    fn is_live_estimated(&self) -> bool {
        self.observed_usage_tokens.is_none()
            || (self.estimated_tokens - self.estimated_at_last_usage) > 0.5
    }

    fn record_live_tokens(&mut self, at_ms: i64, delta_tokens: f64) {
        if delta_tokens <= 0.0 || !delta_tokens.is_finite() {
            return;
        }
        let bucket_id = at_ms.max(0) / LIVE_BUCKET_MS;
        let slot = &mut self.live_buckets[(bucket_id as usize) % LIVE_BUCKET_COUNT];
        if slot.bucket_id != bucket_id {
            slot.bucket_id = bucket_id;
            slot.tokens = 0.0;
        }
        slot.tokens += delta_tokens;
    }

    fn window_tokens(&self, now_ms: i64) -> f64 {
        let current_bucket = now_ms.max(0) / LIVE_BUCKET_MS;
        let oldest_bucket = current_bucket - (LIVE_BUCKET_COUNT as i64 - 1);
        self.live_buckets
            .iter()
            .filter(|bucket| {
                bucket.bucket_id >= oldest_bucket && bucket.bucket_id <= current_bucket
            })
            .map(|bucket| bucket.tokens)
            .sum()
    }

    fn observe(&mut self, obs: OutputObservation) {
        self.incomplete |= obs.incomplete;
        if let Some(actual) = obs.observed_usage_tokens.filter(|&count| count > 0)
            && self.observed_usage_tokens.is_none_or(|prev| actual > prev)
        {
            self.observed_usage_tokens = Some(actual);
            self.estimated_at_last_usage = obs.estimated_tokens;
        }

        let total_events = obs.visible_events.saturating_add(obs.reasoning_events);
        if total_events > self.output_events {
            if let Some(pause_start) = self.server_tool_active_since_ms.take()
                && !obs.server_tool_in_progress
            {
                self.server_tool_pause_ms = self
                    .server_tool_pause_ms
                    .saturating_add(obs.at_ms.saturating_sub(pause_start).max(0));
            }
            let is_first_batch = self.first_ms.is_none();
            self.first_ms.get_or_insert(obs.at_ms);
            self.last_ms = Some(obs.at_ms);
            self.output_batches = self.output_batches.saturating_add(1);
            if obs.visible_events > self.visible_events {
                self.visible_first_ms.get_or_insert(obs.at_ms);
                self.visible_events = obs.visible_events;
            }
            if obs.reasoning_events > self.reasoning_events {
                self.reasoning_first_ms.get_or_insert(obs.at_ms);
                self.reasoning_batches = self.reasoning_batches.saturating_add(1);
                self.reasoning_events = obs.reasoning_events;
            }
            self.output_events = total_events;
            self.estimated_tokens = obs.estimated_tokens;
            if is_first_batch {
                self.first_batch_tokens = obs.estimated_tokens;
            }
            let live_total = self.live_total_tokens();
            let delta = (live_total - self.last_bucketed_tokens).max(0.0);
            self.record_live_tokens(obs.at_ms, delta);
            self.last_bucketed_tokens = live_total.max(self.last_bucketed_tokens);
        } else if self.first_ms.is_some() {
            // 若在未新增输出帧时收到更高的中间真实用量（如 Gemini usageMetadata），
            // 同步滑窗计数但不延长 last_ms。
            self.estimated_tokens = obs.estimated_tokens.max(self.estimated_tokens);
            let live_total = self.live_total_tokens();
            if live_total > self.last_bucketed_tokens {
                let delta = live_total - self.last_bucketed_tokens;
                self.record_live_tokens(obs.at_ms, delta);
                self.last_bucketed_tokens = live_total;
            }
        }

        if obs.server_tool_in_progress {
            if self.first_ms.is_some() {
                self.server_tool_active_since_ms.get_or_insert(obs.at_ms);
            }
        } else if let Some(pause_start) = self.server_tool_active_since_ms.take() {
            self.server_tool_pause_ms = self
                .server_tool_pause_ms
                .saturating_add(obs.at_ms.saturating_sub(pause_start).max(0));
        }
    }

    fn final_snapshot(&self) -> FinalOutputTiming {
        if self.incomplete {
            return FinalOutputTiming::default();
        }
        let output_batch_count = (self.output_batches > 0).then_some(self.output_batches);
        let raw_span = self
            .last_ms
            .and_then(|last| self.first_ms.and_then(|first| last.checked_sub(first)));
        let pause_ms = raw_span
            .map(|raw| self.server_tool_pause_ms.clamp(0, raw))
            .unwrap_or(0);
        let active_span = raw_span.map(|raw| raw.saturating_sub(pause_ms));
        // Conservative measurement resolution, not a maximum TPS cap. Many
        // output events received in one batch still have a zero-length span,
        // and a 2-batch burst where >85% arrives in the first chunk is also unmeasurable.
        let output_span_ms = active_span.filter(|&ms| {
            self.output_batches >= 2
                && ms >= 100
                && !(self.output_batches == 2
                    && ms < 250
                    && self.estimated_tokens > 0.0
                    && (self.first_batch_tokens / self.estimated_tokens) > 0.85)
        });
        let reasoning_output_observed = output_span_ms.map(|_| {
            self.reasoning_batches >= 2
                || (self.reasoning_events > 0
                    && self.visible_first_ms.is_some_and(|visible_first| {
                        self.reasoning_first_ms.is_some_and(|reasoning_first| {
                            visible_first.saturating_sub(reasoning_first) >= 100
                        })
                    }))
        });
        FinalOutputTiming {
            output_span_ms,
            output_batch_count,
            reasoning_output_observed,
            server_tool_pause_ms: (output_span_ms.is_some() && pause_ms > 0).then_some(pause_ms),
        }
    }

    fn live_snapshot(&self, request_id: &str, now_ms: i64) -> LiveStreamTelemetry {
        let Some(first_ms) = self.first_ms else {
            return LiveStreamTelemetry {
                request_id: request_id.to_owned(),
                stage: "waiting_first_output",
                output_tokens_per_second: None,
                cumulative_tokens_per_second: None,
                output_tokens: 0,
                is_estimated: true,
                stalled_ms: None,
            };
        };
        let live_total = self.live_total_tokens();
        let output_tokens = live_total.round().max(0.0) as u64;
        let is_estimated = self.is_live_estimated();
        let active_pause = self
            .server_tool_active_since_ms
            .map(|start| now_ms.saturating_sub(start).max(0))
            .unwrap_or(0);
        let active_elapsed = now_ms
            .saturating_sub(first_ms)
            .saturating_sub(self.server_tool_pause_ms.saturating_add(active_pause));
        let cumulative_tokens_per_second = (live_total > 0.0 && active_elapsed >= LIVE_BUCKET_MS)
            .then(|| round_rate(live_total / (active_elapsed as f64 / 1000.0)))
            .flatten();

        if self.server_tool_active_since_ms.is_some() {
            return LiveStreamTelemetry {
                request_id: request_id.to_owned(),
                stage: "server_tool",
                output_tokens_per_second: None,
                cumulative_tokens_per_second,
                output_tokens,
                is_estimated,
                stalled_ms: None,
            };
        }

        let last_ms = self.last_ms.unwrap_or(first_ms);
        let since_last = now_ms.saturating_sub(last_ms).max(0);
        if since_last >= LIVE_STALL_THRESHOLD_MS {
            let win_tokens = self.window_tokens(now_ms);
            let output_tokens_per_second = if since_last >= LIVE_WINDOW_MS || win_tokens <= 0.0 {
                Some(0.0)
            } else {
                round_rate(win_tokens / (LIVE_WINDOW_MS as f64 / 1000.0))
            };
            return LiveStreamTelemetry {
                request_id: request_id.to_owned(),
                stage: "stalled",
                output_tokens_per_second,
                cumulative_tokens_per_second,
                output_tokens,
                is_estimated,
                stalled_ms: Some(since_last),
            };
        }

        let elapsed_from_first = now_ms.saturating_sub(first_ms).max(0);
        let output_tokens_per_second =
            if self.output_batches >= 2 || elapsed_from_first >= LIVE_BUCKET_MS {
                let effective_window_ms = elapsed_from_first.clamp(LIVE_BUCKET_MS, LIVE_WINDOW_MS);
                let win_tokens = self.window_tokens(now_ms);
                if win_tokens > 0.0 {
                    round_rate(win_tokens / (effective_window_ms as f64 / 1000.0))
                } else {
                    None
                }
            } else {
                None
            };
        LiveStreamTelemetry {
            request_id: request_id.to_owned(),
            stage: "streaming",
            output_tokens_per_second,
            cumulative_tokens_per_second,
            output_tokens,
            is_estimated,
            stalled_ms: None,
        }
    }
}

fn round_rate(rate: f64) -> Option<f64> {
    (rate.is_finite() && rate >= 0.0).then_some((rate * 10.0).round() / 10.0)
}

#[cfg(test)]
pub(super) fn span_ms(timing: &ObservedOutputTiming) -> Option<i64> {
    timing.lock().ok()?.final_snapshot().output_span_ms
}

pub(super) fn final_snapshot(timing: &ObservedOutputTiming) -> FinalOutputTiming {
    timing
        .lock()
        .map(|window| window.final_snapshot())
        .unwrap_or_default()
}

pub(super) fn live_snapshot(
    timing: &ObservedOutputTiming,
    request_id: &str,
) -> Option<LiveStreamTelemetry> {
    let window = timing.lock().ok()?;
    let now_ms = window.started.elapsed().as_millis().min(i64::MAX as u128) as i64;
    Some(window.live_snapshot(request_id, now_ms))
}

pub(super) fn mark_incomplete(timing: &ObservedOutputTiming) {
    if let Ok(mut window) = timing.lock() {
        window.incomplete = true;
    }
}

fn should_observe_stream(
    response: &UpstreamResponse,
    dialect: SseDialect,
    expect_sse: bool,
) -> bool {
    if response.status != 200 || dialect == SseDialect::OpenAiImages {
        return false;
    }
    let content_type = response
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .and_then(|(_, value)| value.split(';').next())
        .map(|mime| mime.trim().to_ascii_lowercase());
    match content_type.as_deref() {
        Some("text/event-stream") => true,
        Some(other) => {
            expect_sse
                && !matches!(
                    other,
                    "application/json" | "text/json" | "application/octet-stream"
                )
                && !other.starts_with("image/")
                && !other.starts_with("audio/")
                && !other.starts_with("video/")
        }
        None => expect_sse,
    }
}

pub(super) fn observe(
    response: &mut UpstreamResponse,
    dialect: SseDialect,
    expect_sse: bool,
) -> Option<ObservedOutputTiming> {
    if !should_observe_stream(response, dialect, expect_sse) {
        return None;
    }
    let started = Instant::now();
    let timing = Arc::new(Mutex::new(OutputWindow::new(started)));
    let shared = timing.clone();
    let tracker = SseTerminalTracker::new(dialect);
    let upstream = std::mem::replace(&mut response.stream, stream::empty().boxed());
    let decoder = ResponseDecoder::new(&response.headers);
    response.stream = stream::unfold(
        (upstream, decoder, tracker),
        move |(mut upstream, mut decoder, mut tracker)| {
            let shared = shared.clone();
            async move {
                let item = upstream.next().await;
                let at_ms = started.elapsed().as_millis().min(i64::MAX as u128) as i64;
                match &item {
                    Some(Ok(chunk)) => decoder.feed(chunk, |data| {
                        let _ = tracker.push(data);
                    }),
                    None => {
                        decoder.finish(|data| {
                            let _ = tracker.push(data);
                        });
                        let _ = tracker.finish();
                    }
                    Some(Err(_)) => {}
                }
                if let Ok(mut window) = shared.lock() {
                    window.observe(OutputObservation {
                        visible_events: tracker.visible_output_events(),
                        reasoning_events: tracker.reasoning_output_events(),
                        estimated_tokens: tracker.estimated_output_tokens(),
                        observed_usage_tokens: tracker
                            .usage()
                            .and_then(|usage| usage.output_tokens),
                        server_tool_in_progress: tracker.server_tool_in_progress(),
                        at_ms,
                        incomplete: tracker.observation_truncated()
                            || decoder.issue().is_some()
                            || matches!(item, Some(Err(_))),
                    });
                }
                item.map(|item| (item, (upstream, decoder, tracker)))
            }
        },
    )
    .boxed();
    Some(timing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use std::time::Duration;

    fn obs(events: u64, at_ms: i64, incomplete: bool) -> OutputObservation {
        OutputObservation {
            visible_events: events,
            reasoning_events: 0,
            estimated_tokens: events as f64 * 4.0,
            observed_usage_tokens: None,
            server_tool_in_progress: false,
            at_ms,
            incomplete,
        }
    }

    #[tokio::test]
    async fn gzip_timing_uses_output_arrival_not_delayed_usage_or_trailer() {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut wire_offset = 0;
        let mut chunks = Vec::new();
        for (delay, frame) in [
            (
                0,
                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"one\"}]}}]}\n\n",
            ),
            (
                150,
                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"two\"}]},\"finishReason\":\"STOP\"}]}\n\n",
            ),
            (
                200,
                "data: {\"usageMetadata\":{\"candidatesTokenCount\":2}}\n\n",
            ),
        ] {
            encoder.write_all(frame.as_bytes()).unwrap();
            encoder.flush().unwrap();
            chunks.push((
                delay,
                Bytes::copy_from_slice(&encoder.get_ref()[wire_offset..]),
            ));
            wire_offset = encoder.get_ref().len();
        }
        let wire = encoder.finish().unwrap();
        chunks.push((200, Bytes::copy_from_slice(&wire[wire_offset..])));
        for corrupt in [false, true] {
            let mut case_chunks = chunks.clone();
            let mut expected_wire = wire.clone();
            if corrupt {
                let crc = expected_wire.len() - 8;
                expected_wire[crc] ^= 1;
                let last = &mut case_chunks.last_mut().unwrap().1;
                let mut tail = last.to_vec();
                let crc = tail.len() - 8;
                tail[crc] ^= 1;
                *last = Bytes::from(tail);
            }
            let mut response = UpstreamResponse {
                status: 200,
                headers: vec![
                    ("content-type".into(), "text/event-stream".into()),
                    ("content-encoding".into(), "gzip".into()),
                ],
                stream: stream::iter(case_chunks)
                    .then(|(delay, bytes)| async move {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                        Ok(bytes)
                    })
                    .boxed(),
            };
            let timing = observe(&mut response, SseDialect::Gemini, true).unwrap();
            let mut returned = Vec::new();
            for _ in 0..2 {
                returned.extend_from_slice(&response.stream.next().await.unwrap().unwrap());
            }
            let before_usage = span_ms(&timing).expect("two separated output batches");
            while let Some(item) = response.stream.next().await {
                returned.extend_from_slice(&item.unwrap());
            }
            assert_eq!(returned, expected_wire);
            assert_eq!(
                span_ms(&timing),
                if corrupt { None } else { Some(before_usage) }
            );
        }
    }

    #[tokio::test]
    async fn timing_survives_buffering_and_ignores_delayed_usage() {
        let delta = Bytes::from_static(
            b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
        );
        let terminal = Bytes::from_static(b"data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"output_tokens\":2}}}\n\n");
        let chunks = vec![
            (0, delta.clone()),
            (150, delta.clone()),
            (150, terminal.clone()),
        ];
        let mut response = UpstreamResponse {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            stream: stream::iter(chunks)
                .then(|(delay, bytes)| async move {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    Ok(bytes)
                })
                .boxed(),
        };
        let timing = observe(&mut response, SseDialect::OpenAiResponses, true).unwrap();
        // Collect first, then replay: the downstream drain is instantaneous.
        let buffered = response.stream.collect::<Vec<_>>().await;
        let measured = span_ms(&timing).unwrap();
        assert!(measured >= 100);
        assert_eq!(buffered.len(), 3);
        assert_eq!(buffered[0].as_ref().unwrap(), &delta);
        assert_eq!(buffered[2].as_ref().unwrap(), &terminal);
        let _ = stream::iter(buffered).collect::<Vec<_>>().await;
        assert_eq!(span_ms(&timing), Some(measured));
        let window = timing.lock().unwrap();
        assert_eq!(window.output_events, 2);
    }

    #[test]
    fn only_separated_output_batches_form_a_measurable_window() {
        let mut window = OutputWindow::default();
        window.observe(obs(0, 8000, false)); // headers/heartbeat do not start it
        window.observe(obs(12, 8800, false)); // twelve events delivered together
        window.observe(obs(12, 9000, false)); // usage or EOF must not extend it
        assert_eq!(window.final_snapshot().output_span_ms, None);
        window.observe(obs(13, 8812, false));
        assert_eq!(window.final_snapshot().output_span_ms, None);
        window.observe(obs(14, 8899, false));
        assert_eq!(window.final_snapshot().output_span_ms, None);
        window.observe(obs(15, 8900, false));
        assert_eq!(window.final_snapshot().output_span_ms, Some(100));
        window.observe(obs(16, 9800, false));
        assert_eq!(window.final_snapshot().output_span_ms, Some(1000));
        window.observe(obs(16, 12000, true));
        assert_eq!(window.final_snapshot().output_span_ms, None);
    }

    #[test]
    fn rejects_two_batch_burst_and_deducts_server_tool_pause() {
        let mut burst = OutputWindow::default();
        burst.observe(OutputObservation {
            visible_events: 1,
            estimated_tokens: 180.0,
            at_ms: 1000,
            ..Default::default()
        });
        burst.observe(OutputObservation {
            visible_events: 2,
            estimated_tokens: 195.0,
            at_ms: 1150,
            ..Default::default()
        });
        assert_eq!(burst.final_snapshot().output_span_ms, None);

        let mut with_tool = OutputWindow::default();
        with_tool.observe(OutputObservation {
            visible_events: 1,
            estimated_tokens: 10.0,
            at_ms: 100,
            ..Default::default()
        });
        with_tool.observe(OutputObservation {
            visible_events: 1,
            estimated_tokens: 10.0,
            server_tool_in_progress: true,
            at_ms: 200,
            ..Default::default()
        });
        assert_eq!(with_tool.live_snapshot("req-1", 1000).stage, "server_tool");
        with_tool.observe(OutputObservation {
            visible_events: 2,
            estimated_tokens: 40.0,
            server_tool_in_progress: false,
            at_ms: 5200,
            ..Default::default()
        });
        with_tool.observe(OutputObservation {
            visible_events: 3,
            estimated_tokens: 60.0,
            at_ms: 5400,
            ..Default::default()
        });
        let final_snap = with_tool.final_snapshot();
        assert_eq!(final_snap.output_span_ms, Some(300));
        assert_eq!(final_snap.server_tool_pause_ms, Some(5000));
        assert_eq!(final_snap.output_batch_count, Some(3));
        assert_eq!(final_snap.reasoning_output_observed, Some(false));
    }

    #[test]
    fn live_sliding_window_tracks_streaming_stalled_and_gemini_actual_usage() {
        let mut window = OutputWindow::default();
        assert_eq!(
            window.live_snapshot("req", 50).stage,
            "waiting_first_output"
        );
        window.observe(OutputObservation {
            visible_events: 1,
            estimated_tokens: 20.0,
            observed_usage_tokens: Some(25),
            at_ms: 100,
            ..Default::default()
        });
        window.observe(OutputObservation {
            visible_events: 2,
            estimated_tokens: 40.0,
            observed_usage_tokens: Some(50),
            at_ms: 600,
            ..Default::default()
        });
        let streaming = window.live_snapshot("req", 600);
        assert_eq!(streaming.stage, "streaming");
        assert!(!streaming.is_estimated);
        assert_eq!(streaming.output_tokens, 50);
        assert_eq!(streaming.output_tokens_per_second, Some(100.0));

        let stalled = window.live_snapshot("req", 3200);
        assert_eq!(stalled.stage, "stalled");
        assert_eq!(stalled.stalled_ms, Some(2600));
        let decayed = window.live_snapshot("req", 4000);
        assert_eq!(decayed.output_tokens_per_second, Some(0.0));
    }
}
