//! Offline, release-mode proxy engine benchmark (in-process & optional loopback E2E).
//!
//! Positional arguments remain backward-compatible:
//!   `source target text_units iterations candidates capture [images]`
//!
//! Optional environment knobs:
//! - `SUMPTER_BENCH_ROUNDS` (default: `1`, plan validation uses `5`)
//! - `SUMPTER_BENCH_WARMUP` (default: `16`)
//! - `SUMPTER_BENCH_CONCURRENCY` (default: `1`)
//! - `SUMPTER_BENCH_CHUNKS` (default: `4`, multi-chunk SSE stream frames)
//! - `SUMPTER_BENCH_UPSTREAM_DELAY_MS` (default: `0`, e.g. `10` for 10 ms fixed upstream wait)
//! - `SUMPTER_BENCH_SQLITE` (`true`/`1` enables isolated `RuntimeStore` persistence)
//! - `SUMPTER_BENCH_STAGES` (enables per-stage debug timing output)

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::stream;
use serde_json::json;
use sumpter_core::config::AppConfig;
use sumpter_core::config_store::ConfigDir;
use sumpter_engine::Engine;
use sumpter_engine::outbound::{
    OutboundRequest, TransportError, UpstreamResponse, UpstreamTransport,
};

struct Sink {
    chunks: usize,
    upstream_delay: Duration,
    upstream_wait_us: AtomicU64,
}

