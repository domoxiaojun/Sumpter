//! Zero-dependency atomic-rename-aware configuration hot-reload watcher.
//!
//! Monitors both the config file and its parent directory's metadata stamp so
//! atomic editor saves (`write tmp -> rename config.json`) and symlink updates
//! are detected reliably across macOS and Linux, with trailing-edge debounce,
//! SHA-256 deduplication, and self-write suppression.

use std::future::Future;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use super::Engine;

const POLL_INTERVAL: Duration = Duration::from_millis(500);
const DEBOUNCE_DELAY: Duration = Duration::from_millis(250);
const MAX_DEBOUNCE_ROUNDS: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    len: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WatchStamp {
    file: Option<FileStamp>,
    parent: Option<FileStamp>,
}

fn read_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .unwrap_or(Duration::ZERO);
    Some(FileStamp {
        #[cfg(unix)]
        dev: {
            use std::os::unix::fs::MetadataExt;
            meta.dev()
        },
        #[cfg(unix)]
        ino: {
            use std::os::unix::fs::MetadataExt;
            meta.ino()
        },
        len: meta.len(),
        mtime_secs: modified.as_secs(),
        mtime_nanos: modified.subsec_nanos(),
    })
}

fn read_watch_stamp(config_path: &Path) -> WatchStamp {
    WatchStamp {
        file: read_stamp(config_path),
        parent: config_path.parent().and_then(read_stamp),
    }
}

fn read_content_hash(config_path: &Path) -> Option<[u8; 32]> {
    let bytes = std::fs::read(config_path).ok()?;
    if bytes.is_empty() {
        return None;
    }
    Some(Sha256::digest(&bytes).into())
}

impl Engine {
    /// Start a background watcher using `Engine::reload_config` on external disk changes.
    pub fn spawn_config_watcher(&self) {
        let engine = self.clone();
        self.spawn_config_watcher_with(move || {
            let engine = engine.clone();
            async move { engine.reload_config().await.map(|r| r.generation) }
        });
    }

