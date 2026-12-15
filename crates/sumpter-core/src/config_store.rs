//! Linux 配置目录与持久化。
//!
//! `config.json` 与 `stats.json` 都属于 daemon。配置严格要求当前 schema；
//! schema v3/v4/v5/v6 会先保留原始备份再原子迁移到 v7。所有含密钥的写入均使用
//! 同目录临时文件、0600 权限和原子 rename。

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::config::{AppConfig, SCHEMA_VERSION};
use crate::events::DiagnosticCaptureSnapshot;

const MIGRATABLE_SCHEMA_V3: u32 = 3;
const MIGRATABLE_SCHEMA_V4: u32 = 4;
const MIGRATABLE_SCHEMA_V5: u32 = 5;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MigrationNotice {
    pub id: String,
    pub from_schema: u32,
    pub to_schema: u32,
    pub backup_file: String,
    pub endpoint_count: usize,
    pub expanded_legacy_passthrough_endpoints: usize,
    pub converted_to_auto_endpoint_ids: Vec<String>,
    pub removed_fields: Vec<String>,
}

#[derive(Debug)]
pub struct ConfigLoadResult {
    pub config: AppConfig,
    pub migration_notice: Option<MigrationNotice>,
}

#[derive(Debug)]
pub struct ConfigInitializeResult {
    pub config: AppConfig,
    pub created: bool,
    pub migration_notice: Option<MigrationNotice>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StickySessionAssignment {
    pub scheduling_group: String,
    pub updated_at: f64,
}

/// Persistent binding for a stateful data-plane resource (Codex Live call or
/// OpenAI Video).  It intentionally contains only routing metadata; tokens,
/// SDP, audio and request bodies never belong on disk.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ResourceBinding {
    pub endpoint_id: String,
    pub model: String,
    pub expires_at: f64,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResourceBindingFile {
    version: u32,
    bindings: HashMap<String, ResourceBinding>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct StickySessionFile {
    version: u32,
    sessions: HashMap<String, StickySessionAssignment>,
}

fn is_affinity_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

const RESOURCE_BINDING_ID_MAX_BYTES: usize = 128;
const RESOURCE_BINDING_FIELD_MAX_BYTES: usize = 256;
const RESOURCE_BINDINGS_PER_KIND_MAX: usize = 256;
const RESOURCE_BINDINGS_COMPACTION_MAX: usize = 1024;
const RESOURCE_BINDINGS_MAX: usize =
    RESOURCE_BINDINGS_PER_KIND_MAX * 2 + RESOURCE_BINDINGS_COMPACTION_MAX;

fn is_resource_binding_key(value: &str) -> bool {
    let Some((kind, id)) = value.split_once(':') else {
        return false;
    };
    match kind {
        "live" | "video" => {
            !id.is_empty()
                && id.len() <= RESOURCE_BINDING_ID_MAX_BYTES
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        }
        "compaction" => is_affinity_id(id),
        _ => false,
    }
}

fn valid_resource_binding_text(value: &str) -> bool {
    let trimmed = value.trim();
    value == trimmed
        && !trimmed.is_empty()
        && trimmed.len() <= RESOURCE_BINDING_FIELD_MAX_BYTES
        && !trimmed.chars().any(char::is_control)
}

fn valid_resource_binding(key: &str, binding: &ResourceBinding) -> bool {
    let model_valid = if key.starts_with("compaction:") {
        binding.model.is_empty() || valid_resource_binding_text(&binding.model)
    } else {
        valid_resource_binding_text(&binding.model)
    };
    key.len() <= 512
        && !key.is_empty()
        && !key.chars().any(char::is_control)
        && is_resource_binding_key(key)
        && valid_resource_binding_text(&binding.endpoint_id)
        && model_valid
        // Expired entries are intentionally accepted here so Engine can load
        // and prune them atomically on startup. Zero/negative/NaN values are
        // never valid persisted timestamps.
        && binding.expires_at.is_finite()
        && binding.expires_at > 0.0
}

fn valid_resource_bindings(bindings: &HashMap<String, ResourceBinding>) -> bool {
    if bindings.len() > RESOURCE_BINDINGS_MAX {
        return false;
    }
    let mut live_count = 0usize;
    let mut video_count = 0usize;
    let mut compaction_count = 0usize;
    for (key, binding) in bindings {
        if !valid_resource_binding(key, binding) {
            return false;
        }
        if key.starts_with("live:") {
            live_count += 1;
        } else if key.starts_with("video:") {
            video_count += 1;
        } else {
            compaction_count += 1;
        }
        if live_count > RESOURCE_BINDINGS_PER_KIND_MAX
            || video_count > RESOURCE_BINDINGS_PER_KIND_MAX
            || compaction_count > RESOURCE_BINDINGS_COMPACTION_MAX
        {
            return false;
        }
    }
    true
}

/// Linux 默认配置目录：`$XDG_CONFIG_HOME/sumpter`，否则 `~/.config/sumpter`。
pub fn default_config_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("sumpter"));
    }
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(".config/sumpter"))
}

#[derive(Debug, Clone)]
pub struct ConfigDir {
    pub root: PathBuf,
    writes: Arc<Mutex<()>>,
}

/// Process-wide exclusive advisory lock for a `ConfigDir` (`sumpterd.lock`).
///
/// Intentionally does not unlink the lock file on drop so concurrent openers
/// always contend on the same inode; closing the descriptor releases the OS
/// lock automatically.
#[derive(Debug)]
pub struct ConfigDirLock {
    _file: std::fs::File,
    path: PathBuf,
}

impl ConfigDirLock {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(unix)]
mod daemon_lock {
    use std::ffi::c_int;
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;

    // LOCK_EX (2) 与 LOCK_NB (4) 在 macOS (Darwin)、Linux glibc 与 Linux musl 上值一致。
    const LOCK_EX: c_int = 2;
    const LOCK_NB: c_int = 4;

    unsafe extern "C" {
        fn flock(fd: c_int, operation: c_int) -> c_int;
    }

    pub(super) fn try_lock_exclusive(file: &File) -> io::Result<bool> {
        loop {
            // SAFETY: `file.as_raw_fd()` 为有效的已打开文件描述符，
            // `LOCK_EX | LOCK_NB` 仅请求进程级非阻塞建议性排他锁。
            let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
            if rc == 0 {
                return Ok(true);
            }
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => return Ok(false),
                _ => return Err(error),
            }
        }
    }
}

#[cfg(not(unix))]
mod daemon_lock {
    use std::fs::File;
    use std::io;

    pub(super) fn try_lock_exclusive(_file: &File) -> io::Result<bool> {
        Ok(true)
    }
}

/// 原子写的提交结果。`Err(io::Error)` 只可能发生在 rename 提交点之前；
/// rename 成功后父目录 fsync 失败必须作为“已提交但耐久性不确定”显式返回。
#[derive(Debug)]
#[must_use]
pub enum PersistOutcome {
    Durable,
    CommittedUncertain { path: PathBuf, source: io::Error },
}

impl PersistOutcome {
    pub fn durability_warning(&self) -> Option<String> {
        match self {
            Self::Durable => None,
            Self::CommittedUncertain { path, source } => Some(format!(
                "{} 已原子提交，但父目录同步失败，断电耐久性不确定: {source}",
                path.display()
            )),
        }
    }
}

