//! Engine lifecycle, configuration replacement, and persistence scheduling.
//!
//! Listener ownership remains in the Linux/macOS adapters. This module only
//! coordinates the shared engine's background flusher and in-memory
//! configuration generation, while the individual persistence operations live
//! in their capture/runtime modules.

/// Minimal lifecycle state used by adapters and status surfaces.  Starting or
/// stopping a concrete listener remains the responsibility of the Linux/macOS
/// facade; the shared engine only exposes data-plane state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleState {
    Stopped,
    Running,
}

pub trait Lifecycle: Send + Sync {
    fn lifecycle_state(&self) -> LifecycleState;
}

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use sumpter_core::config::AppConfig;

use super::Engine;
use super::events::{EngineNotice, RuntimeEvent, RuntimeSnapshot};
use super::state::config_generation;
use crate::boundary::{ConfigReplacement, EngineCapabilities, PlatformNotice};
use crate::model_catalog::{ModelCatalogScheduler, ModelCatalogStatus, ProviderCatalogSnapshot};

#[async_trait::async_trait]
impl EngineCapabilities for Engine {
    fn runtime_snapshot(&self) -> RuntimeSnapshot {
        Engine::runtime_snapshot(self)
    }

    fn replace_config(&self, config: AppConfig) -> Result<ConfigReplacement, String> {
        let (generation, warnings) = Engine::replace_config(self, config);
        Ok(ConfigReplacement {
            generation,
            warnings,
        })
    }

    async fn reload_config(&self) -> Result<ConfigReplacement, String> {
        Engine::reload_config(self).await
    }

    fn record_platform_event(&self, event: RuntimeEvent) {
        self.record_event(event);
    }

    fn publish_platform_notice(&self, notice: PlatformNotice) {
        let _ = self
            .inner
            .notices
            .send(EngineNotice::PlatformNotice(notice));
    }
}
impl Engine {
    pub fn spawn_model_catalog_scheduler(&self) {
        let handle = ModelCatalogScheduler::new(self.clone()).start();
        self.inner.background_tasks.lock().unwrap().push(handle);
    }

    /// Record the SHA-256 of a config payload we are about to write to disk so
    /// `config_watch` suppresses self-triggered redundant reloads. Must be called
    /// *before* atomic write/rename while holding the config write lock.
    pub fn note_config_written_config(&self, config: &AppConfig) {
        if let Ok(json) = config.to_json_pretty() {
            let mut bytes = json.into_bytes();
            bytes.push(b'\n');
            self.note_config_written_bytes(&bytes);
        }
    }

    pub fn note_config_written_bytes(&self, bytes: &[u8]) {
        use sha2::{Digest, Sha256};
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        let mut ring = self.inner.suppressed_config_hash.lock().unwrap();
        if !ring.contains(&digest) {
            if ring.len() >= 16 {
                ring.pop_front();
            }
            ring.push_back(digest);
        }
    }

    pub fn clear_suppressed_config_hash(&self) {
        self.inner.suppressed_config_hash.lock().unwrap().clear();
    }

    pub(super) fn matches_suppressed_config_hash(&self, hash: &[u8; 32]) -> bool {
        let mut ring = self.inner.suppressed_config_hash.lock().unwrap();
        if let Some(pos) = ring.iter().position(|item| item == hash) {
            ring.drain(..=pos);
            true
        } else {
            false
        }
    }

    pub fn configured_sensitive_header_names(&self) -> std::collections::BTreeSet<String> {
        let config = self.config();
        let mut names = std::collections::BTreeSet::new();
        for endpoint in &config.endpoints {
            for key in endpoint.custom_headers.keys() {
                let lower = key.trim().to_ascii_lowercase();
                if !lower.is_empty() {
                    names.insert(lower);
                }
            }
        }
        for key in config.request_policy.otlp.headers.keys() {
            let lower = key.trim().to_ascii_lowercase();
            if !lower.is_empty() {
                names.insert(lower);
            }
        }
        names
    }