    /// Start a background watcher invoking a custom reload callback (e.g. Linux
    /// `AdminState::reload_from_disk` to rebind listeners alongside config reload).
    pub fn spawn_config_watcher_with<F, Fut>(&self, reload: F)
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<String, String>> + Send + 'static,
    {
        let Some(config_path) = self.config_dir().map(|dir| dir.config_path()) else {
            return;
        };
        // Snapshot initial stamp & hash synchronously before spawning to avoid startup races.
        let mut last_stamp = read_watch_stamp(&config_path);
        let mut last_hash = read_content_hash(&config_path);

        let engine = self.clone();
        let shutdown = self.inner.shutdown.clone();
        let task_guard = self.track_background_task();
        let handle = tokio::spawn(async move {
            let _task_guard = task_guard;
            let mut last_failed_hash: Option<[u8; 32]> = None;
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(POLL_INTERVAL) => {}
                }
                if shutdown.is_cancelled() {
                    break;
                }
                let probe_path = config_path.clone();
                let Ok(mut current_stamp) =
                    tokio::task::spawn_blocking(move || read_watch_stamp(&probe_path)).await
                else {
                    continue;
                };
                if current_stamp == last_stamp {
                    continue;
                }
                // Trailing-edge debounce: wait until file/parent stamp settles.
                for _ in 0..MAX_DEBOUNCE_ROUNDS {
                    tokio::select! {
                        _ = shutdown.cancelled() => return,
                        _ = tokio::time::sleep(DEBOUNCE_DELAY) => {}
                    }
                    let settle_path = config_path.clone();
                    let Ok(next_stamp) =
                        tokio::task::spawn_blocking(move || read_watch_stamp(&settle_path)).await
                    else {
                        break;
                    };
                    if next_stamp == current_stamp {
                        break;
                    }
                    current_stamp = next_stamp;
                }
                if shutdown.is_cancelled() {
                    break;
                }
                let hash_path = config_path.clone();
                let Ok((settled_stamp, current_hash)) = tokio::task::spawn_blocking(move || {
                    (read_watch_stamp(&hash_path), read_content_hash(&hash_path))
                })
                .await
                else {
                    continue;
                };
                last_stamp = settled_stamp;
                let Some(new_hash) = current_hash else {
                    continue;
                };
                if last_hash == Some(new_hash) || last_failed_hash == Some(new_hash) {
                    continue;
                }
                if engine.matches_suppressed_config_hash(&new_hash) {
                    last_hash = Some(new_hash);
                    last_failed_hash = None;
                    continue;
                }
                match reload().await {
                    Ok(generation) => {
                        last_hash = Some(new_hash);
                        last_failed_hash = None;
                        tracing::info!(
                            generation = %generation,
                            at = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0),
                            "检测到 config.json 原子变更并已热重载"
                        );
                    }
                    Err(error) => {
                        last_failed_hash = Some(new_hash);
                        tracing::warn!(
                            "检测到 config.json 变更但热重载失败，保持当前配置: {error}"
                        );
                    }
                }
            }
        });
        self.inner.background_tasks.lock().unwrap().push(handle);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use sumpter_core::config::AppConfig;
    use sumpter_core::config_store::ConfigDir;

    use super::*;
    use crate::outbound::ReqwestTransport;

    #[tokio::test]
    async fn atomic_rename_triggers_hot_reload_and_self_write_is_suppressed() {
        let root =
            std::env::temp_dir().join(format!("sumpter-config-watch-{}", rand::random::<u64>()));
        let dir = ConfigDir::new(root.clone());
        let initial = serde_json::from_value::<AppConfig>(json!({
            "schemaVersion": 7,
            "endpoints": [{
                "id": "ep-a",
                "enabled": true,
                "baseURL": "https://a.invalid",
                "protocol": "anthropic",
                "mappings": [{"clientPattern": "claude-*"}]
            }]
        }))
        .unwrap()
        .normalized();
        let _ = dir.save_config(&initial).unwrap();

        let engine = Engine::new(
            initial.clone(),
            Some(dir.clone()),
            Arc::new(ReqwestTransport::new()),
        );
        let mut notices = engine.subscribe();
        engine.spawn_config_watcher();

        // Self-write with suppression must NOT trigger a reload.
        let mut self_written = initial.clone();
        self_written.endpoints[0].name = "self-save".into();
        engine.note_config_written_config(&self_written);
        let _ = dir.save_config(&self_written).unwrap();
        let no_reload = tokio::time::timeout(Duration::from_millis(900), async {
            while let Ok(notice) = notices.recv().await {
                if matches!(notice, crate::EngineNotice::ConfigReloaded { .. }) {
                    return true;
                }
            }
            false
        })
        .await;
        assert!(no_reload.is_err(), "self-written config must be suppressed");

        // External atomic rename MUST trigger hot-reload.
        let updated = serde_json::from_value::<AppConfig>(json!({
            "schemaVersion": 7,
            "endpoints": [{
                "id": "ep-b",
                "enabled": true,
                "baseURL": "https://b.invalid",
                "protocol": "anthropic",
                "mappings": [{"clientPattern": "claude-*"}]
            }]
        }))
        .unwrap()
        .normalized();
        let tmp = root.join("config.json.tmp");
        std::fs::write(&tmp, updated.to_json_pretty().unwrap()).unwrap();
        std::fs::rename(&tmp, dir.config_path()).unwrap();

        let reloaded = tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                if let Ok(crate::EngineNotice::ConfigReloaded { .. }) = notices.recv().await
                    && engine.config().endpoint("ep-b").is_some()
                {
                    return true;
                }
            }
        })
        .await;
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
        assert!(reloaded.is_ok(), "atomic rename must trigger hot reload");
    }
}
