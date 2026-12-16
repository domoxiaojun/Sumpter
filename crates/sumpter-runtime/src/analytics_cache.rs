//! Opt-in bounded analytics & trends query cache + refcounted singleflight.
//!
//! Configuration (environment variables):
//! - `SUMPTER_ANALYTICS_CACHE_TTL_SECONDS`:
//!   - Unset or `0`: real-time mode (default). Cache hits are disabled; exact
//!     queries execute directly, while identical concurrent rolling queries are
//!     still safely coalesced via singleflight.
//!   - `1..=30`: short-TTL rolling-window cache enabled (seconds).
//!   - Any invalid or out-of-range value logs a warning once and falls back to
//!     real-time mode (`0`).
//! - `SUMPTER_ANALYTICS_CACHE_MAX_BYTES`:
//!   - Default `33_554_432` (32 MiB), clamped to `1 MiB..=512 MiB`.
//!
//! Safety invariants:
//! - Explicit snapshots (`snapshot_seq` / `snapshot_change_seq` / `history_generation`),
//!   custom absolute `[from, to]` windows (`rolling == false`), exports, and
//!   `refresh=true` bypass both the TTL cache and singleflight.
//! - Cache keys incorporate canonical DB file identity, global mutation epoch,
//!   `reporting_aliases`, query view, range, granularity, and normalized filter
//!   tuples (excluding rolling wall-clock `from`/`to` bounds).
//! - Every administrative mutation (session delete, history cleanup, retention
//!   prune, stats reset/recreate, pricing update/sync, config reload) bumps the
//!   global invalidation epoch so stale cached entries are immediately unreachable.
//! - Singleflight uses refcounted subscribers: one HTTP client disconnecting
//!   does not cancel the shared SQL computation while other subscribers are
//!   still waiting; if *all* subscribers disconnect, the cancellation signal
//!   propagates immediately to `query_executor` to release the blocking slot.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::sync::watch;

use crate::database::{FileIdentity, file_identity};
use crate::runtime_query::{
    AnalyticsSummary, QueryResult, RuntimeFacetSnapshot, RuntimeFilter, RuntimeQueryError,
    TrendSeries,
};

const DEFAULT_MAX_BYTES: usize = 32 * 1024 * 1024;
const MIN_MAX_BYTES: usize = 1024 * 1024;
const MAX_MAX_BYTES: usize = 512 * 1024 * 1024;
const MAX_TTL_SECONDS: u64 = 30;

static MUTATION_EPOCH: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CacheConfig {
    ttl: Option<Duration>,
    max_bytes: usize,
}

fn parse_ttl_seconds(raw: Option<&str>) -> Result<Option<Duration>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "0" {
        return Ok(None);
    }
    match trimmed.parse::<u64>() {
        Ok(secs) if (1..=MAX_TTL_SECONDS).contains(&secs) => Ok(Some(Duration::from_secs(secs))),
        _ => Err(trimmed.to_owned()),
    }
}

fn cache_config() -> CacheConfig {
    static CONFIG: OnceLock<CacheConfig> = OnceLock::new();
    *CONFIG.get_or_init(|| {
        let env_ttl = std::env::var("SUMPTER_ANALYTICS_CACHE_TTL_SECONDS").ok();
        let ttl = match parse_ttl_seconds(env_ttl.as_deref()) {
            Ok(ttl) => ttl,
            Err(invalid) => {
                eprintln!(
                    "sumpter-runtime warning: invalid SUMPTER_ANALYTICS_CACHE_TTL_SECONDS={invalid:?} (expected 0..={MAX_TTL_SECONDS}); falling back to real-time mode"
                );
                None
            }
        };
        let max_bytes = std::env::var("SUMPTER_ANALYTICS_CACHE_MAX_BYTES")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map(|bytes| bytes.clamp(MIN_MAX_BYTES, MAX_MAX_BYTES))
            .unwrap_or(DEFAULT_MAX_BYTES);
        CacheConfig { ttl, max_bytes }
    })
}

