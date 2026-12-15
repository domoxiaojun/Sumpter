//! Shared state ownership, construction and recovery of persisted engine data.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use sumpter_core::config::AppConfig;
use sumpter_core::config_store::ConfigDir;
use sumpter_core::events::RuntimeSnapshot;

use crate::outbound::UpstreamTransport;
use crate::runtime_store::RuntimeStore;

use super::Engine;
use super::capture::{
    CAPTURE_STOP_CAPACITY, DiagnosticCaptureIndexCache, DiagnosticCaptureState,
    capture_index_cache_from_capture, diagnostic_capture_size,
};
use super::events::EngineNotice;
use super::sessions::{
    CompactionSealEntry, LiveSessionEntry, RealtimeClientSecretEntry, SessionStickyEntry,
    prune_session_sticky,
};
use crate::boundary::{EngineServices, PlatformBoundary};
use crate::model_catalog::ModelCatalogStatus;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct RoundRobinKey {
    pub(super) model_group_id: Option<String>,
    pub(super) model: String,
    pub(super) priority: i64,
}

pub(super) struct EngineState {
    pub(super) runtime: RuntimeSnapshot,
    pub(super) last_error: Option<String>,
    pub(super) stats_durability_warning: Option<String>,
    /// affinityID → 调度组；稳定会话不超时并持久化，内容指纹仅进程内兼容。
    pub(super) session_sticky: HashMap<String, SessionStickyEntry>,
    /// In-memory round-robin cursors keyed by model group, model and priority.
    /// These are deliberately not persisted; session affinity remains the only
    /// durable routing state.
    pub(super) round_robin_cursors: HashMap<RoundRobinKey, usize>,
    pub(super) last_session_prune_at: f64,
    /// 会话粘性归属的 TTL 秒数（来自 `sessionStickyTtlHours`）；0 = 永不过期。
    /// 跟随配置替换更新，`touch_session_success` 的周期清理读取它。
    pub(super) session_sticky_ttl_secs: f64,
    /// Gemini `thoughtSignature` 的会话回放状态（仅进程内、有界、按会话隔离）。
    pub(super) gemini_replay: super::gemini_replay::GeminiReplayStore,
}

pub struct EngineInner {
    pub(crate) ingress: crate::ingress::Resources,
    pub(super) admission: Arc<super::admission::Admission>,
    pub(super) buffer_budget: Arc<super::admission::BufferBudget>,
    pub(super) quota: Arc<super::quota::QuotaLedger>,
    pub(super) otlp: Arc<super::otlp::OtlpQueue>,
    pub(super) no_response: Mutex<super::no_response::NoResponseGuard>,
    pub(super) config: RwLock<Arc<AppConfig>>,
    pub(super) generation: RwLock<String>,
    pub(super) transport: Arc<dyn UpstreamTransport>,
    pub(super) platform: Arc<dyn PlatformBoundary>,
    pub(super) state: Mutex<EngineState>,
    pub(super) dir: Option<ConfigDir>,
    pub(super) stats_writable: AtomicBool,
    pub(super) session_affinity_flush: Mutex<()>,
    pub(super) session_affinity_flush_sem: Arc<tokio::sync::Semaphore>,
    pub(super) session_affinity_dirty: AtomicBool,
    pub(super) session_affinity_writable: AtomicBool,
    pub(super) resource_bindings_flush: Mutex<()>,
    pub(super) resource_bindings_flush_sem: Arc<tokio::sync::Semaphore>,
    pub(super) resource_bindings_dirty: AtomicBool,
    pub(super) resource_bindings_writable: AtomicBool,
    pub(super) suppressed_config_hash: Mutex<std::collections::VecDeque<[u8; 32]>>,
    pub(super) capture_flush: Mutex<()>,
    pub(super) capture_dirty: AtomicBool,
    pub(super) capture_writable: AtomicBool,
    pub(super) capture_enabled: AtomicBool,
    pub(super) capture_has_records: AtomicBool,
    pub(super) capture: Mutex<DiagnosticCaptureState>,
    pub(super) capture_index: Mutex<DiagnosticCaptureIndexCache>,
    pub(super) notices: tokio::sync::broadcast::Sender<EngineNotice>,
    pub(super) started_at: Instant,
    pub(super) runtime_store: OnceLock<RuntimeStore>,
    pub(super) runtime_database_issue: Mutex<Option<crate::runtime_store::RuntimeDatabaseIssue>>,
    pub(super) runtime_write: Mutex<()>,
    pub(super) config_persistence: Arc<tokio::sync::Mutex<()>>,
    pub(super) model_catalog_status: Arc<RwLock<ModelCatalogStatus>>,
    pub(crate) catalog_hydrated: AtomicBool,
    pub(super) catalog_attempted_at: RwLock<HashMap<String, String>>,
    pub(super) shutdown: tokio_util::sync::CancellationToken,
    pub(super) background_tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    pub(super) active_background_tasks: Arc<AtomicUsize>,
    pub(super) background_task_notify: Arc<tokio::sync::Notify>,
    pub(super) endpoint_capabilities: RwLock<crate::model_catalog::EndpointCapabilities>,
    pub(super) realtime_client_secrets: Mutex<HashMap<String, RealtimeClientSecretEntry>>,
    pub(super) live_sessions: Mutex<HashMap<String, LiveSessionEntry>>,
    pub(super) video_sessions: Mutex<HashMap<String, LiveSessionEntry>>,
    pub(super) compaction_seals: Mutex<HashMap<String, CompactionSealEntry>>,
    pub(super) live_telemetry: Mutex<HashMap<String, super::output_timing::ObservedOutputTiming>>,
}