impl Sink {
    fn build_frames(&self, path: &str) -> Vec<Bytes> {
        let n = self.chunks.max(1);
        if path.contains("messages") {
            let mut frames = Vec::with_capacity(n + 2);
            frames.push(Bytes::from_static(
                b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"bench\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"bench\",\"content\":[],\"usage\":{\"input_tokens\":64}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            ));
            for _ in 0..n {
                frames.push(Bytes::from_static(
                    b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok \"}}\n\n",
                ));
            }
            frames.push(Bytes::from_static(
                b"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":64,\"output_tokens\":16}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ));
            frames
        } else if path.contains("chat") {
            let mut frames = Vec::with_capacity(n + 2);
            for _ in 0..n {
                frames.push(Bytes::from_static(
                    b"data: {\"id\":\"bench\",\"object\":\"chat.completion.chunk\",\"model\":\"bench\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok \"},\"finish_reason\":null}]}\n\n",
                ));
            }
            frames.push(Bytes::from_static(
                b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":64,\"completion_tokens\":16}}\n\ndata: [DONE]\n\n",
            ));
            frames
        } else {
            let mut frames = Vec::with_capacity(n + 1);
            for _ in 0..n.saturating_sub(1) {
                frames.push(Bytes::from_static(
                    b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"ok \"}\n\n",
                ));
            }
            frames.push(Bytes::from_static(
                b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"bench\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":64,\"output_tokens\":16,\"total_tokens\":80}}}\n\n",
            ));
            frames
        }
    }
}

#[async_trait::async_trait]
impl UpstreamTransport for Sink {
    async fn send_streaming(
        &self,
        request: OutboundRequest,
        _: Option<Duration>,
    ) -> Result<UpstreamResponse, TransportError> {
        std::hint::black_box(&request.body);
        if !self.upstream_delay.is_zero() {
            let wait_started = Instant::now();
            tokio::time::sleep(self.upstream_delay).await;
            self.upstream_wait_us
                .fetch_add(wait_started.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
        let frames = self.build_frames(&request.path_and_query);
        Ok(UpstreamResponse {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            stream: Box::pin(stream::iter(frames.into_iter().map(Ok))),
        })
    }
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn percentile_us(sorted: &[u64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)] as f64 / 1000.0
}

fn peak_rss_kib() -> u64 {
    #[cfg(unix)]
    {
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("VmHWM:") {
                    return rest
                        .split_whitespace()
                        .next()
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(0);
                }
            }
        }
    }
    0
}

#[tokio::main]
async fn main() {
    if std::env::var_os("SUMPTER_BENCH_STAGES").is_some() {
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(std::io::stderr)
            .without_time()
            .with_ansi(false)
            .init();
    }
    let args: Vec<String> = std::env::args().collect();
    let source = args.get(1).map(String::as_str).unwrap_or("responses");
    let target = args.get(2).map(String::as_str).unwrap_or(source);
    let units: usize = args.get(3).map(|s| s.parse().unwrap()).unwrap_or(1_200);
    let iterations: usize = args.get(4).map(|s| s.parse().unwrap()).unwrap_or(100);
    let candidates: usize = args.get(5).map(|s| s.parse().unwrap()).unwrap_or(1);
    let capture = args.get(6).is_some_and(|s| s == "true");
    let images = args.get(7).is_some_and(|s| s == "images");

    let rounds = env_usize("SUMPTER_BENCH_ROUNDS", 1).max(1);
    let warmup = env_usize("SUMPTER_BENCH_WARMUP", 16);
    let concurrency = env_usize("SUMPTER_BENCH_CONCURRENCY", 1).max(1);
    let chunks = env_usize("SUMPTER_BENCH_CHUNKS", 4).max(1);
    let upstream_delay_ms = env_usize("SUMPTER_BENCH_UPSTREAM_DELAY_MS", 0) as u64;
    let sqlite_enabled = std::env::var("SUMPTER_BENCH_SQLITE")
        .ok()
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "TRUE"));

    let protocol = match target {
        "chat" => "openai",
        "responses" => "openai-responses",
        "anthropic" => "anthropic",
        _ => panic!("unsupported target"),
    };
    let config = json!({
        "schemaVersion": 7,
        "retry": {"maxDeferredRounds": 1, "sessionStickyRetries": 0},
        "endpoints": (0..candidates).map(|i| json!({
            "id": format!("bench-{i}"), "name": "Benchmark", "baseURL": "https://bench.invalid",
            "protocol": protocol, "enabled": true,
            "mappings": [{"clientPattern": "bench", "upstreamModel": "bench"}]
        })).collect::<Vec<_>>()
    });
    let config = AppConfig::from_json(&config.to_string())
        .unwrap()
        .normalized();
    let text = "word ".repeat((units / 32).max(1));
    let messages: Vec<_> = (0..32)
        .map(|i| {
            json!({
                "role": if i % 2 == 0 {"user"} else {"assistant"},
                "content": text
            })
        })
        .collect();
    let (path, mut value) = match source {
        "responses" => (
            "/v1/responses",
            json!({"model": "bench", "stream": true, "input": messages}),
        ),
        "chat" => (
            "/v1/chat/completions",
            json!({"model": "bench", "stream": true, "messages": messages}),
        ),
        "anthropic" => (
            "/v1/messages",
            json!({"model": "bench", "stream": true, "max_tokens": 32, "messages": messages}),
        ),
        _ => panic!("unsupported source"),
    };
    if images {
        let data = "AAAA".repeat(2 * 1024 * 1024);
        let block = if source == "anthropic" {
            json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": data}})
        } else if source == "responses" {
            json!({"type": "input_image", "image_url": format!("data:image/png;base64,{data}")})
        } else {
            json!({"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{data}")}})
        };
        let key = if source == "responses" {
            "input"
        } else {
            "messages"
        };
        value[key][0]["content"] = json!([{"type": "text", "text": text}, block]);
    }
    let body = Bytes::from(serde_json::to_vec(&value).unwrap());
    drop(value);