    pub async fn model_catalog_status(&self) -> ModelCatalogStatus {
        self.inner.model_catalog_status.read().unwrap().clone()
    }

    pub fn endpoint_catalog_attempted_at(&self, endpoint_id: &str) -> String {
        if let Some(attempted_at) = self
            .inner
            .catalog_attempted_at
            .read()
            .unwrap()
            .get(endpoint_id)
        {
            return attempted_at.clone();
        }
        self.config()
            .endpoint(endpoint_id)
            .and_then(|endpoint| endpoint.catalog.as_ref())
            .map(|catalog| catalog.attempted_at.clone())
            .unwrap_or_default()
    }

    pub async fn refresh_model_catalog_now(&self) {
        ModelCatalogScheduler::new(self.clone())
            .refresh_once()
            .await;
    }

    /// All live configuration writers, including adapter listener transactions,
    /// hold this guard through disk commit, activation and any rollback.
    pub async fn config_transaction(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.inner.config_persistence.clone().lock_owned().await
    }

    pub async fn apply_provider_catalog_snapshot(
        &self,
        snapshot: &ProviderCatalogSnapshot,
    ) -> Result<crate::model_catalog::CatalogApplyOutcome, String> {
        let guard = self.config_transaction().await;
        let engine = self.clone();
        let snapshot = snapshot.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            use crate::model_catalog::{CatalogApplyOutcome, endpoint_fingerprint};
            let current = engine.config();
            let Some(endpoint) = current.endpoint(&snapshot.endpoint_id) else {
                return Ok(CatalogApplyOutcome::Stale);
            };
            if !endpoint.enabled || endpoint_fingerprint(endpoint) != snapshot.endpoint_fingerprint
            {
                return Ok(CatalogApplyOutcome::Stale);
            }
            let mut catalog = endpoint.catalog.clone().unwrap_or_default();
            catalog.attempted_at = snapshot.attempted_at.clone();
            if let Some(error) = &snapshot.error {
                catalog.status = "获取失败".into();
                catalog.error = error.clone();
            } else {
                catalog.models = snapshot.models.clone();
                catalog.source = snapshot.source.clone();
                catalog.status = "已获取".into();
                catalog.error.clear();
                catalog.updated_at = snapshot.updated_at.clone();
            }
            // 仅当实质目录内容、来源、状态或错误信息变更时才写盘；忽略纯时间戳变化。
            let unchanged = endpoint.catalog.as_ref().is_some_and(|existing| {
                existing.models == catalog.models
                    && existing.source == catalog.source
                    && existing.status == catalog.status
                    && existing.error == catalog.error
            });
            if unchanged {
                engine.publish_endpoint_capabilities(&snapshot);
                return Ok(CatalogApplyOutcome::Unchanged);
            }
            let model_count = catalog.models.len();
            let mut next = current.as_ref().clone();
            next.endpoint_mut(&snapshot.endpoint_id)
                .expect("checked endpoint")
                .catalog = Some(catalog);
            next = next.normalized();
            if let Some(dir) = &engine.inner.dir {
                engine.note_config_written_config(&next);
                let outcome = match dir.save_config(&next) {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        engine.clear_suppressed_config_hash();
                        return Err(format!("模型目录配置写盘失败: {error}"));
                    }
                };
                engine.set_last_error(outcome.durability_warning());
            }
            let (generation, _) = engine.replace_config_internal(next, false);
            engine.publish_endpoint_capabilities(&snapshot);
            let _ = engine
                .inner
                .notices
                .send(EngineNotice::ModelCatalogUpdated {
                    endpoint_id: snapshot.endpoint_id,
                    model_count,
                    generation,
                });
            Ok(CatalogApplyOutcome::Applied)
        })
        .await
        .map_err(|error| format!("模型目录写入任务失败: {error}"))?
    }

    pub fn publish_endpoint_capabilities(&self, snapshot: &ProviderCatalogSnapshot) {
        let config = self.config();
        if !config
            .endpoint(&snapshot.endpoint_id)
            .is_some_and(|endpoint| {
                endpoint.enabled
                    && crate::model_catalog::endpoint_fingerprint(endpoint)
                        == snapshot.endpoint_fingerprint
            })
        {
            return;
        }
        self.inner
            .catalog_attempted_at
            .write()
            .unwrap()
            .insert(snapshot.endpoint_id.clone(), snapshot.attempted_at.clone());
        let mut ledger = self.inner.endpoint_capabilities.write().unwrap();
        ledger.retain(|id, (fingerprint, _)| {
            config.endpoint(id).is_some_and(|endpoint| {
                endpoint.enabled
                    && crate::model_catalog::endpoint_fingerprint(endpoint) == *fingerprint
            })
        });
        if snapshot.error.is_some() {
            if let Some((_, models)) = ledger.get_mut(&snapshot.endpoint_id) {
                for route in models.values_mut() {
                    route.clear_live_claims();
                }
            }
            return;
        }
        let next = (
            snapshot.endpoint_fingerprint.clone(),
            snapshot.route_capabilities.clone(),
        );
        if ledger.get(&snapshot.endpoint_id) == Some(&next) {
            return;
        }
        ledger.insert(snapshot.endpoint_id.clone(), next);
        if let Some(dir) = self.config_dir() {
            // Persist only normalized fields. No headers, instructions or upstream response bodies.
            match serde_json::to_vec(&*ledger) {
                Ok(bytes) if bytes.len() <= 16 * 1024 * 1024 => {
                    if let Err(error) = dir.save_model_catalog("route_metadata.json", &bytes) {
                        tracing::warn!(%error,"保存入口模型参数失败");
                    }
                }
                _ => tracing::warn!("入口模型参数缓存超限"),
            }
        }
    }

    pub(crate) fn hydrate_route_metadata(&self, dir: &sumpter_core::config_store::ConfigDir) {
        let config = self.config();
        if let Ok(bytes) = dir.load_model_catalog("route_metadata.json")
            && bytes.len() <= 16 * 1024 * 1024
            && let Ok(cached) =
                serde_json::from_slice::<crate::model_catalog::EndpointCapabilities>(&bytes)
        {
            let mut ledger = self.inner.endpoint_capabilities.write().unwrap();
            for (id, (fp, mut models)) in cached {
                for route in models.values_mut() {
                    route.clear_live_claims();
                }
                if config.endpoint(&id).is_some_and(|ep| {
                    ep.enabled && crate::model_catalog::endpoint_fingerprint(ep) == fp
                }) {
                    ledger.entry(id).or_insert((fp, models));
                }
            }
        }
    }

    /// session affinity 的后台防抖任务。SQLite 自己的专用 worker 已按
    /// 1 秒/条数/字节阈值提交，不能在 Tokio 请求线程重复 fsync。
    pub fn spawn_stats_flusher(&self) {
        let engine = self.clone();
        let shutdown = self.inner.shutdown.clone();
        let task_guard = self.track_background_task();
        let handle = tokio::spawn(async move {
            let _task_guard = task_guard;
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
                if shutdown.is_cancelled() {
                    break;
                }
                let flush_engine = engine.clone();
                if let Err(error) = tokio::task::spawn_blocking(move || {
                    flush_engine.flush_session_affinity_if_dirty();
                    flush_engine.flush_resource_bindings_if_dirty();
                    flush_engine.flush_diagnostic_capture_if_dirty();
                })
                .await
                {
                    tracing::warn!("后台持久化任务异常退出: {error}");
                }
            }
        });
        self.inner.background_tasks.lock().unwrap().push(handle);
    }

    pub async fn shutdown(&self) {
        self.inner.shutdown.cancel();
        let handles = {
            let mut tasks = self.inner.background_tasks.lock().unwrap();
            std::mem::take(&mut *tasks)
        };
        let wait_background = async {
            for handle in handles {
                let _ = handle.await;
            }
            while self.inner.active_background_tasks.load(Ordering::Acquire) > 0 {
                let notified = self.inner.background_task_notify.notified();
                if self.inner.active_background_tasks.load(Ordering::Acquire) == 0 {
                    break;
                }
                let _ = tokio::time::timeout(Duration::from_millis(50), notified).await;
            }
        };
        if tokio::time::timeout(Duration::from_secs(5), wait_background)
            .await
            .is_err()
        {
            tracing::warn!("引擎后台任务在 5 秒内未全部退出，继续执行持久化收尾");
        }
        let engine = self.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Err(error) = engine.flush_stats() {
                tracing::warn!("关停统计落盘失败: {error}");
            }
            if let Err(error) = engine.flush_diagnostic_capture() {
                tracing::warn!("关停诊断捕获落盘失败: {error}");
            }
            if let Err(error) = engine.flush_session_affinity() {
                tracing::warn!("关停会话粘性落盘失败: {error}");
            }
            if let Err(error) = engine.flush_resource_bindings() {
                tracing::warn!("关停资源绑定落盘失败: {error}");
            }
            if let Some(store) = engine.inner.runtime_store.get() {
                store.shutdown();
            }
        })
        .await;
    }

    pub fn replace_config(&self, config: AppConfig) -> (String, Vec<String>) {
        self.replace_config_internal(config, true)
    }

    fn replace_config_internal(
        &self,
        config: AppConfig,
        reset_round_robin: bool,
    ) -> (String, Vec<String>) {
        let warnings = sumpter_core::warnings::evaluate(&config);
        let generation = config_generation(&config);
        // TTL 等调度参数跟随配置替换即时生效；粘性归属本身不动，
        // 只影响后续的周期淘汰。
        let session_sticky_ttl_secs = config.session_sticky_ttl_secs();
        self.inner.ingress.update(&config.request_policy);
        *self.inner.config.write().unwrap() = Arc::new(config);
        {
            let config = self.config();
            let mut status = self.inner.model_catalog_status.write().unwrap();
            status.enabled = config.model_catalog.auto_refresh;
            status.refresh_on_startup = config.model_catalog.refresh_on_startup;
            status.interval_minutes = config.model_catalog.refresh_interval_minutes;
            status.remote_metadata.enabled = config.model_catalog.remote_metadata_enabled;
            if reset_round_robin {
                self.inner
                    .catalog_attempted_at
                    .write()
                    .unwrap()
                    .retain(|endpoint_id, _| config.endpoint(endpoint_id).is_some());
            }
        }
        {
            let mut state = self.inner.state.lock().unwrap();
            state.session_sticky_ttl_secs = session_sticky_ttl_secs;
            if reset_round_robin {
                state.round_robin_cursors.clear();
            }
        }
        *self.inner.generation.write().unwrap() = generation.clone();
        if reset_round_robin {
            self.inner.transport.reset_cached_clients();
        }
        self.inner.otlp.wake();
        sumpter_runtime::analytics_cache::invalidate_all();
        let _ = self.inner.notices.send(EngineNotice::ConfigReloaded {
            generation: generation.clone(),
        });
        (generation, warnings)
    }

    /// Reload a validated schema-v7 configuration from the configured
    /// directory.  The old in-memory configuration remains active when
    /// loading, validation, or migration verification fails.
    pub async fn reload_config(&self) -> Result<ConfigReplacement, String> {
        let guard = self.config_transaction().await;
        let engine = self.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let Some(dir) = &engine.inner.dir else {
                return Err("no_reload_handler".into());
            };
            let loaded = dir
                .load_config_with_notice()
                .map_err(|error| error.to_string())?;
            crate::validate_app_config(&loaded.config)?;
            let (generation, warnings) = engine.replace_config(loaded.config.normalized());
            if let Some(notice) = loaded.migration_notice {
                engine.publish_platform_notice(PlatformNotice::Migration(notice));
            }
            Ok(ConfigReplacement {
                generation,
                warnings,
            })
        })
        .await
        .map_err(|error| format!("配置重载任务失败: {error}"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::state::RoundRobinKey;
    use crate::model_catalog::{CatalogApplyOutcome, endpoint_fingerprint};
    use crate::outbound::ReqwestTransport;
    use serde_json::json;
    use sumpter_core::config_store::ConfigDir;

    #[tokio::test]
    async fn catalog_status_is_disk_free_and_timestamp_only_updates_skip_write_and_preserve_cursors()
     {
        let dir = ConfigDir::new(
            std::env::temp_dir().join(format!("sumpter-catalog-mem-{}", rand::random::<u64>())),
        );
        std::fs::create_dir_all(dir.model_catalog_dir()).unwrap();
        // 故意写入无法解析的损坏 codex 元数据，验证 status 查询零磁盘加载不会解析或出错。
        std::fs::write(
            dir.model_catalog_dir().join("codex_client_models.json"),
            b"{invalid json",
        )
        .unwrap();
        let config = serde_json::from_value::<AppConfig>(json!({
            "schemaVersion": 7,
            "endpoints": [{
                "id": "ep-a",
                "enabled": true,
                "baseURL": "https://synthetic.invalid",
                "protocol": "auto",
                "mappings": [{"clientPattern": "synthetic-model"}]
            }]
        }))
        .unwrap()
        .normalized();
        let _ = dir.save_config(&config).unwrap();

        let engine = Engine::new(
            config.clone(),
            Some(dir.clone()),
            Arc::new(ReqwestTransport::new()),
        );
        let status = engine.model_catalog_status().await;
        assert_eq!(status.remote_metadata.codex_revision, 1);

        let rr_key = RoundRobinKey {
            model_group_id: Some("grp".into()),
            model: "synthetic-model".into(),
            priority: 1,
        };
        engine
            .inner
            .state
            .lock()
            .unwrap()
            .round_robin_cursors
            .insert(rr_key.clone(), 42);

        let mut snapshot = ProviderCatalogSnapshot {
            route_capabilities: Default::default(),
            endpoint_id: "ep-a".into(),
            endpoint_fingerprint: endpoint_fingerprint(&config.endpoints[0]),
            models: vec!["synthetic-model".into()],
            source: "synthetic".into(),
            attempted_at: "t1".into(),
            updated_at: "u1".into(),
            error: None,
        };
        assert_eq!(
            engine
                .apply_provider_catalog_snapshot(&snapshot)
                .await
                .unwrap(),
            CatalogApplyOutcome::Applied
        );
        assert_eq!(engine.endpoint_catalog_attempted_at("ep-a"), "t1");
        assert_eq!(
            engine
                .inner
                .state
                .lock()
                .unwrap()
                .round_robin_cursors
                .get(&rr_key)
                .copied(),
            Some(42),
            "catalog snapshot application must preserve round-robin cursors"
        );

        let saved_bytes = std::fs::read(dir.config_path()).unwrap();
        let saved_generation = engine.generation();

        snapshot.attempted_at = "t2".into();
        snapshot.updated_at = "u2".into();
        assert_eq!(
            engine
                .apply_provider_catalog_snapshot(&snapshot)
                .await
                .unwrap(),
            CatalogApplyOutcome::Unchanged
        );
        assert_eq!(engine.endpoint_catalog_attempted_at("ep-a"), "t2");
        assert_eq!(engine.generation(), saved_generation);
        assert_eq!(std::fs::read(dir.config_path()).unwrap(), saved_bytes);
        assert_eq!(
            engine
                .inner
                .state
                .lock()
                .unwrap()
                .round_robin_cursors
                .get(&rr_key)
                .copied(),
            Some(42)
        );

        engine.replace_config(config);
        assert!(
            engine
                .inner
                .state
                .lock()
                .unwrap()
                .round_robin_cursors
                .is_empty()
        );

        engine.shutdown().await;
        std::fs::remove_dir_all(dir.root).unwrap();
    }
}