/// Immediately invalidate all cached rolling analytics/trends/facets entries.
pub fn invalidate_all() {
    MUTATION_EPOCH.fetch_add(1, Ordering::AcqRel);
    if let Ok(mut store) = lru_store().lock() {
        store.clear();
    }
}

pub fn current_mutation_epoch() -> u64 {
    MUTATION_EPOCH.load(Ordering::Acquire)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RollingCacheKey {
    db_identity: Option<FileIdentity>,
    db_path: String,
    mutation_epoch: u64,
    domain: &'static str,
    fingerprint: [u8; 32],
}

impl RollingCacheKey {
    pub fn new(
        path: &Path,
        domain: &'static str,
        range: &str,
        granularity: &str,
        diagnostics_only: bool,
        filter: &RuntimeFilter,
    ) -> Self {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let db_identity = file_identity(&canonical);
        let mut hasher = Sha256::new();
        let mut push = |s: &str| {
            hasher.update((s.len() as u64).to_be_bytes());
            hasher.update(s.as_bytes());
        };
        push(domain);
        push(range);
        push(granularity);
        push(if diagnostics_only { "diag:1" } else { "diag:0" });
        for (product, target_client) in &filter.reporting_aliases {
            push("alias");
            push(product);
            push(target_client);
        }
        for (label, opt) in [
            ("kind", filter.kind.as_deref()),
            ("outcome", filter.outcome.as_deref()),
            ("client_kind", filter.client_kind.as_deref()),
            ("request_kind", filter.request_kind.as_deref()),
            ("inbound_token_id", filter.inbound_token_id.as_deref()),
            ("client_variant", filter.client_variant.as_deref()),
            ("agent_role", filter.agent_role.as_deref()),
            ("agent_name", filter.agent_name.as_deref()),
            ("parent_thread_id", filter.parent_thread_id.as_deref()),
            ("parent_turn_id", filter.parent_turn_id.as_deref()),
            ("root_turn_id", filter.root_turn_id.as_deref()),
            ("request_purpose", filter.request_purpose.as_deref()),
            ("request_id", filter.request_id.as_deref()),
            ("endpoint_id", filter.endpoint_id.as_deref()),
            ("model", filter.model.as_deref()),
            ("project_id", filter.project_id.as_deref()),
            ("project_name", filter.project_name.as_deref()),
            ("session_id", filter.session_id.as_deref()),
            ("failure_kind", filter.failure_kind.as_deref()),
            ("failure_phase", filter.failure_phase.as_deref()),
        ] {
            push(label);
            match opt.map(str::trim).filter(|s| !s.is_empty()) {
                Some(v) => {
                    push("1");
                    push(v);
                }
                None => push("0"),
            }
        }
        // For "today", callers may pass a timezone-aligned midnight `from`; keep
        // integer-second calendar-day alignment in the key so distinct local
        // timezones never collide while rolling `now` (`to`) still coalesces.
        if range == "today"
            && let Some(from) = filter.from.filter(|v| v.is_finite())
        {
            push("today_from");
            push(&((from.floor() as i64).to_string()));
        }
        Self {
            db_identity,
            db_path: canonical.to_string_lossy().into_owned(),
            mutation_epoch: current_mutation_epoch(),
            domain,
            fingerprint: hasher.finalize().into(),
        }
    }
}

#[derive(Clone)]
enum CachedPayload {
    Analytics(Arc<AnalyticsSummary>),
    Trends(Arc<TrendSeries>),
    Facets(Arc<RuntimeFacetSnapshot>),
}

struct LruEntry {
    key: RollingCacheKey,
    payload: CachedPayload,
    approx_bytes: usize,
    expires_at: Instant,
}

#[derive(Default)]
struct ByteBoundedLru {
    entries: VecDeque<LruEntry>,
    total_bytes: usize,
}

impl ByteBoundedLru {
    fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    fn get(&mut self, key: &RollingCacheKey, now: Instant) -> Option<CachedPayload> {
        self.entries.retain(|entry| {
            if entry.expires_at <= now {
                self.total_bytes = self.total_bytes.saturating_sub(entry.approx_bytes);
                false
            } else {
                true
            }
        });
        let pos = self.entries.iter().position(|entry| &entry.key == key)?;
        let entry = self.entries.remove(pos).expect("valid index");
        let payload = entry.payload.clone();
        self.entries.push_back(entry);
        Some(payload)
    }

    fn insert(
        &mut self,
        key: RollingCacheKey,
        payload: CachedPayload,
        approx_bytes: usize,
        ttl: Duration,
        max_bytes: usize,
    ) {
        if approx_bytes > max_bytes {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|entry| entry.key == key)
            && let Some(old) = self.entries.remove(pos)
        {
            self.total_bytes = self.total_bytes.saturating_sub(old.approx_bytes);
        }
        while self.total_bytes.saturating_add(approx_bytes) > max_bytes {
            let Some(evicted) = self.entries.pop_front() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(evicted.approx_bytes);
        }
        self.total_bytes = self.total_bytes.saturating_add(approx_bytes);
        self.entries.push_back(LruEntry {
            key,
            payload,
            approx_bytes,
            expires_at: Instant::now() + ttl,
        });
    }
}

fn lru_store() -> &'static Mutex<ByteBoundedLru> {
    static STORE: OnceLock<Mutex<ByteBoundedLru>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(ByteBoundedLru::default()))
}

