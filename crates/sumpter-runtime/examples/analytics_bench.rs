//! Isolated SQLite runtime statistics & trends benchmark.
//!
//! Builds a repeatable 10k / 100k / 1M event SQLite database (with realistic
//! success/failure/retry/cache/pricing/multi-model/multi-session distribution)
//! and benchmarks `trends` (24h) and `analytics` (24h) with optional 20 req/s
//! continuous background event ingestion.
//!
//! Usage:
//!   `cargo run --release -p sumpter-runtime --example analytics_bench -- [total_events] [recent_24h_events] [write_rps] [rounds] [samples_per_round]`
//! Defaults: `100000 10000 20 5 100` (pass `1000000 100000 20 5 100` for full 1M acceptance).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sumpter_core::config::ProviderProtocol;
use sumpter_core::events::{
    ClientKind, KIND_CLIENT, KIND_UPSTREAM, ResponseUsage, RuntimeEvent, RuntimeEventOutcome,
    RuntimeEventPhase, RuntimeFailureKind, RuntimeFailurePhase, RuntimeTransport, StreamTrace,
    unix_to_apple_epoch,
};
use sumpter_core::routing::{RequestPurpose, RouteMode};
use sumpter_runtime::{
    RuntimeCounters, RuntimeFilter, RuntimeModelPriceInput, RuntimePricingUpdate, RuntimeStore,
    TrendGranularity, TrendRequest, analytics, facets, trends,
};