impl ConfigDir {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            writes: Arc::new(Mutex::new(())),
        }
    }

    pub fn config_path(&self) -> PathBuf {
        self.root.join("config.json")
    }

    pub fn legacy_keys_path(&self) -> PathBuf {
        self.root.join("keys.json")
    }

    pub fn session_affinity_path(&self) -> PathBuf {
        self.root.join("session_affinity.json")
    }

    pub fn resource_bindings_path(&self) -> PathBuf {
        self.root.join("resource_bindings.json")
    }

    pub fn control_token_path(&self) -> PathBuf {
        self.root.join(".control_token")
    }

    pub fn log_path(&self) -> PathBuf {
        self.root.join("proxy.log")
    }

    pub fn pid_path(&self) -> PathBuf {
        self.root.join("sumpterd.pid")
    }

    pub fn lock_path(&self) -> PathBuf {
        self.root.join("sumpterd.lock")
    }

    pub fn model_catalog_dir(&self) -> PathBuf {
        self.root.join("model-catalog")
    }

    pub fn model_catalog_path(&self, name: &str) -> PathBuf {
        self.model_catalog_dir().join(name)
    }

    fn is_supported_model_catalog_file(name: &str) -> bool {
        matches!(
            name,
            "models.json"
                | "codex_client_models.json"
                | "official_pricing.json"
                | "route_metadata.json"
                | "models_dev.json"
                | "litellm.json"
        )
    }

    pub fn save_model_catalog(&self, name: &str, data: &[u8]) -> io::Result<PersistOutcome> {
        if !Self::is_supported_model_catalog_file(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "不支持的模型目录文件名",
            ));
        }
        let directory = self.model_catalog_dir();
        std::fs::create_dir_all(&directory)?;
        atomic_write(&self.model_catalog_path(name), data)
    }

    pub fn load_model_catalog(&self, name: &str) -> io::Result<Vec<u8>> {
        if !Self::is_supported_model_catalog_file(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "不支持的模型目录文件名",
            ));
        }
        std::fs::read(self.model_catalog_path(name))
    }

    pub fn ensure_exists(&self) -> io::Result<()> {
        std::fs::create_dir_all(&self.root)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.root, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }

    /// 尝试获取配置目录的进程级排他锁；已有实例持有时返回 `Ok(None)`。
    pub fn try_acquire_daemon_lock(&self) -> io::Result<Option<ConfigDirLock>> {
        self.ensure_exists()?;
        let lock_path = self.lock_path();
        let mut options = OpenOptions::new();
        options.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&lock_path)?;
        if !daemon_lock::try_lock_exclusive(&file)? {
            return Ok(None);
        }
        let _ = file.set_len(0);
        let _ = file.seek(SeekFrom::Start(0));
        let _ = writeln!(&file, "{}", std::process::id());
        let _ = file.flush();
        Ok(Some(ConfigDirLock {
            _file: file,
            path: lock_path,
        }))
    }

    /// 在超时时间内轮询等待并获取配置目录的进程级排他锁。
    pub fn acquire_daemon_lock_with_timeout(
        &self,
        timeout: std::time::Duration,
    ) -> io::Result<ConfigDirLock> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Some(lock) = self.try_acquire_daemon_lock()? {
                return Ok(lock);
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!(
                        "配置目录 {} 仍被另一个 sumpterd 实例占用（锁文件 {}），请等待其退出后再启动",
                        self.root.display(),
                        self.lock_path().display()
                    ),
                ));
            }
            let remaining = deadline.saturating_duration_since(now);
            std::thread::sleep(std::time::Duration::from_millis(50).min(remaining));
        }
    }

    /// 加载当前 schema 配置；schema v3/v4/v5/v6 会先备份原始文件并原子迁移到 v7。
    /// 不提前归一化，调用方必须先校验原始值，再执行 `normalized()`，避免负数
    /// 等非法输入在校验前被静默 clamp。
    pub fn load_config(&self) -> Result<AppConfig, ConfigLoadError> {
        self.load_config_with_notice().map(|result| result.config)
    }

    pub fn load_config_with_notice(&self) -> Result<ConfigLoadResult, ConfigLoadError> {
        let path = self.config_path();
        let data = std::fs::read(&path).map_err(|source| ConfigLoadError::Io {
            path: path.clone(),
            source,
        })?;
        let value: Value =
            serde_json::from_slice(&data).map_err(|source| ConfigLoadError::Parse {
                path: path.clone(),
                source,
            })?;
        let version = value.get("schemaVersion").and_then(Value::as_u64);
        if version == Some(u64::from(SCHEMA_VERSION)) {
            validate_current_wire(&value).map_err(|message| ConfigLoadError::Wire {
                path: path.clone(),
                message,
            })?;
            let config = serde_json::from_value::<AppConfig>(value)
                .map_err(|source| ConfigLoadError::Parse { path, source })?;
            return Ok(ConfigLoadResult {
                config,
                migration_notice: None,
            });
        }
        if !matches!(
            version,
            Some(v) if v == u64::from(MIGRATABLE_SCHEMA_V3)
                || v == u64::from(MIGRATABLE_SCHEMA_V4)
                || v == u64::from(MIGRATABLE_SCHEMA_V5) || v == 6
        ) {
            return Err(ConfigLoadError::Schema {
                path,
                found: version,
                expected: SCHEMA_VERSION,
            });
        }
        self.migrate_legacy_config(value, &data, version.unwrap() as u32)
    }

    /// 首次启动时创建 bootstrap；如果只发现旧 `keys.json`，明确拒绝且不读、不迁移、
    /// 不改动旧文件。
    pub fn load_or_initialize_config(&self) -> Result<(AppConfig, bool), ConfigLoadError> {
        self.load_or_initialize_config_with_notice()
            .map(|result| (result.config, result.created))
    }

    pub fn load_or_initialize_config_with_notice(
        &self,
    ) -> Result<ConfigInitializeResult, ConfigLoadError> {
        match self.load_config_with_notice() {
            Ok(result) => Ok(ConfigInitializeResult {
                config: result.config,
                created: false,
                migration_notice: result.migration_notice,
            }),
            Err(ConfigLoadError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                let legacy_path = self.legacy_keys_path();
                match legacy_path.try_exists() {
                    Ok(true) => {
                        return Err(ConfigLoadError::LegacyOnly {
                            legacy_path,
                            config_path: self.config_path(),
                        });
                    }
                    Ok(false) => {}
                    Err(source) => {
                        return Err(ConfigLoadError::LegacyProbe {
                            path: legacy_path,
                            source,
                        });
                    }
                }
                let config = AppConfig::bootstrap().normalized();
                let outcome = self.save_config(&config).map_err(|source| {
                    ConfigLoadError::BootstrapWrite {
                        path: self.config_path(),
                        source,
                    }
                })?;
                if let Some(warning) = outcome.durability_warning() {
                    eprintln!("{warning}");
                }
                Ok(ConfigInitializeResult {
                    config,
                    created: true,
                    migration_notice: None,
                })
            }
            Err(error) => Err(error),
        }
    }

    fn migrate_legacy_config(
        &self,
        mut value: Value,
        original_data: &[u8],
        from_schema: u32,
    ) -> Result<ConfigLoadResult, ConfigLoadError> {
        let path = self.config_path();
        let stamp = migration_stamp();
        let backup_file = format!("config.before-schema-v{SCHEMA_VERSION}-{stamp}.json");
        let backup_path = self.root.join(&backup_file);
        let (endpoint_count, converted_to_auto_endpoint_ids) = match from_schema {
            MIGRATABLE_SCHEMA_V3 => migrate_v3_value(&mut value),
            MIGRATABLE_SCHEMA_V4 => migrate_v4_value(&mut value),
            MIGRATABLE_SCHEMA_V5 | 6 => Ok((0, Vec::new())),
            _ => unreachable!("unsupported migration schema {from_schema}"),
        }
        .map_err(|message| ConfigLoadError::MigrationInvalid {
            path: path.clone(),
            message,
        })?;
        let migrated_global_models =
            migrate_global_models_value(&mut value).map_err(|message| {
                ConfigLoadError::MigrationInvalid {
                    path: path.clone(),
                    message,
                }
            })?;
        let (flattened_endpoint_count, removed_pool_fields) =
            migrate_provider_pools_value(&mut value).map_err(|message| {
                ConfigLoadError::MigrationInvalid {
                    path: path.clone(),
                    message,
                }
            })?;
        let endpoint_count = if flattened_endpoint_count > 0 {
            flattened_endpoint_count
        } else {
            endpoint_count
        };
        validate_current_wire(&value).map_err(|message| ConfigLoadError::MigrationInvalid {
            path: path.clone(),
            message,
        })?;
        let mut migrated_config = serde_json::from_value::<AppConfig>(value).map_err(|source| {
            ConfigLoadError::Parse {
                path: path.clone(),
                source,
            }
        })?;

        migrated_config.migrate_model_groups();
        migrated_config.validate_model_groups().map_err(|message| {
            ConfigLoadError::MigrationInvalid {
                path: path.clone(),
                message,
            }
        })?;

        write_new_owner_only(&backup_path, original_data).map_err(|source| {
            ConfigLoadError::MigrationBackup {
                path: backup_path.clone(),
                source,
            }
        })?;

        // 旧 schema 先解码为当前强类型配置，再重新序列化为 v7。这样只保留当前
        // AppConfig 明确定义的字段，所有不再属于现行 wire 的未知旧字段自然丢弃。
        let mut migrated_data = serde_json::to_vec_pretty(&migrated_config).map_err(|source| {
            ConfigLoadError::Parse {
                path: path.clone(),
                source,
            }
        })?;
        migrated_data.push(b'\n');
        let outcome = atomic_write(&path, &migrated_data).map_err(|source| {
            ConfigLoadError::MigrationWrite {
                path: path.clone(),
                source,
            }
        })?;
        if let Some(warning) = outcome.durability_warning() {
            eprintln!("{warning}");
        }

        let verified = self.load_current_config_without_migration();
        let config = match verified {
            Ok(config) => config,
            Err(verify_error) => {
                let rollback = atomic_write(&path, original_data);
                return Err(ConfigLoadError::MigrationVerify {
                    path,
                    verify_error: verify_error.to_string(),
                    rollback_error: rollback.err().map(|error| error.to_string()),
                });
            }
        };
        let mut removed_fields = match from_schema {
            MIGRATABLE_SCHEMA_V3 => vec![
                "listener.inboundDialectPassthrough".into(),
                "pools[].endpoints[].searchDialect".into(),
            ],
            MIGRATABLE_SCHEMA_V4 => Vec::new(),
            MIGRATABLE_SCHEMA_V5 | 6 => Vec::new(),
            _ => unreachable!("unsupported migration schema {from_schema}"),
        };
        removed_fields.extend(removed_pool_fields);
        if migrated_global_models {
            removed_fields.push("pools[].globalModels".into());
        }
        removed_fields.sort();
        removed_fields.dedup();
        let notice = MigrationNotice {
            id: format!("schema-v{from_schema}-to-v{SCHEMA_VERSION}-{stamp}"),
            from_schema,
            to_schema: SCHEMA_VERSION,
            backup_file,
            endpoint_count,
            expanded_legacy_passthrough_endpoints: converted_to_auto_endpoint_ids.len(),
            converted_to_auto_endpoint_ids,
            removed_fields,
        };
        Ok(ConfigLoadResult {
            config,
            migration_notice: Some(notice),
        })
    }

    fn load_current_config_without_migration(&self) -> Result<AppConfig, ConfigLoadError> {
        let path = self.config_path();
        let data = std::fs::read(&path).map_err(|source| ConfigLoadError::Io {
            path: path.clone(),
            source,
        })?;
        let value: Value =
            serde_json::from_slice(&data).map_err(|source| ConfigLoadError::Parse {
                path: path.clone(),
                source,
            })?;
        let version = value.get("schemaVersion").and_then(Value::as_u64);
        if version != Some(u64::from(SCHEMA_VERSION)) {
            return Err(ConfigLoadError::Schema {
                path,
                found: version,
                expected: SCHEMA_VERSION,
            });
        }
        validate_current_wire(&value).map_err(|message| ConfigLoadError::Wire {
            path: path.clone(),
            message,
        })?;
        serde_json::from_value(value).map_err(|source| ConfigLoadError::Parse { path, source })
    }

    pub fn save_config(&self, config: &AppConfig) -> io::Result<PersistOutcome> {
        let _write = self
            .writes
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        config
            .validate_user_agents()
            .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
        config
            .validate_endpoint_network_settings()
            .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
        let mut data = config
            .to_json_pretty()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        data.push('\n');
        self.ensure_exists()?;
        atomic_write(&self.config_path(), data.as_bytes())
    }

    /// 只持久化稳定 Claude 会话 ID 的 SHA-256 摘要和调度组；不落原始 session ID。
    pub fn load_session_affinity(&self) -> io::Result<HashMap<String, StickySessionAssignment>> {
        let path = self.session_affinity_path();
        let data = match std::fs::read_to_string(&path) {
            Ok(data) => data,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(HashMap::new()),
            Err(error) => return Err(error),
        };
        let envelope: serde_json::Value = serde_json::from_str(&data)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let version = envelope.get("version").and_then(serde_json::Value::as_u64);
        if version == Some(1) {
            // v1 使用 MD5/旧命名空间，不能安全迁移到复合键；冷启动重分配一次。
            return Ok(HashMap::new());
        }
        let file: StickySessionFile = serde_json::from_value(envelope)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if file.version != 2
            || file.sessions.iter().any(|(key, assignment)| {
                !is_affinity_id(key)
                    || assignment.scheduling_group.trim().is_empty()
                    || !assignment.updated_at.is_finite()
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "session_affinity.json v2 格式无效",
            ));
        }
        Ok(file.sessions)
    }

    pub fn save_session_affinity(
        &self,
        sessions: &HashMap<String, StickySessionAssignment>,
    ) -> io::Result<()> {
        let mut data = serde_json::to_vec_pretty(&StickySessionFile {
            version: 2,
            sessions: sessions.clone(),
        })
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        data.push(b'\n');
        self.ensure_exists()?;
        atomic_write(&self.session_affinity_path(), &data).map(|_| ())
    }

    /// Load short-lived Live/Video routing bindings. Missing files are an
    /// empty set; malformed files are surfaced so the caller can refuse to
    /// overwrite the user's last known-good snapshot.
    pub fn load_resource_bindings(&self) -> io::Result<HashMap<String, ResourceBinding>> {
        let path = self.resource_bindings_path();
        let data = match std::fs::read_to_string(&path) {
            Ok(data) => data,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(HashMap::new());
            }
            Err(error) => return Err(error),
        };
        let file: ResourceBindingFile = serde_json::from_str(&data)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if file.version != 1 || !valid_resource_bindings(&file.bindings) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "resource_bindings.json v1 格式无效",
            ));
        }
        Ok(file.bindings)
    }

    pub fn save_resource_bindings(
        &self,
        bindings: &HashMap<String, ResourceBinding>,
    ) -> io::Result<PersistOutcome> {
        if !valid_resource_bindings(bindings) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "resource_bindings.json v1 格式无效",
            ));
        }
        let mut data = serde_json::to_vec_pretty(&ResourceBindingFile {
            version: 1,
            bindings: bindings.clone(),
        })
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        data.push(b'\n');
        self.ensure_exists()?;
        atomic_write(&self.resource_bindings_path(), &data)
    }

    /// Read or generate the local control token used by platform adapters.
    pub fn ensure_control_token(&self) -> io::Result<String> {
        let path = self.control_token_path();
        if let Ok(existing) = std::fs::read_to_string(&path) {
            let trimmed = existing.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_string());
            }
        }
        let mut bytes = [0u8; 16];
        {
            use rand::RngCore;
            rand::rng().fill_bytes(&mut bytes);
        }
        let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        self.ensure_exists()?;
        atomic_write(&path, token.as_bytes()).map(|_| ())?;
        Ok(token)
    }

    /// 删除诊断捕获快照（只处理固定文件名，不扫描其他路径）。
    pub fn remove_diagnostic_capture(&self) -> io::Result<bool> {
        let path = self.root.join("diagnostic_capture.json");
        match std::fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn load_diagnostic_capture(&self) -> io::Result<DiagnosticCaptureSnapshot> {
        let path = self.root.join("diagnostic_capture.json");
        match std::fs::read_to_string(&path) {
            Ok(data) => serde_json::from_str(&data).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("diagnostic_capture.json 格式无效: {e}"),
                )
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Ok(DiagnosticCaptureSnapshot::default())
            }
            Err(e) => Err(e),
        }
    }

    pub fn save_diagnostic_capture(
        &self,
        snapshot: &DiagnosticCaptureSnapshot,
    ) -> io::Result<PersistOutcome> {
        self.ensure_exists()?;
        atomic_write_with(&self.root.join("diagnostic_capture.json"), |file| {
            let mut writer = io::BufWriter::with_capacity(64 * 1024, file);
            serde_json::to_writer_pretty(&mut writer, snapshot)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            writer.write_all(b"\n")?;
            writer.flush()
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigLoadError {
    #[error("读取配置失败 {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("解析配置失败 {path}: {source}")]
    Parse {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("配置 {path} 的 schema v7 wire 无效: {message}")]
    Wire { path: PathBuf, message: String },
    #[error("配置 {path} 的 schemaVersion 必须显式为 {expected}，当前为 {found:?}")]
    Schema {
        path: PathBuf,
        found: Option<u64>,
        expected: u32,
    },
    #[error(
        "发现旧配置 {legacy_path}，但缺少 {config_path}；Linux Rust 版不读取或迁移 keys.json，请先提供 schema v3/v4 config.json"
    )]
    LegacyOnly {
        legacy_path: PathBuf,
        config_path: PathBuf,
    },
    #[error("检查旧配置失败 {path}: {source}；为避免误判为空目录，不创建 bootstrap")]
    LegacyProbe { path: PathBuf, source: io::Error },
    #[error("创建 bootstrap 配置失败 {path}: {source}")]
    BootstrapWrite { path: PathBuf, source: io::Error },
    #[error("旧 schema 配置 {path} 无法迁移: {message}")]
    MigrationInvalid { path: PathBuf, message: String },
    #[error("创建 schema 迁移备份失败 {path}: {source}")]
    MigrationBackup { path: PathBuf, source: io::Error },
    #[error("写入 schema v7 配置失败 {path}: {source}")]
    MigrationWrite { path: PathBuf, source: io::Error },
    #[error("schema v7 配置 {path} 写入后验证失败: {verify_error}; 回滚错误: {rollback_error:?}")]
    MigrationVerify {
        path: PathBuf,
        verify_error: String,
        rollback_error: Option<String>,
    },
}

pub fn validate_config_wire(value: &Value) -> Result<(), String> {
    validate_current_wire_secrets(value, false)
}

fn validate_current_wire(value: &Value) -> Result<(), String> {
    validate_current_wire_secrets(value, true)
}

fn validate_current_wire_secrets(value: &Value, require_secrets: bool) -> Result<(), String> {
    let root = value
        .as_object()
        .ok_or_else(|| "配置根节点必须是对象".to_string())?;
    if root.get("schemaVersion").and_then(Value::as_u64) != Some(u64::from(SCHEMA_VERSION)) {
        return Err(format!("schemaVersion 必须显式为 {SCHEMA_VERSION}"));
    }
    if root
        .get("listener")
        .and_then(Value::as_object)
        .is_some_and(|listener| listener.contains_key("inboundDialectPassthrough"))
    {
        return Err("schema v7 不允许 listener.inboundDialectPassthrough".into());
    }
    if let Some(value) = root.get("modelCatalog") {
        let settings: crate::config::ModelCatalogSettings =
            serde_json::from_value(value.clone())
                .map_err(|error| format!("modelCatalog 格式无效: {error}"))?;
        settings.validate()?;
    }
    if let Some(value) = root.get("requestPolicy") {
        let policy: crate::request_policy::RequestPolicy = serde_json::from_value(value.clone())
            .map_err(|error| format!("requestPolicy 格式无效: {error}"))?;
        policy.validate_security_limits()?;
    }
    if let Some(listener) = root.get("listener") {
        // 非法 CIDR 在加载与保存时就拒绝,而不是等到首个请求悄悄匹配失败。
        let listener: crate::config::ListenerConfig = serde_json::from_value(listener.clone())
            .map_err(|error| format!("listener 格式无效: {error}"))?;
        listener.validate_cidr_lists()?;
        listener.validate_tls()?;
        listener.validate_inbound_tokens(require_secrets)?;
    }
    if root.contains_key("pools") {
        return Err("schema v7 不允许 pools；请先完成 Provider 候选迁移".into());
    }
    let endpoints = match root.get("endpoints") {
        None => &[][..],
        Some(value) => value
            .as_array()
            .ok_or_else(|| "endpoints 必须是数组".to_string())?,
    };
    for (endpoint_index, endpoint) in endpoints.iter().enumerate() {
        for mapping in endpoint
            .get("mappings")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(value) = mapping.get("metadataOverrides").filter(|v| !v.is_null()) {
                serde_json::from_value::<crate::config::ModelParameters>(value.clone())
                    .map_err(|e| format!("模型参数无效: {e}"))?
                    .validate()?;
            }
            if let Some(id) = mapping.get("metadataModel").and_then(Value::as_str)
                && (id.trim().is_empty() || id.len() > 256 || id.contains(char::is_control))
            {
                return Err("规范型号无效".into());
            }
        }
        if endpoint.get("searchDialect").is_some() {
            return Err(format!(
                "endpoints[{endpoint_index}] 不允许遗留 searchDialect；WebSearch 能力由目标协议决定"
            ));
        }
        if endpoint.get("protocols").is_some() {
            return Err(format!(
                "endpoints[{endpoint_index}] 不允许 protocols 数组，请使用单值 protocol"
            ));
        }
        let protocol = endpoint
            .get("protocol")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("endpoints[{endpoint_index}].protocol 必须显式存在"))?;
        if !matches!(
            protocol,
            "auto" | "anthropic" | "openai" | "openai-responses" | "gemini"
        ) {
            return Err(format!(
                "endpoints[{endpoint_index}].protocol 无效: {protocol}"
            ));
        }
        if let Some(value) = endpoint.get("userAgent") {
            let settings: crate::config::UserAgentSettings = serde_json::from_value(value.clone())
                .map_err(|_| format!("endpoints[{endpoint_index}].userAgent 格式无效"))?;
            settings
                .validate()
                .map_err(|message| format!("endpoints[{endpoint_index}].{message}"))?;
        }
        if let Some(resolve_ip) = endpoint.get("resolveIP").and_then(Value::as_str)
            && !resolve_ip.trim().is_empty()
            && resolve_ip.trim().parse::<std::net::IpAddr>().is_err()
        {
            return Err(format!(
                "endpoints[{endpoint_index}].resolveIP 不是合法 IP 地址"
            ));
        }
        if let Some(proxy_url) = endpoint.get("proxyURL").and_then(Value::as_str) {
            crate::config::validate_proxy_url(proxy_url)
                .map_err(|err| format!("endpoints[{endpoint_index}].{err}"))?;
        }
        if let Some(headers_val) = endpoint.get("customHeaders").filter(|v| !v.is_null()) {
            let headers: std::collections::BTreeMap<String, String> =
                serde_json::from_value(headers_val.clone())
                    .map_err(|_| format!("endpoints[{endpoint_index}].customHeaders 格式无效"))?;
            crate::config::validate_custom_headers(&headers)
                .map_err(|err| format!("endpoints[{endpoint_index}].{err}"))?;
        }
    }
    if let Some(rules) = root.get("featureRules").and_then(Value::as_array) {
        for (index, rule) in rules.iter().enumerate() {
            if rule
                .get("target")
                .and_then(Value::as_object)
                .is_some_and(|target| {
                    target.contains_key("poolID") || target.contains_key("poolId")
                })
            {
                return Err(format!(
                    "featureRules[{index}].target 不允许 poolID；请使用 endpointID"
                ));
            }
        }
    }
    if root.contains_key("modelGroups") {
        if root.get("modelGroups").is_some_and(Value::is_null) {
            return Err("modelGroups 必须是数组；省略该字段才表示兼容旧扁平路由".into());
        }
        let config: AppConfig =
            serde_json::from_value(value.clone()).map_err(|e| format!("配置格式无效: {e}"))?;
        config.validate_model_groups()?;
    }
    Ok(())
}