#[derive(Clone)]
enum SharedError {
    InvalidInput(String),
    SnapshotExpired {
        requested: i64,
        current: i64,
    },
    SnapshotTrimmed {
        snapshot_seq: i64,
        retained_from_seq: i64,
    },
    NotFound(String),
    ProjectionNotReady {
        backfill_cursor: i64,
    },
    CorruptPayload {
        event_id: String,
        detail: String,
    },
    Output(String),
}

impl SharedError {
    fn from_query_error(err: RuntimeQueryError) -> Self {
        match err {
            RuntimeQueryError::InvalidInput(m) => Self::InvalidInput(m),
            RuntimeQueryError::SnapshotExpired { requested, current } => {
                Self::SnapshotExpired { requested, current }
            }
            RuntimeQueryError::SnapshotTrimmed {
                snapshot_seq,
                retained_from_seq,
            } => Self::SnapshotTrimmed {
                snapshot_seq,
                retained_from_seq,
            },
            RuntimeQueryError::NotFound(m) => Self::NotFound(m),
            RuntimeQueryError::ProjectionNotReady { backfill_cursor } => {
                Self::ProjectionNotReady { backfill_cursor }
            }
            RuntimeQueryError::CorruptPayload { event_id, detail } => {
                Self::CorruptPayload { event_id, detail }
            }
            RuntimeQueryError::Output(m) => Self::Output(m),
            RuntimeQueryError::Sql(e) => Self::Output(e.to_string()),
        }
    }

    fn into_query_error(self) -> RuntimeQueryError {
        match self {
            Self::InvalidInput(m) => RuntimeQueryError::InvalidInput(m),
            Self::SnapshotExpired { requested, current } => {
                RuntimeQueryError::SnapshotExpired { requested, current }
            }
            Self::SnapshotTrimmed {
                snapshot_seq,
                retained_from_seq,
            } => RuntimeQueryError::SnapshotTrimmed {
                snapshot_seq,
                retained_from_seq,
            },
            Self::NotFound(m) => RuntimeQueryError::NotFound(m),
            Self::ProjectionNotReady { backfill_cursor } => {
                RuntimeQueryError::ProjectionNotReady { backfill_cursor }
            }
            Self::CorruptPayload { event_id, detail } => {
                RuntimeQueryError::CorruptPayload { event_id, detail }
            }
            Self::Output(m) => RuntimeQueryError::Output(m),
        }
    }
}

type FlightOutcome = Option<Result<CachedPayload, SharedError>>;