    let temp_dir = sqlite_enabled.then(|| {
        let root = std::env::temp_dir().join(format!(
            "sumpter-context-bench-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let dir = ConfigDir::new(root);
        dir.ensure_exists().unwrap();
        dir
    });
    let sink = Arc::new(Sink {
        chunks,
        upstream_delay: Duration::from_millis(upstream_delay_ms),
        upstream_wait_us: AtomicU64::new(0),
    });
    let engine = Engine::new(config, temp_dir.clone(), sink.clone());
    engine.set_diagnostic_capture(capture, None);

    for _ in 0..warmup {
        let response = engine
            .handle_request(
                None,
                "POST",
                path,
                vec![("content-type".into(), "application/json".into())],
                body.clone(),
            )
            .await;
        assert_eq!(response.status(), 200);
        let _ = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
    }

    let mut all_samples_us = Vec::with_capacity(rounds * iterations);
    let suite_started = Instant::now();
    for round in 0..rounds {
        sink.upstream_wait_us.store(0, Ordering::Relaxed);
        let round_started = Instant::now();
        let mut round_samples = Vec::with_capacity(iterations);
        if concurrency <= 1 {
            for _ in 0..iterations {
                if capture {
                    engine.clear_diagnostic_capture().unwrap();
                }
                let req_started = Instant::now();
                let response = engine
                    .handle_request(
                        None,
                        "POST",
                        path,
                        vec![("content-type".into(), "application/json".into())],
                        body.clone(),
                    )
                    .await;
                assert_eq!(response.status(), 200);
                let output = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                std::hint::black_box(output);
                round_samples.push(req_started.elapsed().as_micros() as u64);
            }
        } else {
            let sem = Arc::new(tokio::sync::Semaphore::new(concurrency));
            let mut tasks = Vec::with_capacity(iterations);
            for _ in 0..iterations {
                let permit = sem.clone().acquire_owned().await.unwrap();
                let engine = engine.clone();
                let body = body.clone();
                let path = path.to_string();
                tasks.push(tokio::spawn(async move {
                    let _permit = permit;
                    let req_started = Instant::now();
                    let response = engine
                        .handle_request(
                            None,
                            "POST",
                            &path,
                            vec![("content-type".into(), "application/json".into())],
                            body,
                        )
                        .await;
                    assert_eq!(response.status(), 200);
                    let output = axum::body::to_bytes(response.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    std::hint::black_box(output);
                    req_started.elapsed().as_micros() as u64
                }));
            }
            for task in tasks {
                round_samples.push(task.await.unwrap());
            }
        }
        round_samples.sort_unstable();
        let round_ms = round_started.elapsed().as_secs_f64() * 1000.0;
        let rps = iterations as f64 / (round_ms / 1000.0).max(1e-9);
        let avg_upstream_ms =
            (sink.upstream_wait_us.load(Ordering::Relaxed) as f64 / 1000.0) / iterations as f64;
        println!(
            "round={} samples={} p50_ms={:.3} p95_ms={:.3} p99_ms={:.3} upstream_avg_ms={:.3} rps={:.1} elapsed_ms={:.3}",
            round + 1,
            iterations,
            percentile_us(&round_samples, 0.50),
            percentile_us(&round_samples, 0.95),
            percentile_us(&round_samples, 0.99),
            avg_upstream_ms,
            rps,
            round_ms
        );
        all_samples_us.extend_from_slice(&round_samples);
    }

    all_samples_us.sort_unstable();
    let total_ms = suite_started.elapsed().as_secs_f64() * 1000.0;
    let total_reqs = rounds * iterations;
    println!(
        "source={source} target={target} text_units={units} body_bytes={} rounds={rounds} iterations={iterations} concurrency={concurrency} chunks={chunks} sqlite={sqlite_enabled} upstream_delay_ms={upstream_delay_ms} candidates={candidates} capture={capture} images={images} p50_ms={:.3} p95_ms={:.3} p99_ms={:.3} rps={:.1} peak_rss_kib={} elapsed_ms={:.3}",
        body.len(),
        percentile_us(&all_samples_us, 0.50),
        percentile_us(&all_samples_us, 0.95),
        percentile_us(&all_samples_us, 0.99),
        total_reqs as f64 / (total_ms / 1000.0).max(1e-9),
        peak_rss_kib(),
        total_ms
    );

    if let Some(dir) = temp_dir {
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(dir.root);
    }
}
