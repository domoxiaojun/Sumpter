//! Zero-dependency config.json hot watcher sensitive to atomic parent-dir rename.

use std::path::Path;
use std::time::Duration;

use sha2::{Digest, Sha256};

use super::Engine;

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NodeStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
}

#[cfg(unix)]
impl NodeStamp {
    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
        }
    }
}

#[cfg(not(unix))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NodeStamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
}

#[cfg(not(unix))]
impl NodeStamp {
    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ConfigFileStamp {
    file: NodeStamp,
    parent: Option<NodeStamp>,
}

impl ConfigFileStamp {
    fn capture(config_path: &Path) -> Option<Self> {
        let file = NodeStamp::from_metadata(&std::fs::metadata(config_path).ok()?);
        let parent = config_path
            .parent()
            .and_then(|dir| std::fs::metadata(dir).ok())
            .map(|meta| NodeStamp::from_metadata(&meta));
        Some(Self { file, parent })
    }
}

fn sha256_file(path: &Path) -> Option<[u8; 32]> {
    let bytes = std::fs::read(path).ok()?;
    let digest = Sha256::digest(&bytes);
    let mut out = [0_u8; 32];
    out.copy_from_slice(&digest);
    Some(out)
}

impl Engine {
    /// Watch the configured `config.json` and its parent directory so atomic
    /// temp-file+rename saves trigger `reload_config()` after a 250ms debounce.
    pub fn spawn_config_watcher(&self) {
        let Some(dir) = self.inner.dir.clone() else {
            return;
        };
        let config_path = dir.config_path();
        let engine = self.clone();
        let shutdown = self.inner.shutdown.clone();
        let task_guard = self.track_background_task();
        let handle = tokio::spawn(async move {
            let _task_guard = task_guard;
            let probe_path = config_path.clone();
            let (mut last_stamp, mut last_hash) = tokio::task::spawn_blocking(move || {
                (
                    ConfigFileStamp::capture(&probe_path),
                    sha256_file(&probe_path),
                )
            })
            .await
            .unwrap_or((None, None));

            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                }
                if shutdown.is_cancelled() {
                    break;
                }
                let probe_path = config_path.clone();
                let current_stamp =
                    tokio::task::spawn_blocking(move || ConfigFileStamp::capture(&probe_path))
                        .await
                        .unwrap_or(None);
                if current_stamp.is_none() || current_stamp == last_stamp {
                    continue;
                }
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
                if shutdown.is_cancelled() {
                    break;
                }
                let probe_path = config_path.clone();
                let (settled_stamp, settled_hash) = tokio::task::spawn_blocking(move || {
                    (
                        ConfigFileStamp::capture(&probe_path),
                        sha256_file(&probe_path),
                    )
                })
                .await
                .unwrap_or((None, None));
                last_stamp = settled_stamp;
                if settled_hash.is_none() || settled_hash == last_hash {
                    continue;
                }
                match engine.reload_config().await {
                    Ok(replaced) => {
                        last_hash = settled_hash;
                        tracing::info!(
                            generation = %replaced.generation,
                            warnings = replaced.warnings.len(),
                            "检测到配置文件变更，已完成热重载"
                        );
                    }
                    Err(error) => {
                        last_hash = settled_hash;
                        tracing::warn!("配置文件热重载失败，继续沿用当前内存配置: {error}");
                    }
                }
            }
        });
        self.inner.background_tasks.lock().unwrap().push(handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamp_detects_atomic_temp_rename_replacement() {
        let root = std::env::temp_dir().join(format!("sumpter-watch-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&root).unwrap();
        let cfg = root.join("config.json");
        let tmp = root.join("config.json.tmp");
        std::fs::write(&cfg, br#"{"schemaVersion":7,"value":1}"#).unwrap();
        let before = ConfigFileStamp::capture(&cfg).unwrap();
        let hash_before = sha256_file(&cfg).unwrap();

        std::fs::write(&tmp, br#"{"schemaVersion":7,"value":2}"#).unwrap();
        std::fs::rename(&tmp, &cfg).unwrap();
        let after = ConfigFileStamp::capture(&cfg).unwrap();
        let hash_after = sha256_file(&cfg).unwrap();

        assert_ne!(before, after);
        assert_ne!(hash_before, hash_after);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