struct FlightState {
    subscribers: AtomicUsize,
    cancel_tx: watch::Sender<bool>,
    result_rx: watch::Receiver<FlightOutcome>,
}

struct SubscriberGuard {
    key: RollingCacheKey,
    flight: Arc<FlightState>,
    completed: bool,
}

impl Drop for SubscriberGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        if self.flight.subscribers.fetch_sub(1, Ordering::AcqRel) == 1 {
            let _ = self.flight.cancel_tx.send(true);
            if let Ok(mut map) = inflight_map().lock()
                && map
                    .get(&self.key)
                    .is_some_and(|cur| Arc::ptr_eq(cur, &self.flight))
            {
                map.remove(&self.key);
            }
        }
    }
}

fn inflight_map() -> &'static Mutex<HashMap<RollingCacheKey, Arc<FlightState>>> {
    static INFLIGHT: OnceLock<Mutex<HashMap<RollingCacheKey, Arc<FlightState>>>> = OnceLock::new();
    INFLIGHT.get_or_init(|| Mutex::new(HashMap::new()))
}

async fn run_coalesced(
    key: RollingCacheKey,
    cfg: CacheConfig,
    compute: impl FnOnce() -> Result<(CachedPayload, usize), RuntimeQueryError> + Send + 'static,
) -> Result<CachedPayload, RuntimeQueryError> {
    if cfg.ttl.is_some()
        && let Ok(mut store) = lru_store().lock()
        && let Some(hit) = store.get(&key, Instant::now())
    {
        return Ok(hit);
    }

    let (flight, leader_work) = {
        let mut map = inflight_map().lock().unwrap();
        if let Some(existing) = map.get(&key) {
            existing.subscribers.fetch_add(1, Ordering::AcqRel);
            (existing.clone(), None)
        } else {
            let (cancel_tx, cancel_rx) = watch::channel(false);
            let (result_tx, result_rx) = watch::channel::<FlightOutcome>(None);
            let state = Arc::new(FlightState {
                subscribers: AtomicUsize::new(1),
                cancel_tx,
                result_rx,
            });
            map.insert(key.clone(), state.clone());
            (state, Some((cancel_rx, result_tx, compute)))
        }
    };

    let mut guard = SubscriberGuard {
        key: key.clone(),
        flight: flight.clone(),
        completed: false,
    };

    if let Some((cancel_rx, result_tx, work)) = leader_work {
        let bg_key = key.clone();
        let bg_flight = flight.clone();
        tokio::spawn(async move {
            let outcome = crate::query_executor::run_with_cancel(cancel_rx, work).await;
            let mapped: Result<CachedPayload, SharedError> = match outcome {
                Ok(Ok((payload, approx_bytes))) => {
                    if let Some(ttl) = cfg.ttl
                        && bg_key.mutation_epoch == current_mutation_epoch()
                        && let Ok(mut store) = lru_store().lock()
                    {
                        store.insert(
                            bg_key.clone(),
                            payload.clone(),
                            approx_bytes,
                            ttl,
                            cfg.max_bytes,
                        );
                    }
                    Ok(payload)
                }
                Ok(Err(query_err)) => Err(SharedError::from_query_error(query_err)),
                Err(join_err) => Err(SharedError::Output(join_err)),
            };
            if let Ok(mut map) = inflight_map().lock()
                && map
                    .get(&bg_key)
                    .is_some_and(|cur| Arc::ptr_eq(cur, &bg_flight))
            {
                map.remove(&bg_key);
            }
            let _ = result_tx.send(Some(mapped));
        });
    }

    let mut rx = flight.result_rx.clone();
    loop {
        if let Some(done) = rx.borrow_and_update().clone() {
            guard.completed = true;
            return done.map_err(SharedError::into_query_error);
        }
        if rx.changed().await.is_err() {
            guard.completed = true;
            return Err(RuntimeQueryError::Output(
                "analytics singleflight leader dropped unexpectedly".into(),
            ));
        }
    }
}