/// 将 schema v5 及更早版本的池壳一次性展平为 Provider 候选序列。
/// 迁移只改变结构和旧池优先级，不按名称、地址或 ID 重新排序入口。
fn migrate_provider_pools_value(value: &mut Value) -> Result<(usize, Vec<String>), String> {
    let root = value
        .as_object_mut()
        .ok_or_else(|| "配置根节点必须是对象".to_string())?;
    let Some(pools_value) = root.remove("pools") else {
        let endpoint_count = root
            .get("endpoints")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if !root.contains_key("endpoints") {
            root.insert("endpoints".into(), Value::Array(Vec::new()));
        }
        root.insert(
            "schemaVersion".into(),
            Value::Number(serde_json::Number::from(SCHEMA_VERSION)),
        );
        return Ok((endpoint_count, Vec::new()));
    };
    let pools = pools_value
        .as_array()
        .ok_or_else(|| "pools 必须是数组".to_string())?;
    let mut order: Vec<usize> = (0..pools.len()).collect();
    if let Some(primary) = pools.iter().position(|pool| {
        pool.get("role").and_then(Value::as_str) == Some("primary")
            || pool.get("id").and_then(Value::as_str) == Some("primary")
    }) {
        order.swap(0, primary);
    }
    let mut flattened = Vec::new();
    let mut base_max_priority: i64 = 0;
    let mut first_pool = true;
    let mut removed = vec![
        "pools".to_string(),
        "featureRules[].target.poolID".to_string(),
    ];
    for pool_index in order {
        let pool = pools
            .get(pool_index)
            .and_then(Value::as_object)
            .ok_or_else(|| format!("pools[{pool_index}] 必须是对象"))?;
        let endpoints = pool
            .get("endpoints")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("pools[{pool_index}].endpoints 必须是数组"))?;
        let mut next_priority = base_max_priority.saturating_add(10);
        for endpoint in endpoints {
            let mut endpoint = endpoint.clone();
            let object = endpoint
                .as_object_mut()
                .ok_or_else(|| format!("pools[{pool_index}].endpoints 必须是对象数组"))?;
            if !first_pool {
                object.insert(
                    "priority".into(),
                    Value::Number(serde_json::Number::from(next_priority)),
                );
                next_priority = next_priority.saturating_add(1);
            }
            flattened.push(endpoint);
        }
        if first_pool {
            base_max_priority = flattened
                .iter()
                .filter_map(|endpoint| endpoint.get("priority").and_then(Value::as_i64))
                .max()
                .unwrap_or(0);
            first_pool = false;
        } else if next_priority > base_max_priority {
            base_max_priority = next_priority;
        }
    }
    if let Some(rules) = root.get_mut("featureRules").and_then(Value::as_array_mut) {
        for rule in rules {
            if let Some(target) = rule.get_mut("target").and_then(Value::as_object_mut)
                && (target.remove("poolID").is_some() || target.remove("poolId").is_some())
            {
                removed.push("featureRules[].target.poolID".to_string());
            }
        }
    }
    root.insert("endpoints".into(), Value::Array(flattened.clone()));
    root.insert(
        "schemaVersion".into(),
        Value::Number(serde_json::Number::from(SCHEMA_VERSION)),
    );
    Ok((flattened.len(), removed))
}