fn make_event_pair(idx: u64, ts_apple: f64) -> (RuntimeEvent, RuntimeEvent, RuntimeCounters) {
    let models = [
        ("claude-sonnet-4-5", ProviderProtocol::Anthropic),
        ("gpt-5", ProviderProtocol::OpenAIResponses),
        ("gemini-2.5-pro", ProviderProtocol::Gemini),
        ("claude-opus-4-5", ProviderProtocol::Anthropic),
    ];
    let clients = [
        ClientKind::ClaudeCode,
        ClientKind::Codex,
        ClientKind::GeminiCli,
        ClientKind::Pi,
    ];
    let endpoints = [("ep-primary", "Primary"), ("ep-backup", "Backup")];
    let (model, protocol) = models[(idx as usize) % models.len()];
    let client_kind = clients[(idx as usize) % clients.len()];
    let (ep_id, ep_name) = endpoints[(idx as usize) % endpoints.len()];
    let succeeded = idx % 20 != 0;
    let failover = idx % 17 == 0;
    let req_id = format!("REQ-{idx:08}");
    let session_id = format!("sess-{:04}", idx % 500);

    let usage = succeeded.then(|| ResponseUsage {
        input_tokens: Some(1_200 + (idx % 400)),
        output_tokens: Some(320 + (idx % 120)),
        cache_read_input_tokens: (idx % 3 != 0).then_some(800),
        cache_creation_input_tokens: (idx % 5 == 0).then_some(200),
        reasoning_tokens: (protocol == ProviderProtocol::OpenAIResponses).then_some(96),
    });

    let mut base = RuntimeEvent {
        inbound_token: None,
        request_kind: None,
        client_attribution: None,
        request_trace: None,
        source_ip: Some("127.0.0.1".into()),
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
        codex_metadata: None,
        client_declared: None,
        grok_metadata: None,
        client_model: Some(model.into()),
        source_format: Some(protocol),
        target_format: Some(protocol),
        route_mode: Some(RouteMode::Native),
        transport: Some(RuntimeTransport::Sse),
        duration_ms: 420 + (idx % 900) as i64,
        effective_model: Some(model.into()),
        endpoint_id: Some(ep_id.into()),
        endpoint_name: Some(ep_name.into()),
        model_group_id: Some("default".into()),
        model_group_name: Some("Default".into()),
        failover,
        feature_rule_id: None,
        failure_detail: (!succeeded).then(|| "upstream_retryable_status".into()),
        failure_kind: (!succeeded).then_some(RuntimeFailureKind::UpstreamHttpStatus),
        failure_phase: (!succeeded).then_some(RuntimeFailurePhase::BeforeResponse),
        id: format!("EVT-U-{idx:08}"),
        kind: KIND_UPSTREAM.into(),
        message: None,
        tool_calls: (idx % 4 == 0).then(|| vec!["bash".into()]),
        outcome: Some(if succeeded {
            RuntimeEventOutcome::Succeeded
        } else {
            RuntimeEventOutcome::Failed
        }),
        phase: Some(RuntimeEventPhase::Completed),
        request_purpose: Some(RequestPurpose::Standard),
        request_id: Some(req_id),
        request_method: Some("POST".into()),
        request_path: Some("/v1/responses".into()),
        route_intent: Some("responses".into()),
        session_id: Some(session_id),
        status_code: if succeeded { 200 } else { 502 },
        sticky_key: None,
        timestamp: ts_apple,
        ttfb_ms: Some(95 + (idx % 120) as i64),
        upstream_duration_ms: Some(400 + (idx % 800) as i64),
        upstream_ttfb_ms: Some(90 + (idx % 110) as i64),
        stream_trace: Some(StreamTrace {
            output_span_ms: Some(300),
            output_batch_count: Some(6),
            reasoning_output_observed: Some(protocol == ProviderProtocol::OpenAIResponses),
            server_tool_pause_ms: None,
            provider_response_duration_ms: None,
            tool_calls_truncated: false,
            cache_read_evidence: None,
            chunk_count: Some(6),
            bytes_received: Some(2048),
            max_chunk_gap_ms: Some(45),
            last_chunk_at_ms: Some(395),
            terminal_event: Some("response.completed".into()),
            usage,
            stop_reason: Some("end_turn".into()),
            websocket_trace: None,
        }),
        timeout_ms: None,
        upstream_host: Some("bench.invalid".into()),
        upstream_model: Some(model.into()),
        upstream_status_code: Some(if succeeded { 200 } else { 502 }),
        upstream_request_id: None,
    };

    let upstream = base.clone();
    base.id = format!("EVT-C-{idx:08}");
    base.kind = KIND_CLIENT.into();
    let total_so_far = (idx + 1) as i64;
    let failures_so_far = ((idx + 1) / 20) as i64;
    let successes_so_far = total_so_far - failures_so_far;
    let counters = RuntimeCounters {
        client_requests: total_so_far,
        client_successes: successes_so_far,
        client_failures: failures_so_far,
        failovers: ((idx + 1) / 17) as i64,
        upstream_attempts: total_so_far,
        upstream_successes: successes_so_far,
        upstream_failures: failures_so_far,
    };
    (upstream, base, counters)
}