fn estimate_json_bytes<T: serde::Serialize>(value: &T) -> usize {
    struct CountingWriter(usize);
    impl std::io::Write for CountingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut w = CountingWriter(0);
    let _ = serde_json::to_writer(&mut w, value);
    w.0.saturating_add(256)
}

pub async fn cached_analytics_view(
    path: std::path::PathBuf,
    range: String,
    filter: RuntimeFilter,
    diagnostics_only: bool,
    rolling: bool,
    force_refresh: bool,
) -> QueryResult<AnalyticsSummary> {
    if !rolling || force_refresh {
        return crate::runtime_query::asynchronous::analytics_view(
            path,
            range,
            filter,
            diagnostics_only,
        )
        .await;
    }
    let cfg = cache_config();
    let key = RollingCacheKey::new(&path, "analytics", &range, "", diagnostics_only, &filter);
    let payload = run_coalesced(key, cfg, move || {
        let summary =
            crate::runtime_query::analytics_view(&path, &range, &filter, diagnostics_only)?;
        let approx = if cfg.ttl.is_some() {
            estimate_json_bytes(&summary)
        } else {
            0
        };
        Ok((CachedPayload::Analytics(Arc::new(summary)), approx))
    })
    .await?;
    match payload {
        CachedPayload::Analytics(arc) => Ok((*arc).clone()),
        _ => Err(RuntimeQueryError::Output("unexpected cache payload".into())),
    }
}

pub async fn cached_trends(
    path: std::path::PathBuf,
    range_label: String,
    granularity_label: String,
    request: crate::runtime_query::TrendQuery,
    rolling: bool,
    force_refresh: bool,
) -> QueryResult<TrendSeries> {
    let explicit_snapshot = request.snapshot_seq.is_some()
        || request.snapshot_change_seq.is_some()
        || request.history_generation.is_some();
    if !rolling || force_refresh || explicit_snapshot {
        return crate::runtime_query::asynchronous::trends(path, request).await;
    }
    let cfg = cache_config();
    let key = RollingCacheKey::new(
        &path,
        "trends",
        &range_label,
        &granularity_label,
        false,
        &request.filter,
    );
    let payload = run_coalesced(key, cfg, move || {
        let series = crate::runtime_query::trends(&path, &request)?;
        let approx = if cfg.ttl.is_some() {
            estimate_json_bytes(&series)
        } else {
            0
        };
        Ok((CachedPayload::Trends(Arc::new(series)), approx))
    })
    .await?;
    match payload {
        CachedPayload::Trends(arc) => Ok((*arc).clone()),
        _ => Err(RuntimeQueryError::Output("unexpected cache payload".into())),
    }
}