/// schema v5 仍可能被旧版本写入池级 `globalModels`。只在配置文件读取时执行一次
/// 迁移；转换完成后立即删掉旧字段，运行时模型和路由不再认识它。
fn migrate_global_models_value(value: &mut Value) -> Result<bool, String> {
    let root = value
        .as_object_mut()
        .ok_or_else(|| "配置根节点必须是对象".to_string())?;
    let Some(pools_value) = root.get_mut("pools") else {
        return Ok(false);
    };
    let pools = pools_value
        .as_array_mut()
        .ok_or_else(|| "pools 必须是数组".to_string())?;
    let mut changed = false;
    for (pool_index, pool) in pools.iter_mut().enumerate() {
        let pool = pool
            .as_object_mut()
            .ok_or_else(|| format!("pools[{pool_index}] 必须是对象"))?;
        let Some(global_value) = pool.remove("globalModels") else {
            continue;
        };
        changed = true;
        let rules = global_value
            .as_array()
            .ok_or_else(|| format!("pools[{pool_index}].globalModels 必须是数组"))?;
        let mappings: Vec<Value> = rules
            .iter()
            .enumerate()
            .map(|(rule_index, rule)| {
                let rule = rule.as_object().ok_or_else(|| {
                    format!("pools[{pool_index}].globalModels[{rule_index}] 必须是对象")
                })?;
                let pattern = rule
                    .get("pattern")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        format!(
                            "pools[{pool_index}].globalModels[{rule_index}].pattern 必须是非空字符串"
                        )
                    })?;
                Ok(serde_json::json!({
                    "clientPattern": pattern,
                    "context": rule
                        .get("context")
                        .cloned()
                        .unwrap_or_else(|| Value::String("standard".into())),
                    "thinking": rule
                        .get("thinking")
                        .cloned()
                        .unwrap_or_else(|| Value::String("adaptive".into())),
                    "upstreamModel": ""
                }))
            })
            .collect::<Result<_, String>>()?;
        let Some(endpoints_value) = pool.get_mut("endpoints") else {
            continue;
        };
        let endpoints = endpoints_value
            .as_array_mut()
            .ok_or_else(|| format!("pools[{pool_index}].endpoints 必须是数组"))?;
        for (endpoint_index, endpoint) in endpoints.iter_mut().enumerate() {
            let endpoint = endpoint.as_object_mut().ok_or_else(|| {
                format!("pools[{pool_index}].endpoints[{endpoint_index}] 必须是对象")
            })?;
            let has_explicit_mappings = match endpoint.get("mappings") {
                None | Some(Value::Null) => false,
                Some(Value::Array(items)) => !items.is_empty(),
                Some(_) => {
                    return Err(format!(
                        "pools[{pool_index}].endpoints[{endpoint_index}].mappings 必须是数组"
                    ));
                }
            };
            if !has_explicit_mappings {
                endpoint.insert("mappings".into(), Value::Array(mappings.clone()));
            }
        }
    }
    Ok(changed)
}