pub(super) fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn config_generation(config: &AppConfig) -> String {
    use md5::{Digest, Md5};
    let mut hasher = Md5::new();
    hasher.update(config.to_json_pretty().unwrap_or_default().as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
impl Engine {
    pub fn new(
        config: AppConfig,
        dir: Option<ConfigDir>,
        transport: Arc<dyn UpstreamTransport>,
    ) -> Self {
        Self::new_with_services(
            config,
            dir,
            EngineServices {
                transport,
                platform: Arc::new(crate::boundary::NoopPlatform),
            },
        )
    }

    /// Construct the non-generic shared engine with explicit boundary
    /// services.  The legacy `new` constructor above remains available for
    /// callers that only provide a transport; platform facades use this
    /// method to inject their control policy.
    pub fn new_with_services(
        config: AppConfig,
        dir: Option<ConfigDir>,
        services: EngineServices,
    ) -> Self {
        let generation = config_generation(&config);
        let model_catalog_status = Arc::new(RwLock::new(ModelCatalogStatus::for_config(&config)));
        let session_sticky_ttl_secs = config.session_sticky_ttl_secs();
        let (runtime_store, runtime, stats_writable, stats_error) = match dir.as_ref() {
            Some(dir) => match RuntimeStore::new(dir.root.join("runtime.sqlite3")) {
                Ok((store, runtime)) => (Some(store), runtime, true, None),
                Err(error) => (None, RuntimeSnapshot::default(), false, Some(error)),
            },
            None => (None, RuntimeSnapshot::default(), true, None),
        };
        let runtime_database_issue = if runtime_store.is_none() {
            dir.as_ref().and_then(|dir| {
                RuntimeStore::database_issue(&dir.root.join("runtime.sqlite3"))
                    .ok()
                    .flatten()
            })
        } else {
            None
        };
        let now = now_unix();
        let (session_sticky, session_affinity_writable, session_affinity_pruned) =
            match dir.as_ref().map(ConfigDir::load_session_affinity) {
                Some(Ok(assignments)) => {
                    let mut loaded: HashMap<String, SessionStickyEntry> = assignments
                        .into_iter()
                        .map(|(key, assignment)| {
                            (
                                key,
                                SessionStickyEntry {
                                    label: assignment.scheduling_group,
                                    at: assignment.updated_at,
                                    persistent: true,
                                },
                            )
                        })
                        .collect();
                    let pruned = prune_session_sticky(&mut loaded, now, session_sticky_ttl_secs);
                    (loaded, true, pruned)
                }
                Some(Err(error)) => {
                    tracing::warn!("session_affinity.json 加载失败，本次运行拒绝覆盖: {error}");
                    (HashMap::new(), false, false)
                }
                None => (HashMap::new(), true, false),
            };
        let (
            live_sessions,
            video_sessions,
            compaction_seals,
            resource_bindings_writable,
            resource_bindings_pruned,
        ) = match dir.as_ref().map(ConfigDir::load_resource_bindings) {
            Some(Ok(bindings)) => {
                let mut live = HashMap::new();
                let mut video = HashMap::new();
                let mut compaction = HashMap::new();
                let mut pruned = false;
                for (key, binding) in bindings {
                    if binding.expires_at <= now {
                        pruned = true;
                        continue;
                    }
                    if let Some(id) = key.strip_prefix("live:") {
                        live.insert(
                            id.to_string(),
                            LiveSessionEntry {
                                expires_at: binding.expires_at,
                                endpoint_id: binding.endpoint_id,
                                model: binding.model,
                            },
                        );
                    } else if let Some(id) = key.strip_prefix("video:") {
                        video.insert(
                            id.to_string(),
                            LiveSessionEntry {
                                expires_at: binding.expires_at,
                                endpoint_id: binding.endpoint_id,
                                model: binding.model,
                            },
                        );
                    } else if let Some(digest) = key.strip_prefix("compaction:") {
                        compaction.insert(
                            digest.to_string(),
                            CompactionSealEntry {
                                endpoint_id: binding.endpoint_id,
                                expires_at: binding.expires_at,
                            },
                        );
                    } else {
                        pruned = true;
                    }
                }
                (live, video, compaction, true, pruned)
            }
            Some(Err(error)) => {
                tracing::warn!("resource_bindings.json 加载失败，本次运行拒绝覆盖: {error}");
                (HashMap::new(), HashMap::new(), HashMap::new(), false, false)
            }
            None => (HashMap::new(), HashMap::new(), HashMap::new(), true, false),
        };
        let (capture, capture_writable) = match dir.as_ref().map(ConfigDir::load_diagnostic_capture)
        {
            Some(Ok(snapshot)) => {
                let mut capture = DiagnosticCaptureState {
                    enabled: false,
                    started_at: snapshot.started_at,
                    max_bytes: snapshot.max_bytes.max(1),
                    captured_bytes: 0,
                    limit_reached: snapshot.limit_reached,
                    stop_reason: snapshot.stop_reason,
                    records: snapshot.records,
                    attempt_started: HashMap::new(),
                };
                capture.captured_bytes = diagnostic_capture_size(&capture.records);
                if capture.captured_bytes >= capture.max_bytes {
                    capture.limit_reached = true;
                    capture.stop_reason = Some(CAPTURE_STOP_CAPACITY.into());
                }
                (capture, true)
            }
            Some(Err(error)) => {
                tracing::warn!("diagnostic_capture.json 加载失败，本次运行拒绝覆盖: {error}");
                (DiagnosticCaptureState::default(), false)
            }
            None => (DiagnosticCaptureState::default(), true),
        };
        let (notices, _) = tokio::sync::broadcast::channel(512);
        let engine = Self {
            inner: Arc::new(EngineInner {
                ingress: crate::ingress::Resources::new(&config.request_policy),
                admission: Arc::default(),
                buffer_budget: Arc::default(),
                quota: Arc::default(),
                otlp: Arc::default(),
                no_response: Mutex::default(),
                config: RwLock::new(Arc::new(config)),
                generation: RwLock::new(generation),
                transport: services.transport,
                platform: services.platform,
                state: Mutex::new(EngineState {
                    runtime,
                    last_error: stats_error,
                    stats_durability_warning: None,
                    gemini_replay: Default::default(),
                    session_sticky,
                    round_robin_cursors: HashMap::new(),
                    last_session_prune_at: now,
                    session_sticky_ttl_secs,
                }),
                dir,
                stats_writable: AtomicBool::new(stats_writable),
                session_affinity_flush: Mutex::new(()),
                session_affinity_flush_sem: Arc::new(tokio::sync::Semaphore::new(1)),
                session_affinity_dirty: AtomicBool::new(session_affinity_pruned),
                session_affinity_writable: AtomicBool::new(session_affinity_writable),
                resource_bindings_flush: Mutex::new(()),
                resource_bindings_flush_sem: Arc::new(tokio::sync::Semaphore::new(1)),
                resource_bindings_dirty: AtomicBool::new(resource_bindings_pruned),
                resource_bindings_writable: AtomicBool::new(resource_bindings_writable),
                suppressed_config_hash: Mutex::new(std::collections::VecDeque::with_capacity(16)),
                capture_flush: Mutex::new(()),
                capture_dirty: AtomicBool::new(false),
                capture_writable: AtomicBool::new(capture_writable),
                capture_enabled: AtomicBool::new(capture.enabled),
                capture_has_records: AtomicBool::new(!capture.records.is_empty()),
                notices,
                started_at: Instant::now(),
                capture_index: Mutex::new(capture_index_cache_from_capture(&capture)),
                capture: Mutex::new(capture),
                runtime_store: runtime_store.map(OnceLock::from).unwrap_or_default(),
                runtime_database_issue: Mutex::new(runtime_database_issue),
                runtime_write: Mutex::new(()),
                config_persistence: Arc::new(tokio::sync::Mutex::new(())),
                model_catalog_status,
                catalog_hydrated: AtomicBool::new(false),
                catalog_attempted_at: RwLock::new(HashMap::new()),
                shutdown: tokio_util::sync::CancellationToken::new(),
                background_tasks: Mutex::new(Vec::new()),
                active_background_tasks: Arc::new(AtomicUsize::new(0)),
                background_task_notify: Arc::new(tokio::sync::Notify::new()),
                endpoint_capabilities: RwLock::new(HashMap::new()),
                realtime_client_secrets: Mutex::new(HashMap::new()),
                live_sessions: Mutex::new(live_sessions),
                video_sessions: Mutex::new(video_sessions),
                compaction_seals: Mutex::new(compaction_seals),
                live_telemetry: Mutex::new(HashMap::new()),
            }),
        };
        // Loading is authoritative at construction time. If stale entries
        // were pruned, persist the cleaned snapshot immediately rather than
        // leaving expired bindings on disk until a background task starts or
        // an unrelated request happens to flush state.
        engine.flush_resource_bindings_if_dirty();
        engine
    }

    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<EngineNotice> {
        self.inner.notices.subscribe()
    }

    pub fn publish_proxy_state(&self, running: bool, host: Option<String>, port: Option<u16>) {
        let _ = self.inner.notices.send(EngineNotice::ProxyState {
            running,
            host,
            port,
        });
    }

    pub fn config(&self) -> Arc<AppConfig> {
        self.inner.config.read().unwrap().clone()
    }

    pub fn generation(&self) -> String {
        self.inner.generation.read().unwrap().clone()
    }

    pub fn uptime_seconds(&self) -> u64 {
        self.inner.started_at.elapsed().as_secs()
    }

    pub fn shutdown_token(&self) -> tokio_util::sync::CancellationToken {
        self.inner.shutdown.clone()
    }

    pub(crate) fn track_background_task(&self) -> BackgroundTaskGuard {
        self.inner
            .active_background_tasks
            .fetch_add(1, Ordering::AcqRel);
        BackgroundTaskGuard {
            active: self.inner.active_background_tasks.clone(),
            notify: self.inner.background_task_notify.clone(),
        }
    }

    pub(super) fn register_live_telemetry(
        &self,
        request_id: &str,
        timing: super::output_timing::ObservedOutputTiming,
    ) {
        self.inner
            .live_telemetry
            .lock()
            .unwrap()
            .insert(request_id.to_owned(), timing);
    }

    pub(super) fn unregister_live_telemetry(&self, request_id: &str) {
        self.inner.live_telemetry.lock().unwrap().remove(request_id);
    }

    pub fn live_telemetry_snapshot(&self) -> super::output_timing::LiveTelemetryFrame {
        let entries = {
            let map = self.inner.live_telemetry.lock().unwrap();
            map.iter()
                .map(|(id, timing)| (id.clone(), timing.clone()))
                .collect::<Vec<_>>()
        };
        let mut streams = entries
            .into_iter()
            .filter_map(|(id, timing)| super::output_timing::live_snapshot(&timing, &id))
            .collect::<Vec<_>>();
        streams.sort_by(|left, right| left.request_id.cmp(&right.request_id));
        let total_output_tokens_per_second = ((streams
            .iter()
            .filter_map(|stream| stream.output_tokens_per_second)
            .filter(|rate| rate.is_finite() && *rate >= 0.0)
            .sum::<f64>())
            * 10.0)
            .round()
            / 10.0;
        super::output_timing::LiveTelemetryFrame {
            active_streams: streams.len(),
            total_output_tokens_per_second,
            streams,
        }
    }
}

pub(crate) struct BackgroundTaskGuard {
    active: Arc<AtomicUsize>,
    notify: Arc<tokio::sync::Notify>,
}

impl Drop for BackgroundTaskGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
        self.notify.notify_waiters();
    }
}