pub async fn cached_facets(
    path: std::path::PathBuf,
    range_label: String,
    filter: RuntimeFilter,
    rolling: bool,
    force_refresh: bool,
) -> QueryResult<RuntimeFacetSnapshot> {
    if !rolling || force_refresh {
        return crate::runtime_query::asynchronous::facets(path, filter).await;
    }
    let cfg = cache_config();
    let key = RollingCacheKey::new(&path, "facets", &range_label, "", false, &filter);
    let payload = run_coalesced(key, cfg, move || {
        let snapshot = crate::runtime_query::facets(&path, &filter)?;
        let approx = if cfg.ttl.is_some() {
            estimate_json_bytes(&snapshot)
        } else {
            0
        };
        Ok((CachedPayload::Facets(Arc::new(snapshot)), approx))
    })
    .await?;
    match payload {
        CachedPayload::Facets(arc) => Ok((*arc).clone()),
        _ => Err(RuntimeQueryError::Output("unexpected cache payload".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn parse_ttl_defaults_and_bounds() {
        assert_eq!(parse_ttl_seconds(None), Ok(None));
        assert_eq!(parse_ttl_seconds(Some("")), Ok(None));
        assert_eq!(parse_ttl_seconds(Some("0")), Ok(None));
        assert_eq!(
            parse_ttl_seconds(Some("5")),
            Ok(Some(Duration::from_secs(5)))
        );
        assert_eq!(
            parse_ttl_seconds(Some("30")),
            Ok(Some(Duration::from_secs(30)))
        );
        assert!(parse_ttl_seconds(Some("31")).is_err());
        assert!(parse_ttl_seconds(Some("-1")).is_err());
        assert!(parse_ttl_seconds(Some("abc")).is_err());
    }

    #[test]
    fn byte_bounded_lru_evicts_and_invalidates_by_epoch() {
        let mut lru = ByteBoundedLru::default();
        let path = Path::new("/tmp/nonexistent-sumpter-cache-test.sqlite3");
        let f1 = RuntimeFilter {
            model: Some("m1".into()),
            ..Default::default()
        };
        let f2 = RuntimeFilter {
            model: Some("m2".into()),
            ..Default::default()
        };
        let k1 = RollingCacheKey::new(path, "facets", "24h", "", false, &f1);
        let k2 = RollingCacheKey::new(path, "facets", "24h", "", false, &f2);
        let dummy = CachedPayload::Facets(Arc::new(RuntimeFacetSnapshot {
            api_version: 3,
            snapshot_seq: 1,
            snapshot_change_seq: 1,
            history_generation: 0,
            retained_from_seq: 1,
            facets: Default::default(),
        }));
        lru.insert(
            k1.clone(),
            dummy.clone(),
            600,
            Duration::from_secs(10),
            1000,
        );
        assert!(lru.get(&k1, Instant::now()).is_some());
        lru.insert(k2.clone(), dummy, 600, Duration::from_secs(10), 1000);
        assert!(lru.get(&k1, Instant::now()).is_none());
        assert!(lru.get(&k2, Instant::now()).is_some());

        let before_epoch = current_mutation_epoch();
        invalidate_all();
        assert!(current_mutation_epoch() > before_epoch);
        let k2_after = RollingCacheKey::new(path, "facets", "24h", "", false, &f2);
        assert_ne!(k2, k2_after);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn singleflight_coalesces_and_survives_single_follower_drop() {
        let path = Path::new("/tmp/nonexistent-sumpter-sf-test.sqlite3");
        let filter = RuntimeFilter {
            session_id: Some("sf-coalesce-1".into()),
            ..Default::default()
        };
        let key = RollingCacheKey::new(path, "facets", "24h", "", false, &filter);
        let cfg = CacheConfig {
            ttl: None,
            max_bytes: DEFAULT_MAX_BYTES,
        };
        let executions = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let exec_leader = executions.clone();
        let k_a = key.clone();
        let waiter_a = tokio::spawn(async move {
            run_coalesced(k_a, cfg, move || {
                exec_leader.fetch_add(1, Ordering::SeqCst);
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                Ok((
                    CachedPayload::Facets(Arc::new(RuntimeFacetSnapshot {
                        api_version: 3,
                        snapshot_seq: 7,
                        snapshot_change_seq: 7,
                        history_generation: 0,
                        retained_from_seq: 1,
                        facets: Default::default(),
                    })),
                    128,
                ))
            })
            .await
        });

        started_rx.await.unwrap();

        let exec_follower = executions.clone();
        let k_b = key.clone();
        let waiter_b = tokio::spawn(async move {
            run_coalesced(k_b, cfg, move || {
                exec_follower.fetch_add(1, Ordering::SeqCst);
                unreachable!("follower must join in-flight leader")
            })
            .await
        });

        tokio::time::sleep(Duration::from_millis(15)).await;
        // Abort waiter A (original starter); waiter B must still receive the result!
        waiter_a.abort();
        let _ = waiter_a.await;
        let _ = release_tx.send(());

        let res_b = waiter_b.await.unwrap().unwrap();
        match res_b {
            CachedPayload::Facets(s) => assert_eq!(s.snapshot_seq, 7),
            _ => panic!("wrong variant"),
        }
        assert_eq!(executions.load(Ordering::SeqCst), 1);
    }
}