fn percentile_ms(sorted_us: &[u64], pct: f64) -> f64 {
    if sorted_us.is_empty() {
        return 0.0;
    }
    let idx = ((sorted_us.len() - 1) as f64 * pct).round() as usize;
    sorted_us[idx.min(sorted_us.len() - 1)] as f64 / 1000.0
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let total_events: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(100_000);
    let recent_24h_events: u64 = args
        .get(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(10_000)
        .min(total_events);
    let write_rps: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(20);
    let rounds: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(5).max(1);
    let samples: usize = args
        .get(5)
        .and_then(|s| s.parse().ok())
        .unwrap_or(100)
        .max(1);

    let db_dir: PathBuf = std::env::var_os("SUMPTER_BENCH_DB_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!("sumpter-analytics-bench-{}", std::process::id()))
        });
    let keep_db = std::env::var_os("SUMPTER_BENCH_KEEP_DB").is_some();
    let _ = std::fs::remove_dir_all(&db_dir);
    std::fs::create_dir_all(&db_dir).unwrap();
    let db_path = db_dir.join("runtime.sqlite3");

    let (store, _) = RuntimeStore::new(&db_path).unwrap();
    let _ = store.set_retention(sumpter_runtime::RuntimeRetentionUpdate {
        expected_revision: 0,
        max_age_days: Some(365),
        storage_limit_bytes: Some(8 * 1024 * 1024 * 1024),
    });
    let _ = store.replace_pricing(RuntimePricingUpdate {
        expected_revision: 0,
        currency: "USD".into(),
        prices: vec![
            RuntimeModelPriceInput {
                endpoint_id: None,
                model_key: "claude-sonnet-4-5".into(),
                effective_from: 0.0,
                effective_to: None,
                input_per_million_micros: Some(3_000_000),
                output_per_million_micros: Some(15_000_000),
                cache_read_per_million_micros: Some(300_000),
                cache_creation_per_million_micros: Some(3_750_000),
                tiers: Vec::new(),
            },
            RuntimeModelPriceInput {
                endpoint_id: None,
                model_key: "gpt-5".into(),
                effective_from: 0.0,
                effective_to: None,
                input_per_million_micros: Some(1_250_000),
                output_per_million_micros: Some(10_000_000),
                cache_read_per_million_micros: Some(125_000),
                cache_creation_per_million_micros: Some(0),
                tiers: Vec::new(),
            },
        ],
    });

    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let now_apple = unix_to_apple_epoch(now_unix);
    let total_pairs = (total_events / 2).max(1);
    let recent_pairs = (recent_24h_events / 2).max(1).min(total_pairs);
    let older_pairs = total_pairs - recent_pairs;

    let seed_started = Instant::now();
    for i in 0..older_pairs {
        let ratio = i as f64 / older_pairs.max(1) as f64;
        let ts = now_apple - 30.0 * 86_400.0 + ratio * (29.0 * 86_400.0);
        let (up, cl, counters) = make_event_pair(i, ts);
        while store.enqueue(up.clone(), counters).is_err() {
            std::thread::sleep(Duration::from_millis(5));
        }
        while store.enqueue(cl.clone(), counters).is_err() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    for j in 0..recent_pairs {
        let idx = older_pairs + j;
        let ratio = j as f64 / recent_pairs.max(1) as f64;
        let ts = now_apple - 86_400.0 + ratio * 86_390.0;
        let (up, cl, counters) = make_event_pair(idx, ts);
        while store.enqueue(up.clone(), counters).is_err() {
            std::thread::sleep(Duration::from_millis(5));
        }
        while store.enqueue(cl.clone(), counters).is_err() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    store.flush().unwrap();
    // Give idle maintenance a brief window to settle initial hourly rollups.
    let settle_deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < settle_deadline {
        if store.summary().storage.rollup_dirty_buckets == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    println!(
        "seeded_events={} recent_24h_events={} dirty_buckets={} seed_ms={:.1}",
        total_pairs * 2,
        recent_pairs * 2,
        store.summary().storage.rollup_dirty_buckets,
        seed_started.elapsed().as_secs_f64() * 1000.0
    );

    let stop_writer = Arc::new(AtomicBool::new(false));
    let written_live = Arc::new(AtomicU64::new(0));
    let store = Arc::new(store);
    let writer_handle = (write_rps > 0).then(|| {
        let stop = stop_writer.clone();
        let store = store.clone();
        let written = written_live.clone();
        let mut next_idx = total_pairs;
        std::thread::spawn(move || {
            let interval = Duration::from_micros((1_000_000 / write_rps.max(1)).max(1));
            while !stop.load(Ordering::Relaxed) {
                let tick = Instant::now();
                let ts = unix_to_apple_epoch(
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_secs_f64(),
                );
                let (up, cl, counters) = make_event_pair(next_idx, ts);
                next_idx += 1;
                if store.enqueue(up, counters).is_ok() && store.enqueue(cl, counters).is_ok() {
                    written.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(rem) = interval.checked_sub(tick.elapsed()) {
                    std::thread::sleep(rem);
                }
            }
        })
    });

    let filter = RuntimeFilter::default();
    let trend_req = || {
        let now_a = unix_to_apple_epoch(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs_f64(),
        );
        TrendRequest {
            from: now_a - 86_400.0,
            to: now_a,
            granularity: TrendGranularity::Hour,
            snapshot_seq: None,
            snapshot_change_seq: None,
            history_generation: None,
            filter: filter.clone(),
        }
    };

    // Cold query measurement before warmup
    let t0 = Instant::now();
    let _ = trends(&db_path, &trend_req()).unwrap();
    let cold_trends_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let t1 = Instant::now();
    let _ = analytics(&db_path, "24h", &filter).unwrap();
    let cold_analytics_ms = t1.elapsed().as_secs_f64() * 1000.0;
    println!("cold_trends_24h_ms={cold_trends_ms:.3} cold_analytics_24h_ms={cold_analytics_ms:.3}");

    // Warmup
    for _ in 0..5 {
        let _ = trends(&db_path, &trend_req()).unwrap();
        let _ = analytics(&db_path, "24h", &filter).unwrap();
        let _ = facets(&db_path, &filter).unwrap();
    }

    let mut all_trends_us = Vec::with_capacity(rounds * samples);
    let mut all_analytics_us = Vec::with_capacity(rounds * samples);
    for round in 0..rounds {
        let mut r_trends = Vec::with_capacity(samples);
        let mut r_analytics = Vec::with_capacity(samples);
        for _ in 0..samples {
            let s0 = Instant::now();
            let tr = trends(&db_path, &trend_req()).unwrap();
            std::hint::black_box(tr.totals.client_requests);
            r_trends.push(s0.elapsed().as_micros() as u64);

            let s1 = Instant::now();
            let an = analytics(&db_path, "24h", &filter).unwrap();
            std::hint::black_box(an.client_requests);
            r_analytics.push(s1.elapsed().as_micros() as u64);
        }
        r_trends.sort_unstable();
        r_analytics.sort_unstable();
        println!(
            "round={} trends_p50_ms={:.3} trends_p95_ms={:.3} trends_p99_ms={:.3} analytics_p50_ms={:.3} analytics_p95_ms={:.3} analytics_p99_ms={:.3}",
            round + 1,
            percentile_ms(&r_trends, 0.50),
            percentile_ms(&r_trends, 0.95),
            percentile_ms(&r_trends, 0.99),
            percentile_ms(&r_analytics, 0.50),
            percentile_ms(&r_analytics, 0.95),
            percentile_ms(&r_analytics, 0.99),
        );
        all_trends_us.extend_from_slice(&r_trends);
        all_analytics_us.extend_from_slice(&r_analytics);
    }

    stop_writer.store(true, Ordering::Relaxed);
    if let Some(handle) = writer_handle {
        let _ = handle.join();
    }

    all_trends_us.sort_unstable();
    all_analytics_us.sort_unstable();
    println!(
        "summary total_events={} recent_24h_events={} write_rps={} live_requests_written={} trends_p50_ms={:.3} trends_p95_ms={:.3} trends_p99_ms={:.3} analytics_p50_ms={:.3} analytics_p95_ms={:.3} analytics_p99_ms={:.3}",
        total_pairs * 2,
        recent_pairs * 2,
        write_rps,
        written_live.load(Ordering::Relaxed),
        percentile_ms(&all_trends_us, 0.50),
        percentile_ms(&all_trends_us, 0.95),
        percentile_ms(&all_trends_us, 0.99),
        percentile_ms(&all_analytics_us, 0.50),
        percentile_ms(&all_analytics_us, 0.95),
        percentile_ms(&all_analytics_us, 0.99),
    );

    if let Ok(store) = Arc::try_unwrap(store) {
        store.shutdown();
    }
    if !keep_db {
        let _ = std::fs::remove_dir_all(&db_dir);
    }
}