fn migrate_v3_value(value: &mut Value) -> Result<(usize, Vec<String>), String> {
    let root = value
        .as_object_mut()
        .ok_or_else(|| "配置根节点必须是对象".to_string())?;
    let legacy_passthrough = match root.get_mut("listener") {
        Some(listener) => {
            let listener = listener
                .as_object_mut()
                .ok_or_else(|| "listener 必须是对象".to_string())?;
            match listener.remove("inboundDialectPassthrough") {
                None => false,
                Some(raw) => raw
                    .as_bool()
                    .ok_or_else(|| "listener.inboundDialectPassthrough 必须是布尔值".to_string())?,
            }
        }
        None => false,
    };
    let mut endpoint_count = 0usize;
    let mut converted_to_auto_endpoint_ids = Vec::new();
    if let Some(pools_value) = root.get_mut("pools") {
        let pools = pools_value
            .as_array_mut()
            .ok_or_else(|| "schema v3 pools 必须是数组".to_string())?;
        for (pool_index, pool) in pools.iter_mut().enumerate() {
            let Some(endpoints_value) = pool.get_mut("endpoints") else {
                continue;
            };
            let endpoints = endpoints_value
                .as_array_mut()
                .ok_or_else(|| format!("pools[{pool_index}].endpoints 必须是数组"))?;
            for (endpoint_index, endpoint) in endpoints.iter_mut().enumerate() {
                let endpoint = endpoint.as_object_mut().ok_or_else(|| {
                    format!("pools[{pool_index}].endpoints[{endpoint_index}] 必须是对象")
                })?;
                endpoint.remove("searchDialect");
                if let Some(protocol) = endpoint.get("protocol") {
                    let protocol = protocol.as_str().ok_or_else(|| {
                        format!(
                            "pools[{pool_index}].endpoints[{endpoint_index}].protocol 必须是字符串"
                        )
                    })?;
                    if !matches!(protocol, "anthropic" | "openai" | "openai-responses") {
                        return Err(format!(
                            "pools[{pool_index}].endpoints[{endpoint_index}].protocol 不是有效的 schema v3 协议: {protocol}"
                        ));
                    }
                }
                endpoint_count += 1;
                if legacy_passthrough {
                    let endpoint_id = endpoint
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("pool-{pool_index}-endpoint-{endpoint_index}"));
                    endpoint.insert("protocol".into(), Value::String("auto".into()));
                    converted_to_auto_endpoint_ids.push(endpoint_id);
                } else if !endpoint.contains_key("protocol") {
                    endpoint.insert("protocol".into(), Value::String("anthropic".into()));
                }
            }
        }
    }
    root.insert(
        "schemaVersion".into(),
        Value::Number(serde_json::Number::from(SCHEMA_VERSION)),
    );
    Ok((endpoint_count, converted_to_auto_endpoint_ids))
}

fn migrate_v4_value(value: &mut Value) -> Result<(usize, Vec<String>), String> {
    let root = value
        .as_object_mut()
        .ok_or_else(|| "配置根节点必须是对象".to_string())?;
    let mut endpoint_count = 0usize;
    if let Some(pools_value) = root.get_mut("pools") {
        let pools = pools_value
            .as_array_mut()
            .ok_or_else(|| "schema v4 pools 必须是数组".to_string())?;
        for (pool_index, pool) in pools.iter_mut().enumerate() {
            let Some(endpoints_value) = pool.get_mut("endpoints") else {
                continue;
            };
            let endpoints = endpoints_value
                .as_array_mut()
                .ok_or_else(|| format!("pools[{pool_index}].endpoints 必须是数组"))?;
            for (endpoint_index, endpoint) in endpoints.iter().enumerate() {
                endpoint.as_object().ok_or_else(|| {
                    format!("pools[{pool_index}].endpoints[{endpoint_index}] 必须是对象")
                })?;
                endpoint_count += 1;
            }
        }
    }
    root.insert(
        "schemaVersion".into(),
        Value::Number(serde_json::Number::from(SCHEMA_VERSION)),
    );
    Ok((endpoint_count, Vec::new()))
}

fn migration_stamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos().to_string())
        .unwrap_or_else(|_| "0".into())
}

fn write_new_owner_only(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    set_owner_only(path)?;
    file.write_all(data)?;
    file.sync_all()?;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "备份文件缺少父目录"))?;
    std::fs::File::open(parent)?.sync_all()
}

fn atomic_write(path: &Path, data: &[u8]) -> io::Result<PersistOutcome> {
    atomic_write_with(path, |file| file.write_all(data))
}

fn atomic_write_with(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
) -> io::Result<PersistOutcome> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("sumpter-data");
    let tmp = path.with_file_name(format!(
        ".{file_name}.{}.{:032x}.tmp",
        std::process::id(),
        rand::random::<u128>()
    ));
    // Only remove a temporary file after this writer has successfully created it.
    // create_new also rejects symlinks and never truncates another writer's inode.
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    let prepare_result = (|| {
        set_owner_only(&tmp)?;
        write(&mut file)?;
        file.sync_all()?;
        drop(file);
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "目标文件缺少父目录"))?;
        let directory = std::fs::File::open(parent)?;
        Ok(directory)
    })();
    let directory = match prepare_result {
        Ok(directory) => directory,
        Err(error) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(error);
        }
    };
    if let Err(error) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error);
    }
    match directory.sync_all() {
        Ok(()) => Ok(PersistOutcome::Durable),
        Err(source) => Ok(PersistOutcome::CommittedUncertain {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn set_owner_only(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ContextMode;
    use serde_json::json;

    fn temp_dir(tag: &str) -> ConfigDir {
        let root =
            std::env::temp_dir().join(format!("sumpter-linux-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        ConfigDir::new(root)
    }

    #[test]
    fn streamed_atomic_write_failure_preserves_previous_snapshot() {
        let dir = temp_dir("streamed-write-failure");
        dir.ensure_exists().unwrap();
        let snapshot = DiagnosticCaptureSnapshot::default();
        assert!(
            dir.save_diagnostic_capture(&snapshot)
                .unwrap()
                .durability_warning()
                .is_none()
        );
        let path = dir.root.join("diagnostic_capture.json");
        let original = std::fs::read(&path).unwrap();
        let result = atomic_write_with(&path, |file| {
            file.write_all(b"incomplete replacement")?;
            Err(io::Error::other("synthetic write failure"))
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(dir.load_diagnostic_capture().unwrap(), snapshot);
        assert_eq!(std::fs::read_dir(&dir.root).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir.root).unwrap();
    }

    #[test]
    fn concurrent_atomic_writers_never_share_a_temporary_inode() {
        let dir = temp_dir("concurrent-writes");
        dir.ensure_exists().unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let writers = (0..4)
            .map(|index| {
                // Independent handles exercise atomic-write uniqueness in addition to clone locking.
                let dir = ConfigDir::new(dir.root.clone());
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let mut config = AppConfig::bootstrap().normalized();
                    config.listener.auth_token =
                        format!("synthetic-{index}-{}", "x".repeat(16384 * (index + 1)));
                    for _ in 0..20 {
                        barrier.wait();
                        let outcome = dir.save_config(&config).unwrap();
                        assert!(outcome.durability_warning().is_none());
                        let bytes = std::fs::read(dir.config_path()).unwrap();
                        let _: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                    }
                })
            })
            .collect::<Vec<_>>();
        for writer in writers {
            writer.join().unwrap();
        }
        assert!(std::fs::read_dir(&dir.root).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        }));
        std::fs::remove_dir_all(&dir.root).unwrap();
    }

    #[test]
    fn bootstrap_uses_current_schema_and_owner_only() {
        let dir = temp_dir("bootstrap");
        let (config, created) = dir.load_or_initialize_config().unwrap();
        assert!(created);
        assert_eq!(config.schema_version, SCHEMA_VERSION);
        assert_eq!(dir.load_config().unwrap(), config);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.config_path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn legacy_only_is_rejected_without_touching_it() {
        let dir = temp_dir("legacy");
        dir.ensure_exists().unwrap();
        std::fs::write(dir.legacy_keys_path(), "legacy-content").unwrap();
        assert!(matches!(
            dir.load_or_initialize_config(),
            Err(ConfigLoadError::LegacyOnly { .. })
        ));
        assert_eq!(
            std::fs::read_to_string(dir.legacy_keys_path()).unwrap(),
            "legacy-content"
        );
        assert!(!dir.config_path().exists());
    }

    #[test]
    fn missing_or_unsupported_schema_is_rejected() {
        let dir = temp_dir("schema");
        dir.ensure_exists().unwrap();
        std::fs::write(dir.config_path(), "{}").unwrap();
        assert!(matches!(
            dir.load_config(),
            Err(ConfigLoadError::Schema { found: None, .. })
        ));
        std::fs::write(dir.config_path(), r#"{"schemaVersion":2}"#).unwrap();
        assert!(matches!(
            dir.load_config(),
            Err(ConfigLoadError::Schema { found: Some(2), .. })
        ));
    }

    #[test]
    fn v3_passthrough_true_converts_every_endpoint_to_auto() {
        let mut value = json!({
            "schemaVersion": 3,
            "listener": {"inboundDialectPassthrough": true},
            "pools": [{
                "id": "primary",
                "endpoints": [
                    {"id": "a", "protocol": "anthropic"},
                    {"id": "b", "protocol": "openai", "searchDialect": "openai"},
                    {"id": "c", "protocol": "openai-responses"}
                ]
            }]
        });

        let (endpoint_count, converted) = migrate_v3_value(&mut value).unwrap();

        assert_eq!(endpoint_count, 3);
        assert_eq!(converted, vec!["a", "b", "c"]);
        assert_eq!(value["schemaVersion"], json!(SCHEMA_VERSION));
        assert!(value["listener"].get("inboundDialectPassthrough").is_none());
        assert_eq!(value["pools"][0]["endpoints"][0]["protocol"], "auto");
        assert_eq!(value["pools"][0]["endpoints"][1]["protocol"], "auto");
        assert_eq!(value["pools"][0]["endpoints"][2]["protocol"], "auto");
        assert!(
            value["pools"][0]["endpoints"][1]
                .get("searchDialect")
                .is_none()
        );
    }

    #[test]
    fn v3_passthrough_false_or_missing_preserves_protocol_and_defaults_missing_to_anthropic() {
        for listener in [json!({"inboundDialectPassthrough": false}), json!({})] {
            let mut value = json!({
                "schemaVersion": 3,
                "listener": listener,
                "pools": [{
                    "id": "primary",
                    "endpoints": [
                        {"id": "a", "protocol": "openai"},
                        {"id": "b"}
                    ]
                }]
            });

            let (_, converted) = migrate_v3_value(&mut value).unwrap();

            assert!(converted.is_empty());
            assert_eq!(value["pools"][0]["endpoints"][0]["protocol"], "openai");
            assert_eq!(value["pools"][0]["endpoints"][1]["protocol"], "anthropic");
        }
    }

    #[test]
    fn v4_migration_writes_v5() {
        let mut value = json!({
            "schemaVersion": 4,
            "listener": {},
            "pools": [{
                "id": "primary",
                "endpoints": [{
                    "id": "a",
                    "protocol": "auto"
                }]
            }]
        });

        let (endpoint_count, converted) = migrate_v4_value(&mut value).unwrap();

        assert_eq!(endpoint_count, 1);
        assert!(converted.is_empty());
        assert_eq!(value["schemaVersion"], json!(SCHEMA_VERSION));
        migrate_provider_pools_value(&mut value).unwrap();
        assert!(validate_config_wire(&value).is_ok());
    }

    #[test]
    fn v6_file_migration_preserves_settings_and_does_not_repeat() {
        let dir = temp_dir("schema-v6-model-groups");
        dir.ensure_exists().unwrap();
        let original = json!({
            "schemaVersion": 6, "retry": {"max500Retries": 3, "failoverOn500": false},
            "endpoints": [{"id":"a", "protocol":"auto", "baseURL":"https://example.invalid",
                "priority":7, "stickyGroup":"existing", "mappings":[{"clientPattern":"gpt-*", "effort":"high"}]}]
        });
        let bytes = serde_json::to_vec_pretty(&original).unwrap();
        std::fs::write(dir.config_path(), &bytes).unwrap();
        let first = dir.load_config_with_notice().unwrap();
        let notice = first.migration_notice.unwrap();
        assert_eq!(notice.endpoint_count, 1);
        assert_eq!(
            std::fs::read(dir.root.join(notice.backup_file)).unwrap(),
            bytes
        );
        assert_eq!(first.config.retry.max_500_retries, 3);
        assert!(!first.config.retry.failover_on_500);
        let groups = first.config.model_groups.as_ref().unwrap();
        assert_eq!(groups[0].bindings[0].priority, 7);
        assert_eq!(groups[0].models, ["gpt-*"]);
        assert_eq!(
            first.config.endpoints[0].sticky_group.as_deref(),
            Some("existing")
        );
        assert!(
            dir.load_config_with_notice()
                .unwrap()
                .migration_notice
                .is_none()
        );
    }

    #[test]
    fn flatten_without_pools_reports_existing_endpoint_count() {
        let mut value = json!({
            "schemaVersion": 6,
            "listener": {},
            "endpoints": [{"id": "a"}, {"id": "b"}]
        });
        let (count, removed) = migrate_provider_pools_value(&mut value).unwrap();
        assert_eq!(count, 2);
        assert!(removed.is_empty());
        assert_eq!(value["schemaVersion"], json!(SCHEMA_VERSION));
    }

    #[test]
    fn current_wire_requires_explicit_four_state_protocol_and_rejects_legacy_switch() {
        let mut value = json!({
            "schemaVersion": SCHEMA_VERSION,
            "listener": {},
            "endpoints": [{"id": "a", "protocol": "auto"}]
        });
        assert!(validate_config_wire(&value).is_ok());

        value["endpoints"][0]
            .as_object_mut()
            .unwrap()
            .remove("protocol");
        assert!(
            validate_config_wire(&value)
                .unwrap_err()
                .contains("必须显式存在")
        );

        value["endpoints"][0]["protocol"] = json!("invalid");
        assert!(
            validate_config_wire(&value)
                .unwrap_err()
                .contains("protocol 无效")
        );

        value["endpoints"][0]["protocol"] = json!("auto");
        value["endpoints"][0]["protocols"] = json!(["anthropic"]);
        assert!(
            validate_config_wire(&value)
                .unwrap_err()
                .contains("不允许 protocols 数组")
        );
        value["endpoints"][0]
            .as_object_mut()
            .unwrap()
            .remove("protocols");
        value["listener"]["inboundDialectPassthrough"] = json!(true);
        assert!(
            validate_config_wire(&value)
                .unwrap_err()
                .contains("不允许 listener.inboundDialectPassthrough")
        );
        value["listener"]
            .as_object_mut()
            .unwrap()
            .remove("inboundDialectPassthrough");
        // 两组 CIDR 列表在 wire 层就校验;省略 trustedProxyCIDRs 等于空列表。
        value["listener"]["trustedProxyCIDRs"] = json!(["10.0.0.0/8", "::1"]);
        assert!(validate_config_wire(&value).is_ok());
        value["listener"]["trustedProxyCIDRs"] = json!(["10.0.0.0/8", "proxy.example"]);
        assert!(
            validate_config_wire(&value)
                .unwrap_err()
                .contains("无效 trustedProxyCIDR: proxy.example")
        );
        value["listener"]["trustedProxyCIDRs"] = json!("10.0.0.0/8");
        assert!(
            validate_config_wire(&value)
                .unwrap_err()
                .contains("listener 格式无效")
        );
        value["listener"]
            .as_object_mut()
            .unwrap()
            .remove("trustedProxyCIDRs");
        value["listener"]["allowedCIDRs"] = json!(["10.0.0.0/99"]);
        assert!(
            validate_config_wire(&value)
                .unwrap_err()
                .contains("无效 allowedCIDR: 10.0.0.0/99")
        );
        value["listener"]
            .as_object_mut()
            .unwrap()
            .remove("allowedCIDRs");
        value["endpoints"][0]["searchDialect"] = json!("openai");
        assert!(
            validate_config_wire(&value)
                .unwrap_err()
                .contains("不允许遗留 searchDialect")
        );
        value["endpoints"][0]
            .as_object_mut()
            .unwrap()
            .remove("searchDialect");
    }

    #[test]
    fn v3_file_migration_keeps_owner_only_backup_and_is_idempotent() {
        let dir = temp_dir("schema-v5-migration");
        dir.ensure_exists().unwrap();
        let original = json!({
            "schemaVersion": 3,
            "featureRules": [],
            "listener": {
                "allowedCIDRs": [],
                "authToken": "test-secret",
                "host": "127.0.0.1",
                "inboundDialectPassthrough": true,
                "port": 57878
            },
            "pools": [{
                "endpoints": [{
                    "apiKey": "endpoint-secret",
                    "baseURL": "https://example.invalid",
                    "enabled": true,
                    "id": "provider-a",
                    "mappings": [],
                    "name": "Provider A",
                    "obsoleteEndpointOption": true,
                    "pinnedIPExclusive": false,
                    "pinnedIPs": [],
                    "protocol": "anthropic"
                }],
                "globalModels": [],
                "id": "primary",
                "name": "Provider",
                "role": "primary"
            }],
            "retry": {}
        });
        let original_data = serde_json::to_vec_pretty(&original).unwrap();
        std::fs::write(dir.config_path(), &original_data).unwrap();

        let first = dir.load_config_with_notice().unwrap();
        let notice = first.migration_notice.unwrap();
        assert_eq!(notice.converted_to_auto_endpoint_ids, vec!["provider-a"]);
        let backup_path = dir.root.join(&notice.backup_file);
        assert_eq!(std::fs::read(&backup_path).unwrap(), original_data);
        let migrated: Value =
            serde_json::from_slice(&std::fs::read(dir.config_path()).unwrap()).unwrap();
        assert_eq!(migrated["endpoints"][0]["protocol"], "auto");
        assert!(
            migrated["listener"]
                .get("inboundDialectPassthrough")
                .is_none()
        );
        assert!(
            migrated["endpoints"][0]
                .get("obsoleteEndpointOption")
                .is_none()
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&backup_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(dir.config_path())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        let second = dir.load_config_with_notice().unwrap();
        assert!(second.migration_notice.is_none());
        let backups = std::fs::read_dir(&dir.root)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("config.before-schema-v7-")
            })
            .count();
        assert_eq!(backups, 1);
    }

    #[test]
    fn v4_file_migration_keeps_owner_only_backup_and_is_idempotent() {
        let dir = temp_dir("schema-v4-migration");
        dir.ensure_exists().unwrap();
        let original = json!({
            "schemaVersion": 4,
            "featureRules": [],
            "listener": {
                "allowedCIDRs": [],
                "authToken": "test-secret",
                "host": "127.0.0.1",
                "port": 57878
            },
            "pools": [{
                "endpoints": [{
                    "apiKey": "endpoint-secret",
                    "baseURL": "https://example.invalid",
                    "enabled": true,
                    "id": "provider-a",
                    "mappings": [],
                    "name": "Provider A",
                    "obsoleteEndpointOption": true,
                    "pinnedIPExclusive": false,
                    "pinnedIPs": [],
                    "protocol": "auto"
                }],
                "globalModels": [],
                "id": "primary",
                "name": "Provider",
                "role": "primary"
            }],
            "retry": {}
        });
        let original_data = serde_json::to_vec_pretty(&original).unwrap();
        std::fs::write(dir.config_path(), &original_data).unwrap();

        let first = dir.load_config_with_notice().unwrap();
        let notice = first.migration_notice.unwrap();
        assert_eq!(notice.from_schema, 4);
        assert_eq!(notice.to_schema, SCHEMA_VERSION);
        assert_eq!(notice.endpoint_count, 1);
        assert_eq!(notice.expanded_legacy_passthrough_endpoints, 0);
        assert!(notice.converted_to_auto_endpoint_ids.is_empty());
        assert!(notice.removed_fields.iter().any(|field| field == "pools"));
        let backup_path = dir.root.join(&notice.backup_file);
        assert_eq!(std::fs::read(&backup_path).unwrap(), original_data);

        let migrated: Value =
            serde_json::from_slice(&std::fs::read(dir.config_path()).unwrap()).unwrap();
        assert_eq!(migrated["schemaVersion"], json!(SCHEMA_VERSION));
        assert_eq!(migrated["endpoints"][0]["protocol"], "auto");
        assert!(
            migrated["endpoints"][0]
                .get("obsoleteEndpointOption")
                .is_none()
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&backup_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(dir.config_path())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        let second = dir.load_config_with_notice().unwrap();
        assert!(second.migration_notice.is_none());
        let backups = std::fs::read_dir(&dir.root)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("config.before-schema-v7-")
            })
            .count();
        assert_eq!(backups, 1);
    }

    #[test]
    fn v5_file_migrates_global_models_to_explicit_endpoint_mappings_once() {
        let dir = temp_dir("global-models-v5-migration");
        dir.ensure_exists().unwrap();
        let original = json!({
            "schemaVersion": 5,
            "listener": {},
            "pools": [{
                "id": "primary",
                "role": "primary",
                "globalModels": [{"pattern": " claude-opus-* ", "thinking": "adaptive"}],
                "endpoints": [
                    {"id": "inherit", "baseURL": "https://inherit.invalid", "protocol": "anthropic", "mappings": []},
                    {"id": "explicit", "baseURL": "https://explicit.invalid", "protocol": "anthropic", "mappings": [{
                        "clientPattern": "gpt-5.4", "upstreamModel": "gpt-5.4", "thinking": "disabled", "context": "standard"
                    }]}
                ]
            }]
        });
        std::fs::write(
            dir.config_path(),
            serde_json::to_vec_pretty(&original).unwrap(),
        )
        .unwrap();

        let first = dir.load_config_with_notice().unwrap();
        let notice = first.migration_notice.unwrap();
        assert_eq!(notice.from_schema, 5);
        assert!(
            notice
                .removed_fields
                .iter()
                .any(|field| field == "pools[].globalModels")
        );
        assert_eq!(
            first.config.endpoints[0].mappings[0].client_pattern,
            "claude-opus-*"
        );
        assert_eq!(
            first.config.endpoints[0].mappings[0].context,
            ContextMode::Standard
        );
        assert_eq!(first.config.endpoints[1].mappings.len(), 1);

        let migrated: Value =
            serde_json::from_slice(&std::fs::read(dir.config_path()).unwrap()).unwrap();
        assert!(migrated.get("pools").is_none());
        assert_eq!(
            migrated["endpoints"][0]["mappings"][0]["clientPattern"],
            "claude-opus-*"
        );
        assert!(
            dir.load_config_with_notice()
                .unwrap()
                .migration_notice
                .is_none()
        );
    }

    #[test]
    fn invalid_v3_migration_does_not_touch_original_or_create_backup() {
        let dir = temp_dir("schema-v5-invalid-migration");
        dir.ensure_exists().unwrap();
        let original = br#"{
  "schemaVersion": 3,
  "listener": {"inboundDialectPassthrough": false},
  "pools": [{"id": "primary", "endpoints": [{"id": "bad", "protocol": "unknown"}]}]
}"#;
        std::fs::write(dir.config_path(), original).unwrap();

        assert!(matches!(
            dir.load_config_with_notice(),
            Err(ConfigLoadError::MigrationInvalid { .. })
        ));
        assert_eq!(std::fs::read(dir.config_path()).unwrap(), original);
        assert!(
            std::fs::read_dir(&dir.root)
                .unwrap()
                .filter_map(Result::ok)
                .all(|entry| !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("config.before-schema-v7-"))
        );
    }

    #[test]
    fn atomic_replace_commits_owner_only_inode_without_leftover_temp() {
        let dir = temp_dir("atomic-permissions");
        dir.ensure_exists().unwrap();
        std::fs::write(dir.config_path(), "old").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.config_path(), std::fs::Permissions::from_mode(0o666))
                .unwrap();
        }

        let config = AppConfig::bootstrap().normalized();
        let outcome = dir.save_config(&config).unwrap();
        assert!(outcome.durability_warning().is_none());
        assert_eq!(dir.load_config().unwrap(), config);
        assert!(
            !dir.root
                .join(format!(".config.json.{}.tmp", std::process::id()))
                .exists()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.config_path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn session_affinity_roundtrip_contains_only_hashed_keys() {
        let dir = temp_dir("session-affinity");
        let assignments = HashMap::from([(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
            StickySessionAssignment {
                scheduling_group: "account-b".into(),
                updated_at: 123.0,
            },
        )]);
        dir.save_session_affinity(&assignments).unwrap();
        assert_eq!(dir.load_session_affinity().unwrap(), assignments);
        let raw = std::fs::read_to_string(dir.session_affinity_path()).unwrap();
        assert!(raw.contains("\"version\": 2"));
        assert!(!raw.contains("claude-session-secret"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(dir.session_affinity_path())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn session_affinity_v1_is_discarded_and_can_be_replaced_by_v2() {
        let dir = temp_dir("session-affinity-v1");
        dir.ensure_exists().unwrap();
        std::fs::write(
            dir.session_affinity_path(),
            r#"{"version":1,"sessions":{"0123456789abcdef0123456789abcdef":{"schedulingGroup":"legacy","updatedAt":1}}}"#,
        )
        .unwrap();

        assert!(dir.load_session_affinity().unwrap().is_empty());
        let assignments = HashMap::from([(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            StickySessionAssignment {
                scheduling_group: "account-a".into(),
                updated_at: 2.0,
            },
        )]);
        dir.save_session_affinity(&assignments).unwrap();
        assert_eq!(dir.load_session_affinity().unwrap(), assignments);
        assert!(
            std::fs::read_to_string(dir.session_affinity_path())
                .unwrap()
                .contains("\"version\": 2")
        );
    }

    #[test]
    fn invalid_or_unknown_session_affinity_is_rejected_without_overwrite() {
        let dir = temp_dir("session-affinity-invalid");
        dir.ensure_exists().unwrap();
        for raw in [
            "not-json",
            r#"{"version":9,"sessions":{}}"#,
            r#"{"version":2,"sessions":{"ABC":{"schedulingGroup":"","updatedAt":1}}}"#,
        ] {
            std::fs::write(dir.session_affinity_path(), raw).unwrap();
            assert!(dir.load_session_affinity().is_err());
            assert_eq!(
                std::fs::read_to_string(dir.session_affinity_path()).unwrap(),
                raw
            );
        }
    }

    #[test]
    fn resource_bindings_roundtrip_and_reject_corruption_without_overwrite() {
        let dir = temp_dir("resource-bindings");
        let mut bindings = HashMap::new();
        bindings.insert(
            "video:video_123".into(),
            ResourceBinding {
                endpoint_id: "cpa".into(),
                model: "grok-imagine-video".into(),
                expires_at: 1234.0,
            },
        );
        let _ = dir.save_resource_bindings(&bindings).unwrap();
        assert_eq!(dir.load_resource_bindings().unwrap(), bindings);
        let original = std::fs::read_to_string(dir.resource_bindings_path()).unwrap();
        std::fs::write(
            dir.resource_bindings_path(),
            r#"{"version":1,"bindings":{"video:x":{"endpointID":"","model":"x","expiresAt":1}}}"#,
        )
        .unwrap();
        assert!(dir.load_resource_bindings().is_err());
        // A failed load must never silently replace the corrupt file.
        assert_ne!(
            std::fs::read_to_string(dir.resource_bindings_path()).unwrap(),
            original
        );
    }

    #[test]
    fn resource_bindings_reject_unsafe_ids_and_bounded_counts() {
        let dir = temp_dir("resource-bindings-bounds");
        let binding = ResourceBinding {
            endpoint_id: "cpa".into(),
            model: "grok-imagine-video".into(),
            expires_at: 1234.0,
        };

        let mut unsafe_id = HashMap::new();
        unsafe_id.insert("video:with/slash".into(), binding.clone());
        assert!(dir.save_resource_bindings(&unsafe_id).is_err());

        let mut too_long = HashMap::new();
        too_long.insert(format!("video:{}", "x".repeat(129)), binding.clone());
        assert!(dir.save_resource_bindings(&too_long).is_err());

        let mut too_many = HashMap::new();
        for index in 0..=RESOURCE_BINDINGS_PER_KIND_MAX {
            too_many.insert(format!("video:v{index}"), binding.clone());
        }
        assert!(dir.save_resource_bindings(&too_many).is_err());

        // The same constraints apply when loading a file supplied by an
        // external process; do not accept it and later overwrite it during a
        // startup prune.
        dir.ensure_exists().unwrap();
        std::fs::write(
            dir.resource_bindings_path(),
            r#"{"version":1,"bindings":{"live:bad/id":{"endpointID":"cpa","model":"gpt-live-1-codex","expiresAt":1234}}}"#,
        )
        .unwrap();
        assert!(dir.load_resource_bindings().is_err());
    }

    #[test]
    fn model_catalog_allows_official_pricing_cache_and_rejects_unlisted_names() {
        let dir = temp_dir("model-catalog-allowlist");
        let payload = br#"{"source":"models.dev","models":[]}"#;
        let _ = dir
            .save_model_catalog("official_pricing.json", payload)
            .unwrap();
        assert_eq!(
            dir.load_model_catalog("official_pricing.json").unwrap(),
            payload
        );
        for invalid in ["../escape.json", "unknown.json", ""] {
            assert!(dir.save_model_catalog(invalid, payload).is_err());
            assert!(dir.load_model_catalog(invalid).is_err());
        }
    }

    #[test]
    fn daemon_lock_is_exclusive_and_released_on_drop() {
        let dir = temp_dir("daemon-lock");
        let lock = dir
            .try_acquire_daemon_lock()
            .unwrap()
            .expect("first lock should succeed");
        let lock_path = lock.path().to_path_buf();
        assert!(lock_path.exists());

        assert!(
            dir.try_acquire_daemon_lock().unwrap().is_none(),
            "second lock attempt while held must fail cleanly"
        );
        let err = dir
            .acquire_daemon_lock_with_timeout(std::time::Duration::from_millis(120))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);

        drop(lock);
        assert!(
            lock_path.exists(),
            "lock file must stay on disk across drop to avoid unlink races"
        );
        let relocked = dir
            .try_acquire_daemon_lock()
            .unwrap()
            .expect("lock should be available after drop");
        drop(relocked);
    }

    #[test]
    fn resource_bindings_support_compaction_seals_and_enforce_bounds() {
        let dir = temp_dir("resource-bindings-compaction");
        let valid_digest = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let compaction_binding = ResourceBinding {
            endpoint_id: "cpa".into(),
            model: String::new(),
            expires_at: 1234.0,
        };

        let mut valid = HashMap::new();
        valid.insert(
            format!("compaction:{valid_digest}"),
            compaction_binding.clone(),
        );
        let _ = dir.save_resource_bindings(&valid).unwrap();
        assert_eq!(dir.load_resource_bindings().unwrap(), valid);

        for invalid_key in [
            "compaction:not-hex",
            "compaction:0123456789abcdef",
            "compaction:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde/",
            "compaction:0123456789ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef",
        ] {
            let mut bad = HashMap::new();
            bad.insert(invalid_key.into(), compaction_binding.clone());
            assert!(dir.save_resource_bindings(&bad).is_err(), "{invalid_key}");
        }

        let mut live_empty_model = HashMap::new();
        live_empty_model.insert("live:rtc_1".into(), compaction_binding.clone());
        assert!(dir.save_resource_bindings(&live_empty_model).is_err());

        let mut video_empty_model = HashMap::new();
        video_empty_model.insert("video:vid_1".into(), compaction_binding.clone());
        assert!(dir.save_resource_bindings(&video_empty_model).is_err());

        let mut too_many_compaction = HashMap::new();
        for index in 0..=RESOURCE_BINDINGS_COMPACTION_MAX {
            too_many_compaction.insert(
                format!("compaction:{index:064x}"),
                compaction_binding.clone(),
            );
        }
        assert!(dir.save_resource_bindings(&too_many_compaction).is_err());
    }
}
