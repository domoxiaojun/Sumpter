//! 配置模型(schema v7)。
//!
//! Linux daemon 从 XDG 配置目录读写 `config.json`；Admin PUT 是唯一远程写入口，
//! reload/SIGHUP 只读磁盘。模型继续与 macOS Rust 版共用 v4 wire 形状，因此这里的原则:
//! - serde 对未知字段宽容；配置存储层额外要求 `schemaVersion` 显式等于 7。
//! - 写对齐:键名/键序(字母序)/可选字段省略策略与既有 `pretty + sortedKeys` 输出一致,
//!   数值整值不带小数点(见 `trim_f64`)。golden 测试见 `tests/golden.rs`。
//! - Swift 在 `init(from:)` 里做的清洗(内建规则归一、upstreamModel clean、clamp、name 回退)
//!   在这里拆成显式的 [`AppConfig::normalized`] —— `from_json` 保真,引擎加载时再归一,
//!   golden round-trip 因此不受归一化重排干扰。
//!
//! 与磁盘形状相关的铁律(来自真实 config.json 与 Swift 源码 encode 实现):
//! - `retry.responseTimeoutSeconds` / `streamIdleTimeoutSeconds` 为 None 时**显式写 null**;
//! - `Endpoint.stickyGroup` / `catalog`(空目录不落盘)、
//!   `ModelMapping.failoverTimeoutSeconds`、FeatureRule 的可选匹配/目标字段为 None 时**省略键**;
//! - 分流目标的协议覆盖,JSON 键名是 `protocol`;`target.model` 恒写(含空串);
//! - `ModelMapping` 的 UI 选中 id 不落盘,Rust 侧不存在。

use serde::{Deserialize, Serialize, Serializer};

use crate::capability::ModelCapability;
use crate::model_name;

pub const SCHEMA_VERSION: u32 = 7;

fn is_none<T>(v: &Option<T>) -> bool {
    v.is_none()
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum UserAgentMode {
    #[default]
    Auto,
    Override,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct UserAgentRule {
    #[serde(default)]
    pub mode: UserAgentMode,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct UserAgentSettings {
    #[serde(default, skip_serializing_if = "UserAgentRule::is_empty")]
    pub anthropic: UserAgentRule,
    #[serde(default, skip_serializing_if = "UserAgentRule::is_empty")]
    pub openai: UserAgentRule,
    #[serde(default, skip_serializing_if = "UserAgentRule::is_empty")]
    pub gemini: UserAgentRule,
}

impl UserAgentRule {
    pub fn is_empty(&self) -> bool {
        self.value.is_empty() && self.mode == UserAgentMode::Auto
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.value.len() > 512 {
            return Err("UA 不能超过 512 字节".into());
        }
        if self.value.bytes().any(|byte| byte < 32 || byte == 127) {
            return Err("UA 不能包含换行或控制字符".into());
        }
        Ok(())
    }
}

impl UserAgentSettings {
    pub fn is_empty(&self) -> bool {
        self.anthropic.is_empty() && self.openai.is_empty() && self.gemini.is_empty()
    }

    pub fn rule(&self, protocol: ProviderProtocol) -> &UserAgentRule {
        match protocol {
            ProviderProtocol::Anthropic => &self.anthropic,
            ProviderProtocol::OpenAI | ProviderProtocol::OpenAIResponses => &self.openai,
            ProviderProtocol::Gemini => &self.gemini,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        for (name, rule) in [
            ("anthropic", &self.anthropic),
            ("openai", &self.openai),
            ("gemini", &self.gemini),
        ] {
            rule.validate()
                .map_err(|message| format!("userAgent.{name}: {message}"))?;
        }
        Ok(())
    }
}

/// 整值 f64 序列化为 JSON 整数(0 而非 0.0),对齐 Swift 输出。
fn trim_f64<S: Serializer>(v: &f64, s: S) -> Result<S::Ok, S::Error> {
    if v.is_finite() && v.fract() == 0.0 && v.abs() < 9.0e15 {
        s.serialize_i64(*v as i64)
    } else {
        s.serialize_f64(*v)
    }
}

fn trim_opt_f64<S: Serializer>(v: &Option<f64>, s: S) -> Result<S::Ok, S::Error> {
    match v {
        Some(x) => trim_f64(x, s),
        None => s.serialize_none(),
    }
}

fn default_true() -> bool {
    true
}

// ---------------------------------------------------------------------------
// 顶层
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(
        rename = "requestPolicy",
        default,
        skip_serializing_if = "crate::request_policy::RequestPolicy::is_default"
    )]
    pub request_policy: crate::request_policy::RequestPolicy,
    #[serde(default)]
    pub endpoints: Vec<Endpoint>,
    #[serde(
        rename = "modelGroups",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub model_groups: Option<Vec<crate::model_groups::ModelGroup>>,
    #[serde(rename = "featureRules", default)]
    pub feature_rules: Vec<FeatureRule>,
    #[serde(rename = "modelCatalog", default)]
    pub model_catalog: ModelCatalogSettings,
    #[serde(default)]
    pub listener: ListenerConfig,
    #[serde(default)]
    pub retry: RetryPolicy,
    /// 会话粘性归属的存活时长(小时)。默认 72;`<= 0` 表示永不过期(仍受
    /// 条目数上限约束)。控制面语义见 `EngineState::session_sticky_ttl_secs`。
    #[serde(
        rename = "sessionStickyTtlHours",
        default = "default_session_sticky_ttl_hours",
        serialize_with = "trim_f64"
    )]
    pub session_sticky_ttl_hours: f64,
    #[serde(rename = "schemaVersion", default = "default_schema_version")]
    pub schema_version: u32,
}

/// 会话粘性时长的默认值(小时)。旧版本固定 30 天,过长的归属让入口调整
/// 几乎无法在存量会话上生效,收敛到 3 天并允许用户按需调整。
pub const DEFAULT_SESSION_STICKY_TTL_HOURS: f64 = 72.0;

fn default_session_sticky_ttl_hours() -> f64 {
    DEFAULT_SESSION_STICKY_TTL_HOURS
}

fn default_schema_version() -> u32 {
    SCHEMA_VERSION
}

impl AppConfig {
    pub fn validate_user_agents(&self) -> Result<(), String> {
        for (index, endpoint) in self.endpoints.iter().enumerate() {
            endpoint
                .user_agent
                .validate()
                .map_err(|message| format!("endpoints[{index}].{message}"))?;
        }
        Ok(())
    }

    pub fn validate_resolve_ips(&self) -> Result<(), String> {
        for (index, endpoint) in self.endpoints.iter().enumerate() {
            if !endpoint.resolve_ip.trim().is_empty()
                && endpoint
                    .resolve_ip
                    .trim()
                    .parse::<std::net::IpAddr>()
                    .is_err()
            {
                return Err(format!("endpoints[{index}].resolveIP 不是合法 IP 地址"));
            }
        }
        Ok(())
    }

    pub fn validate_endpoint_network_settings(&self) -> Result<(), String> {
        self.validate_resolve_ips()?;
        for (index, endpoint) in self.endpoints.iter().enumerate() {
            validate_proxy_url(&endpoint.proxy_url)
                .map_err(|err| format!("endpoints[{index}].{err}"))?;
            validate_custom_headers(&endpoint.custom_headers)
                .map_err(|err| format!("endpoints[{index}].{err}"))?;
        }
        Ok(())
    }

    /// 磁盘保真解码,不做任何归一化(golden round-trip 用)。
    pub fn from_json(data: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(data)
    }

    /// pretty JSON;键序由字段声明序保证(全部按字母序声明)。
    pub fn to_json_pretty(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// 引擎加载配置的入口:对齐 Swift `init(from:)` / 各类型 decode 时的清洗行为。
    ///
    /// - retry 三参数 clamp(轮数/时长 ≥0,并发 ≥1);
    /// - endpoint/rule 的 `name` 为空时回退为各自 id
    ///   (Swift 语义是「键缺失回退」;此处对显式空串也回退,视为等价修正);
    /// - stickyGroup / target.endpointID trim,空串归 None;
    /// - mapping.clientPattern trim;
    /// - mapping.upstreamModel / target.model 过 `ModelName.clean`;
    /// - 空 catalog 归 None(Swift encode 也不落盘空目录);
    /// - 内建分流规则归一:name/match 纠回 canonical,只保留用户的 enabled/target,
    ///   顺序恒为「内建三条(websearch/webfetch/classifier)在前 + 自定义原序在后」。
    pub fn normalized(mut self) -> Self {
        self.request_policy.normalize();
        self.model_catalog.normalize();
        self.retry.max_deferred_rounds = self.retry.max_deferred_rounds.max(0);
        self.retry.max_retry_duration_seconds = self.retry.max_retry_duration_seconds.max(0.0);
        self.retry.session_sticky_retries = self.retry.session_sticky_retries.max(0);
        self.retry.max_500_retries = self.retry.max_500_retries.max(0);
        self.retry.max_stream_error_retries = self.retry.max_stream_error_retries.max(0);
        // 非有限值只可能来自手工编辑的 JSON;负数与 NaN 一样收敛到「永不过期」,
        // 与调度层 `ttl_seconds <= 0` 的语义一致。
        if !self.session_sticky_ttl_hours.is_finite() {
            self.session_sticky_ttl_hours = 0.0;
        }
        self.session_sticky_ttl_hours = self.session_sticky_ttl_hours.max(0.0);

        for endpoint in &mut self.endpoints {
            if endpoint.name.is_empty() {
                endpoint.name = endpoint.id.clone();
            }
            endpoint.priority = endpoint.priority.max(0);
            endpoint.proxy_url = endpoint.proxy_url.trim().to_string();
            endpoint.resolve_ip = endpoint.resolve_ip.trim().to_string();
            let cleaned_headers = std::mem::take(&mut endpoint.custom_headers)
                .into_iter()
                .filter_map(|(k, v)| {
                    let key = k.trim().to_string();
                    (!key.is_empty()).then(|| (key, v.trim().to_string()))
                })
                .collect();
            endpoint.custom_headers = cleaned_headers;
            endpoint.sticky_group = normalized_group(endpoint.sticky_group.take());
            endpoint
                .capabilities
                .sort_by_key(|capability| capability.as_str());
            endpoint.capabilities.dedup();
            for rule in [
                &mut endpoint.user_agent.anthropic,
                &mut endpoint.user_agent.openai,
                &mut endpoint.user_agent.gemini,
            ] {
                rule.value = rule.value.trim().to_string();
            }
            if endpoint
                .catalog
                .as_ref()
                .is_some_and(EndpointCatalog::is_empty)
            {
                endpoint.catalog = None;
            }
            for mapping in &mut endpoint.mappings {
                mapping.client_pattern = mapping.client_pattern.trim().to_string();
                mapping.upstream_model = model_name::clean(&mapping.upstream_model);
                mapping
                    .capabilities
                    .sort_by_key(|capability| capability.as_str());
                mapping.capabilities.dedup();
            }
        }

        if let Some(groups) = &mut self.model_groups {
            for group in groups {
                let trimmed_name = group.name.trim();
                if trimmed_name.is_empty() {
                    group.name = group.id.clone();
                } else {
                    group.name = trimmed_name.to_string();
                }
                group.priority = group.priority.max(0);
                for model in &mut group.models {
                    *model = model_name::clean(model);
                }
                for binding in &mut group.bindings {
                    binding.priority = binding.priority.max(0);
                    if let Some(models) = &mut binding.models {
                        for model in models {
                            *model = model_name::clean(model);
                        }
                    }
                    for override_ in &mut binding.overrides {
                        override_.model = model_name::clean(&override_.model);
                        override_.upstream_model = override_
                            .upstream_model
                            .take()
                            .map(|model| model_name::clean(&model));
                    }
                }
            }
            // 入口库是默认组顺序/优先级的单一事实源:迁移产生的默认组必须
            // 跟随 endpoints 数组的后续调整,否则入口库的排序编辑对路由无效。
            self.sync_default_group_bindings();
        }

        for rule in &mut self.feature_rules {
            if rule.name.is_empty() {
                rule.name = rule.id.clone();
            }
            rule.target.model = model_name::clean(&rule.target.model);
            rule.target.endpoint_id = normalized_group(rule.target.endpoint_id.take());
        }
        self.feature_rules = builtin_rules::normalized(std::mem::take(&mut self.feature_rules));
        self
    }

    pub fn endpoint(&self, endpoint_id: &str) -> Option<&Endpoint> {
        self.endpoints
            .iter()
            .find(|endpoint| endpoint.id == endpoint_id)
    }

    pub fn endpoint_mut(&mut self, endpoint_id: &str) -> Option<&mut Endpoint> {
        self.endpoints
            .iter_mut()
            .find(|endpoint| endpoint.id == endpoint_id)
    }

    /// 粘性 TTL 的调度层秒数;`0` 表示不按 TTL 淘汰(仅条目数上限)。
    pub fn session_sticky_ttl_secs(&self) -> f64 {
        if self.session_sticky_ttl_hours.is_finite() && self.session_sticky_ttl_hours > 0.0 {
            self.session_sticky_ttl_hours * 3600.0
        } else {
            0.0
        }
    }

    /// 当前配置承接的客户端模型并集；仅由 Provider 显式映射派生。
    pub fn accepted_models(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut output = Vec::new();
        let scoped = self.routing_endpoints();
        for raw in scoped.iter().flat_map(|entry| {
            let endpoint = &entry.endpoint;
            endpoint
                .mappings
                .iter()
                .map(|mapping| mapping.client_pattern.as_str())
        }) {
            let cleaned = model_name::clean(raw);
            if cleaned.is_empty() || !seen.insert(cleaned) {
                continue;
            }
            output.push(raw.to_string());
        }
        output
    }

    pub fn matches_model(&self, model: &str) -> bool {
        self.routing_endpoints()
            .iter()
            .any(|entry| entry.endpoint.mapping_for(model).is_some())
    }

    /// 全新安装的空壳：零 Provider，内建分流规则全部停用。
    pub fn bootstrap() -> Self {
        Self {
            request_policy: Default::default(),
            endpoints: vec![],
            model_groups: None,
            feature_rules: builtin_rules::canonical(),
            model_catalog: ModelCatalogSettings::default(),
            listener: ListenerConfig::default(),
            retry: RetryPolicy::default(),
            session_sticky_ttl_hours: DEFAULT_SESSION_STICKY_TTL_HOURS,
            schema_version: SCHEMA_VERSION,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalogSettings {
    #[serde(
        rename = "autoRefresh",
        default = "ModelCatalogSettings::default_auto_refresh"
    )]
    pub auto_refresh: bool,
    #[serde(
        rename = "refreshOnStartup",
        default = "ModelCatalogSettings::default_refresh_on_startup"
    )]
    pub refresh_on_startup: bool,
    #[serde(
        rename = "refreshIntervalMinutes",
        default = "ModelCatalogSettings::default_refresh_interval_minutes"
    )]
    pub refresh_interval_minutes: u64,
    #[serde(
        rename = "remoteMetadataEnabled",
        default = "ModelCatalogSettings::default_remote_metadata_enabled"
    )]
    pub remote_metadata_enabled: bool,
}

impl Default for ModelCatalogSettings {
    fn default() -> Self {
        Self {
            auto_refresh: true,
            refresh_on_startup: true,
            refresh_interval_minutes: 180,
            remote_metadata_enabled: true,
        }
    }
}

impl ModelCatalogSettings {
    pub const MIN_REFRESH_INTERVAL_MINUTES: u64 = 15;
    pub const MAX_REFRESH_INTERVAL_MINUTES: u64 = 1440;

    const fn default_auto_refresh() -> bool {
        true
    }

    const fn default_refresh_on_startup() -> bool {
        true
    }

    const fn default_refresh_interval_minutes() -> u64 {
        180
    }

    const fn default_remote_metadata_enabled() -> bool {
        true
    }

    pub fn normalize(&mut self) {
        self.refresh_interval_minutes = self.refresh_interval_minutes.clamp(
            Self::MIN_REFRESH_INTERVAL_MINUTES,
            Self::MAX_REFRESH_INTERVAL_MINUTES,
        );
    }

    pub fn validate(&self) -> Result<(), String> {
        if !(Self::MIN_REFRESH_INTERVAL_MINUTES..=Self::MAX_REFRESH_INTERVAL_MINUTES)
            .contains(&self.refresh_interval_minutes)
        {
            return Err(format!(
                "modelCatalog.refreshIntervalMinutes 必须在 {}..={} 之间",
                Self::MIN_REFRESH_INTERVAL_MINUTES,
                Self::MAX_REFRESH_INTERVAL_MINUTES
            ));
        }
        Ok(())
    }
}

fn normalized_group(raw: Option<String>) -> Option<String> {
    let trimmed = raw?.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

/// Metadata is safe to record; the credential itself stays in config only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboundTokenIdentity {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InboundTokenConfig {
    pub id: String,
    pub name: String,
    #[serde(default = "InboundTokenConfig::default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub token: String,
}

impl InboundTokenConfig {
    fn default_enabled() -> bool {
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListenerTlsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "ListenerTlsConfig::default_port")]
    pub port: i64,
    #[serde(default)]
    pub certificate_path: String,
    #[serde(default)]
    pub private_key_path: String,
}

impl ListenerTlsConfig {
    fn default_port() -> i64 {
        57880
    }
}

impl Default for ListenerTlsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: Self::default_port(),
            certificate_path: String::new(),
            private_key_path: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListenerConfig {
    #[serde(
        rename = "clientIdentity",
        default,
        skip_serializing_if = "crate::client_identity::ClientIdentitySettings::is_default"
    )]
    pub client_identity: crate::client_identity::ClientIdentitySettings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<ListenerTlsConfig>,
    #[serde(rename = "allowedCIDRs", default)]
    pub allowed_cidrs: Vec<String>,
    #[serde(rename = "authToken", default)]
    pub auth_token: String,
    #[serde(
        rename = "authTokenName",
        default = "ListenerConfig::default_token_name"
    )]
    pub auth_token_name: String,
    #[serde(
        rename = "authTokenEnabled",
        default = "InboundTokenConfig::default_enabled"
    )]
    pub auth_token_enabled: bool,
    #[serde(rename = "authTokens", default)]
    pub auth_tokens: Vec<InboundTokenConfig>,
    #[serde(default = "ListenerConfig::default_host")]
    pub host: String,
    /// Swift 侧为 Int,监听时才校验 u16 范围——此处保持宽容。
    #[serde(default = "ListenerConfig::default_port")]
    pub port: i64,
    /// 已知反向代理的 IP / CIDR 列表。事件 `sourceIP` 按 `X-Real-IP`、
    /// `X-Forwarded-For`、TCP 对端的顺序取第一个合法值,不以本列表为前置条件;
    /// 列表只决定 `X-Forwarded-For` 链的取法(空 = 最左侧,非空 = 从右向左跳过
    /// 所列代理)。鉴权与 `allowedCIDRs` 仍只看 TCP 对端;旧配置文件省略该键时按空列表读取。
    #[serde(rename = "trustedProxyCIDRs", default)]
    pub trusted_proxy_cidrs: Vec<String>,
}

impl ListenerConfig {
    pub fn https_port(&self) -> Option<i64> {
        self.tls
            .as_ref()
            .filter(|tls| tls.enabled)
            .map(|tls| tls.port)
    }

    pub fn validate_tls(&self) -> Result<(), String> {
        let Some(tls) = self.tls.as_ref().filter(|tls| tls.enabled) else {
            return Ok(());
        };
        if !(1..=65535).contains(&tls.port) || tls.port == self.port {
            return Err("HTTPS 端口必须为 1...65535，且不能与 HTTP 端口相同".into());
        }
        for (name, value) in [
            ("certificatePath", &tls.certificate_path),
            ("privateKeyPath", &tls.private_key_path),
        ] {
            if value.len() > 4096
                || value.chars().any(char::is_control)
                || value.trim() != value
                || !std::path::Path::new(value).is_absolute()
            {
                return Err(format!("listener.tls.{name} 必须为有效的绝对文件路径"));
            }
        }
        Ok(())
    }

    fn default_token_name() -> String {
        "默认 Token".into()
    }
    fn default_host() -> String {
        "127.0.0.1".into()
    }
    fn default_port() -> i64 {
        57878
    }

    pub fn has_inbound_auth(&self) -> bool {
        // All tokens disabled must deny requests, never silently open access.
        !self.auth_token.is_empty() || !self.auth_tokens.is_empty()
    }

    /// Match only configured credentials; conflicting valid credentials are rejected.
    pub fn matched_inbound_token(
        &self,
        headers: &[(String, String)],
    ) -> Option<InboundTokenIdentity> {
        self.matched_inbound_token_with_ws(headers, false)
    }

    /// WebSocket upgrade handshakes may carry `openai-insecure-api-key.<token>` inside
    /// `Sec-WebSocket-Protocol` (used by browser Realtime SDKs where custom HTTP headers are
    /// unavailable). Ordinary HTTP endpoints pass `allow_ws_subprotocol = false`.
    pub fn matched_inbound_token_with_ws(
        &self,
        headers: &[(String, String)],
        allow_ws_subprotocol: bool,
    ) -> Option<InboundTokenIdentity> {
        const WS_AUTH_PREFIX: &str = "openai-insecure-api-key.";

        if allow_ws_subprotocol {
            let mut distinct_ws_tokens: Option<&str> = None;
            for (name, value) in headers {
                if !name.eq_ignore_ascii_case("sec-websocket-protocol") {
                    continue;
                }
                for item in value.split(',').map(str::trim) {
                    if let Some(prefix) = item.get(..WS_AUTH_PREFIX.len())
                        && prefix.eq_ignore_ascii_case(WS_AUTH_PREFIX)
                    {
                        let candidate = &item[WS_AUTH_PREFIX.len()..];
                        if !candidate.is_empty() {
                            if let Some(prev) = distinct_ws_tokens
                                && prev != candidate
                            {
                                return None;
                            }
                            distinct_ws_tokens = Some(candidate);
                        }
                    }
                }
            }
        }

        fn token_matches(
            headers: &[(String, String)],
            token: &str,
            allow_ws_subprotocol: bool,
        ) -> bool {
            const WS_AUTH_PREFIX: &str = "openai-insecure-api-key.";
            if token.is_empty() {
                return false;
            }
            for (name, value) in headers {
                if (name.eq_ignore_ascii_case("x-api-key")
                    || name.eq_ignore_ascii_case("x-goog-api-key"))
                    && value == token
                {
                    return true;
                }
                if name.eq_ignore_ascii_case("authorization") {
                    let value = value.trim();
                    if let Some(prefix) = value.get(..7)
                        && prefix.eq_ignore_ascii_case("bearer ")
                        && value[7..].trim() == token
                    {
                        return true;
                    }
                }
                if allow_ws_subprotocol && name.eq_ignore_ascii_case("sec-websocket-protocol") {
                    for item in value.split(',').map(str::trim) {
                        if let Some(prefix) = item.get(..WS_AUTH_PREFIX.len())
                            && prefix.eq_ignore_ascii_case(WS_AUTH_PREFIX)
                            && &item[WS_AUTH_PREFIX.len()..] == token
                        {
                            return true;
                        }
                    }
                }
            }
            false
        }

        let mut matched = None;
        if self.auth_token_enabled && token_matches(headers, &self.auth_token, allow_ws_subprotocol)
        {
            matched = Some(InboundTokenIdentity {
                id: "legacy".into(),
                name: self.auth_token_name.clone(),
            });
        }
        for entry in &self.auth_tokens {
            if entry.enabled && token_matches(headers, &entry.token, allow_ws_subprotocol) {
                // Conflicting valid credentials cannot produce an ambiguous identity.
                if matched.is_some() {
                    return None;
                }
                matched = Some(InboundTokenIdentity {
                    id: entry.id.clone(),
                    name: entry.name.clone(),
                });
            }
        }
        matched
    }

    pub fn validate_inbound_tokens(&self, require_secrets: bool) -> Result<(), String> {
        self.client_identity.validate()?;
        use std::collections::HashSet;
        let valid_name = |name: &str| {
            !name.trim().is_empty()
                && name == name.trim()
                && name.len() <= 128
                && !name.chars().any(char::is_control)
        };
        if !valid_name(&self.auth_token_name) {
            return Err("默认 Token 名称不能为空、含控制字符或超过 128 字节".into());
        }
        if self.auth_tokens.len() > 128 {
            return Err("入站 Token 最多 128 个".into());
        }
        let mut ids = HashSet::new();
        let mut secrets = HashSet::new();
        if !self.auth_token.is_empty() {
            secrets.insert(self.auth_token.as_str());
        }
        for entry in &self.auth_tokens {
            if entry.id.is_empty()
                || entry.id.len() > 128
                || !entry
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                || matches!(entry.id.as_str(), "legacy" | "unrecorded")
                || !ids.insert(&entry.id)
            {
                return Err("入站 Token ID 无效或重复".into());
            }
            if !valid_name(&entry.name) {
                return Err("Token 名称不能为空、含控制字符或超过 128 字节".into());
            }
            if !entry.token.is_empty() || require_secrets {
                if !(16..=512).contains(&entry.token.len())
                    || entry.token != entry.token.trim()
                    || !entry.token.bytes().all(|b| b.is_ascii_graphic())
                {
                    return Err(
                        "入站 Token 必须为 16–512 字节的可见 ASCII 字符，不能包含空格".into(),
                    );
                }
                if !secrets.insert(entry.token.as_str()) {
                    return Err("入站 Token 凭据不能重复".into());
                }
            }
        }
        Ok(())
    }

    /// 校验两组 CIDR 列表的语法;供配置加载、Admin 保存和 macOS 保存共用,
    /// 让非法条目在写入前而不是首个请求到达时暴露。
    pub fn validate_cidr_lists(&self) -> Result<(), String> {
        for cidr in &self.allowed_cidrs {
            if !crate::access::is_valid_cidr(cidr) {
                return Err(format!("无效 allowedCIDR: {cidr}"));
            }
        }
        for cidr in &self.trusted_proxy_cidrs {
            if !crate::access::is_valid_cidr(cidr) {
                return Err(format!("无效 trustedProxyCIDR: {cidr}"));
            }
        }
        Ok(())
    }
}

impl Default for ListenerConfig {
    fn default() -> Self {
        Self {
            client_identity: Default::default(),
            tls: None,
            allowed_cidrs: Vec::new(),
            auth_token: String::new(),
            auth_token_name: Self::default_token_name(),
            auth_token_enabled: true,
            auth_tokens: Vec::new(),
            host: Self::default_host(),
            port: Self::default_port(),
            trusted_proxy_cidrs: Vec::new(),
        }
    }
}

/// 全局转发/重试参数。语义(见 docs/architecture.md §2-3):
/// - `response_timeout_seconds`:流式 = 响应头截止;非流式 = 整响应截止。None = 普通请求不限；
///   原生 Realtime/Live 启动由引擎额外施加有界保护。
/// - `stream_idle_timeout_seconds`:流式两次吐字最大间隔。None = 不限。
/// - `max_deferred_rounds`:历史 JSON 键名；现为跨轮可重试故障的最大轮数,0 = 不限。
/// - `max_retry_duration_seconds`:跨轮可重试故障的墙钟总闸,0 = 不限（HTTP 500 不跨轮）。
/// - `session_sticky_retries`:同一次请求中,当前粘性调度组遇到非 500 可重试故障后额外重试的次数；
///   全部遇到可重试故障后才访问其它调度组,其它组成功立即改绑。0 = 首次失败后立即 failover。
/// - `max_500_retries`:单个入口收到 HTTP 500 后的额外重试次数；0 = 不在该入口重试,
///   直接尝试下一个入口（当 `failover_on_500` 开启时）。
/// - `failover_on_500`:当前入口 HTTP 500 重试耗尽后是否切换到下一个入口；默认开启。
/// - `retry_delay_seconds`:最终失败响应可透传的 `retry_delay` 秒数；None = 不配置。
/// - `pass_through_retry_delay`:是否把 `retry_delay` 与 `Retry-After` 透传给客户端；默认开启。
/// - `retry_rate_limit_until_available`:整轮失败全部为 429/503 时持续退避重试且不透传，
///   忽略轮数/时长/总尝试上限；默认关闭。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetryPolicy {
    /// HTTP 200 Responses SSE 在输出前发生暂时性错误时的入口内额外重试次数。
    #[serde(rename = "maxStreamErrorRetries", default)]
    pub max_stream_error_retries: i64,
    /// 流内暂时性错误重试耗尽后切换入口；默认关闭以保持旧配置行为。
    #[serde(rename = "failoverOnStreamError", default)]
    pub failover_on_stream_error: bool,
    #[serde(rename = "max500Retries", default)]
    pub max_500_retries: i64,
    #[serde(
        rename = "failoverOn500",
        default = "RetryPolicy::default_failover_on_500"
    )]
    pub failover_on_500: bool,
    #[serde(rename = "maxDeferredRounds", default)]
    pub max_deferred_rounds: i64,
    #[serde(
        rename = "maxRetryDurationSeconds",
        default = "RetryPolicy::default_max_retry_duration",
        serialize_with = "trim_f64"
    )]
    pub max_retry_duration_seconds: f64,
    /// None 序列化为显式 null(与 Swift 对齐,不省略键)。
    #[serde(
        rename = "responseTimeoutSeconds",
        default,
        serialize_with = "trim_opt_f64"
    )]
    pub response_timeout_seconds: Option<f64>,
    #[serde(rename = "retryDelaySeconds", default, serialize_with = "trim_opt_f64")]
    pub retry_delay_seconds: Option<f64>,
    #[serde(
        rename = "passThroughRetryDelay",
        default = "RetryPolicy::default_pass_through_retry_delay"
    )]
    pub pass_through_retry_delay: bool,
    /// 整轮失败全部为上游 429/503 时持续指数退避重试且不透传；忽略轮数、时长与总尝试上限。
    #[serde(
        rename = "retryRateLimitUntilAvailable",
        default = "RetryPolicy::default_retry_rate_limit_until_available"
    )]
    pub retry_rate_limit_until_available: bool,
    #[serde(
        rename = "sessionStickyRetries",
        default = "RetryPolicy::default_session_sticky_retries"
    )]
    pub session_sticky_retries: i64,
    #[serde(
        rename = "streamIdleTimeoutSeconds",
        default,
        serialize_with = "trim_opt_f64"
    )]
    pub stream_idle_timeout_seconds: Option<f64>,
}

impl RetryPolicy {
    fn default_max_retry_duration() -> f64 {
        0.0
    }
    fn default_session_sticky_retries() -> i64 {
        2
    }
    fn default_failover_on_500() -> bool {
        true
    }
    fn default_pass_through_retry_delay() -> bool {
        true
    }
    fn default_retry_rate_limit_until_available() -> bool {
        false
    }

    /// 不可配、不进配置文件。只把能明确归因于当前入口的故障列为 failover：
    /// 401/402/403 = 当前入口凭据/额度/权限不可用；429/网关状态 = 当前入口暂不可用。
    /// 400 属于请求错误，换入口通常无意义且可能造成重复副作用，因此原样返回。
    pub const RETRYABLE_STATUS_CODES: [u16; 17] = [
        401, 402, 403, 429, 502, 503, 504, 520, 521, 522, 523, 524, 525, 526, 527, 529, 530,
    ];
    /// 兼容旧 WebUI/测试命名；跨轮面现与 retryable 完全一致。
    pub const DEFERRED_STATUS_CODES: [u16; 17] = Self::RETRYABLE_STATUS_CODES;

    pub fn is_retryable_status(status: u16) -> bool {
        Self::RETRYABLE_STATUS_CODES.contains(&status)
    }

    /// HTTP 500 仅由 `max500Retries` 控制入口内重试，不进入跨轮无限重试集合。
    pub fn is_endpoint_retryable_status(status: u16) -> bool {
        status == 500 || Self::is_retryable_status(status)
    }

    pub fn is_deferred_status(status: u16) -> bool {
        Self::is_retryable_status(status)
    }
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_500_retries: 0,
            max_stream_error_retries: 0,
            failover_on_stream_error: false,
            failover_on_500: Self::default_failover_on_500(),
            max_deferred_rounds: 0,
            max_retry_duration_seconds: Self::default_max_retry_duration(),
            response_timeout_seconds: None,
            retry_delay_seconds: None,
            pass_through_retry_delay: Self::default_pass_through_retry_delay(),
            retry_rate_limit_until_available: Self::default_retry_rate_limit_until_available(),
            session_sticky_retries: Self::default_session_sticky_retries(),
            stream_idle_timeout_seconds: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Provider 入口
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ThinkingMode {
    #[serde(rename = "disabled")]
    #[default]
    Disabled,
    #[serde(rename = "passthrough")]
    Passthrough,
    #[serde(rename = "adaptive")]
    Adaptive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ContextMode {
    /// 保留客户端自己声明的上下文 beta;代理不主动添加或移除 1M。
    #[serde(rename = "standard")]
    #[default]
    Standard,
    #[serde(rename = "oneMillion")]
    OneMillion,
    /// 移除客户端声明的 `context-1m-*` beta,让上游自行决定上下文能力。
    #[serde(rename = "strip")]
    Strip,
}

pub const ANTHROPIC_CONTEXT_1M_BETA: &str = "context-1m-2025-08-07";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ProviderProtocol {
    #[serde(rename = "anthropic")]
    #[default]
    Anthropic,
    #[serde(rename = "openai")]
    OpenAI,
    /// OpenAI Responses API(/v1/responses);`openai` 保留为 chat/completions。
    #[serde(rename = "openai-responses")]
    OpenAIResponses,
    /// Gemini Developer API / Google AI Studio REST protocol.
    #[serde(rename = "gemini")]
    Gemini,
}

impl ProviderProtocol {
    pub fn token(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAI => "openai",
            Self::OpenAIResponses => "openai-responses",
            Self::Gemini => "gemini",
        }
    }
}

/// 入口声明的协议能力模式。`Auto` 是配置模式，不是出站协议；
/// RoutePlanner 必须先把它解析为真实 [`ProviderProtocol`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum EndpointProtocolMode {
    #[serde(rename = "auto")]
    #[default]
    Auto,
    #[serde(rename = "anthropic")]
    Anthropic,
    #[serde(rename = "openai")]
    OpenAI,
    #[serde(rename = "openai-responses")]
    OpenAIResponses,
    #[serde(rename = "gemini")]
    Gemini,
}

impl EndpointProtocolMode {
    pub fn fixed_protocol(self) -> Option<ProviderProtocol> {
        match self {
            Self::Auto => None,
            Self::Anthropic => Some(ProviderProtocol::Anthropic),
            Self::OpenAI => Some(ProviderProtocol::OpenAI),
            Self::OpenAIResponses => Some(ProviderProtocol::OpenAIResponses),
            Self::Gemini => Some(ProviderProtocol::Gemini),
        }
    }

    pub fn resolve(
        self,
        source: ProviderProtocol,
        override_target: Option<ProviderProtocol>,
    ) -> Option<ProviderProtocol> {
        if let Some(target) = override_target {
            return match self {
                Self::Auto => Some(target),
                _ if self.fixed_protocol() == Some(target) => Some(target),
                _ => None,
            };
        }
        self.fixed_protocol().or(Some(source))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Endpoint {
    /// 明文 API Key(配置文件权限 0600);空 = 未配置。
    #[serde(rename = "apiKey", default)]
    pub api_key: String,
    #[serde(rename = "baseURL")]
    pub base_url: String,
    /// Provider-level native passthrough surfaces that are not discoverable
    /// from `/v1/models`. For example, `live` allows Realtime traffic to
    /// select this endpoint without inventing model mappings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<ModelCapability>,
    /// 「获取模型」拉回的目录,纯展示,不参与路由;空目录不落盘。
    #[serde(default, skip_serializing_if = "is_none")]
    pub catalog: Option<EndpointCatalog>,
    /// 每入口附加的出站 HTTP 请求头（不允许覆盖 Hop-by-hop / Host 等传输关键头）。
    #[serde(
        rename = "customHeaders",
        default,
        skip_serializing_if = "std::collections::BTreeMap::is_empty"
    )]
    pub custom_headers: std::collections::BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 唯一标识;用量统计按它聚合,改 id 历史会断代。
    pub id: String,
    /// 【实验】出站连接复用(keep-alive)。新入口编辑器默认开启；显式 false
    /// 仍按每请求新建连接处理。true 时省去每次 TCP+TLS 握手(远程中转实测
    /// ~100ms)，真实 CC 客户端本身就复用连接。false 不落盘,老配置/老壳零感知。
    #[serde(rename = "keepAlive", default, skip_serializing_if = "is_false")]
    pub keep_alive: bool,
    /// 非空则本入口**只**承接映射声明的客户端模型；旧配置的空映射会在归一化时展开。
    #[serde(default)]
    pub mappings: Vec<ModelMapping>,
    #[serde(default)]
    pub name: String,
    /// Provider 调度优先级：数值越小越优先；同级保持配置顺序。
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub priority: i64,
    #[serde(default)]
    pub protocol: EndpointProtocolMode,
    /// 可选每入口出站代理 URL（支持 http://、https://、socks5://、socks5h://）。
    #[serde(rename = "proxyURL", default, skip_serializing_if = "String::is_empty")]
    pub proxy_url: String,
    /// 非空时连接到此 IP，但 HTTP Host、TLS SNI 与证书校验仍使用 baseURL 域名。
    #[serde(
        rename = "resolveIP",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub resolve_ip: String,
    /// 同组入口共享会话粘性与冷却；None 使用自身 id 作为独立组并参与 Provider 分流。
    #[serde(rename = "stickyGroup", default, skip_serializing_if = "is_none")]
    pub sticky_group: Option<String>,
    /// OpenAI Chat 与 Responses 共用 openai UA 规则。
    #[serde(
        rename = "userAgent",
        default,
        skip_serializing_if = "UserAgentSettings::is_empty"
    )]
    pub user_agent: UserAgentSettings,
}

pub fn is_forbidden_custom_header(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower.starts_with("sec-websocket-")
        || lower.starts_with("x-sumpter-")
        || matches!(
            lower.as_str(),
            "host"
                | "content-length"
                | "transfer-encoding"
                | "connection"
                | "keep-alive"
                | "te"
                | "trailer"
                | "upgrade"
                | "proxy-connection"
                | "proxy-authenticate"
                | "proxy-authorization"
                | "authorization"
                | "x-api-key"
                | "x-goog-api-key"
                | "content-type"
                | "accept-encoding"
                | "expect"
                | "x-forwarded-for"
                | "x-forwarded-host"
                | "x-forwarded-proto"
        )
}

pub fn is_valid_http_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.bytes().all(|b| {
            !b.is_ascii_control()
                && !b.is_ascii_whitespace()
                && b.is_ascii()
                && !matches!(
                    b,
                    b':' | b'('
                        | b')'
                        | b'<'
                        | b'>'
                        | b'@'
                        | b','
                        | b';'
                        | b'\\'
                        | b'"'
                        | b'/'
                        | b'['
                        | b']'
                        | b'?'
                        | b'='
                        | b'{'
                        | b'}'
                )
        })
}

pub fn is_valid_http_header_value(value: &str) -> bool {
    value.len() <= 8192
        && value
            .bytes()
            .all(|b| b == b'\t' || (0x20..=0x7e).contains(&b))
}

fn has_valid_percent_encoding(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit()
            {
                return false;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    true
}

fn is_valid_url_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 || host.starts_with('.') || host.ends_with('.') {
        return false;
    }
    if host.contains("..") {
        return false;
    }
    if !host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return false;
    }
    // WHATWG URL 规则：若末段标签全为十进制数字（或整串仅含数字与点），主机按 IPv4 解析；
    // 非法 IPv4（如 `127.0.0.256`、`10.0.0.999`）必须提前拦截，避免保存通过后在 `reqwest::Proxy` 报错。
    let last_label = host.rsplit('.').next().unwrap_or(host);
    if !last_label.is_empty() && last_label.bytes().all(|b| b.is_ascii_digit()) {
        return host.parse::<std::net::Ipv4Addr>().is_ok();
    }
    true
}

fn authority_has_stray_brackets(authority: &str, host_port: &str) -> bool {
    let userinfo = authority.rsplit_once('@').map_or("", |(u, _)| u);
    if userinfo.contains('[') || userinfo.contains(']') {
        return true;
    }
    if let Some(after_open) = host_port.strip_prefix('[') {
        if let Some((ipv6, suffix)) = after_open.split_once(']') {
            ipv6.contains('[') || suffix.contains('[') || suffix.contains(']')
        } else {
            true
        }
    } else {
        host_port.contains('[') || host_port.contains(']')
    }
}

pub fn validate_http_endpoint_url(raw: &str, field: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{field} 不能为空"));
    }
    if trimmed.len() > 2048
        || trimmed.bytes().any(|b| {
            !b.is_ascii()
                || b <= 0x20
                || b == 0x7f
                || matches!(
                    b,
                    b'<' | b'>' | b'"' | b'{' | b'}' | b'|' | b'\\' | b'^' | b'`'
                )
        })
        || !has_valid_percent_encoding(trimmed)
    {
        return Err(format!("{field} 长度超限或包含非法字符"));
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(format!("{field} 必须包含有效协议头 (http:// 或 https://)"));
    };
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
        return Err(format!("{field} 仅支持 http:// 或 https:// 协议"));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let tail = &rest[authority.len()..];
    if tail.contains('[') || tail.contains(']') {
        return Err(format!("{field} 路径或查询参数包含未转义的方括号"));
    }
    if authority.match_indices('@').count() > 1 {
        return Err(format!("{field} 凭据部分包含未转义的 `@` 字符"));
    }
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if authority_has_stray_brackets(authority, host_port) {
        return Err(format!("{field} 主机或凭据包含非法方括号"));
    }
    validate_authority_host_port(host_port, field)
}

fn validate_authority_host_port(host_port: &str, field: &str) -> Result<(), String> {
    if host_port.is_empty() {
        return Err(format!("{field} 缺少有效主机名"));
    }
    if let Some(after_open) = host_port.strip_prefix('[') {
        let Some((ipv6, suffix)) = after_open.split_once(']') else {
            return Err(format!("{field} 的 IPv6 主机格式无效"));
        };
        if ipv6.trim().is_empty() || ipv6.trim().parse::<std::net::Ipv6Addr>().is_err() {
            return Err(format!("{field} 的 IPv6 地址无效"));
        }
        if !suffix.is_empty() {
            let Some(port_str) = suffix.strip_prefix(':') else {
                return Err(format!("{field} 的端口格式无效"));
            };
            port_str
                .parse::<u16>()
                .ok()
                .filter(|&p| p > 0)
                .ok_or_else(|| format!("{field} 端口必须是 1-65535 整数"))?;
        }
        return Ok(());
    }
    let host = if let Some((h, port_str)) = host_port.rsplit_once(':') {
        port_str
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| format!("{field} 端口必须是 1-65535 整数"))?;
        h
    } else {
        host_port
    };
    if !is_valid_url_hostname(host) {
        return Err(format!("{field} 缺少有效主机名"));
    }
    Ok(())
}

pub fn validate_proxy_url(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.len() > 2048
        || trimmed.bytes().any(|b| {
            !b.is_ascii()
                || b <= 0x20
                || b == 0x7f
                || matches!(
                    b,
                    b'<' | b'>' | b'"' | b'{' | b'}' | b'|' | b'\\' | b'^' | b'`'
                )
        })
        || !has_valid_percent_encoding(trimmed)
    {
        return Err("proxyURL 长度超限或包含非法字符".into());
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err("proxyURL 必须包含协议头 (http/https/socks5/socks5h)".into());
    };
    if !matches!(
        scheme.to_ascii_lowercase().as_str(),
        "http" | "https" | "socks5" | "socks5h"
    ) {
        return Err("proxyURL 仅支持 http、https、socks5 或 socks5h 协议".into());
    }
    if rest.contains('?') || rest.contains('#') {
        return Err("proxyURL 不允许包含查询参数或片段".into());
    }
    let authority = rest.split('/').next().unwrap_or("");
    let tail = &rest[authority.len()..];
    if tail.contains('[') || tail.contains(']') {
        return Err("proxyURL 路径包含未转义的方括号".into());
    }
    if authority.match_indices('@').count() > 1 {
        return Err("proxyURL 凭据部分包含未转义的 `@` 字符（请使用 %40 编码）".into());
    }
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if authority_has_stray_brackets(authority, host_port) {
        return Err("proxyURL 主机或凭据包含非法方括号".into());
    }
    validate_authority_host_port(host_port, "proxyURL")
}

/// Returns whether a proxy URL contains embedded `user[:pass]@` credentials.
pub fn proxy_url_has_credentials(raw: &str) -> bool {
    let trimmed = raw.trim();
    let Some((_, rest)) = trimmed.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    authority.contains('@')
}

/// Mask embedded `user[:pass]@` credentials in a URL, preserving scheme and host:port.
pub fn mask_url_credentials(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return trimmed.to_string();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let suffix = &rest[authority_end..];
    let Some((_, host_port)) = authority.rsplit_once('@') else {
        return trimmed.to_string();
    };
    format!("{scheme}://***@{host_port}{suffix}")
}

/// Strip `user[:pass]@` credentials from any `http(s)://` / `socks5(h)://` URL inside arbitrary text.
pub fn redact_url_userinfo_in_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut remaining = text;
    while let Some(pos) = remaining.find("://") {
        // Walk backward to include scheme characters (ASCII letters/digits/+/-/.).
        let scheme_start = remaining[..pos]
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
            .map_or(0, |idx| idx + 1);
        out.push_str(&remaining[..scheme_start]);
        let after_scheme = &remaining[pos + 3..];
        let url_end = after_scheme
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']' | ',' | ';')
            })
            .unwrap_or(after_scheme.len());
        let url_slice = &remaining[scheme_start..pos + 3 + url_end];
        out.push_str(&mask_url_credentials(url_slice));
        remaining = &after_scheme[url_end..];
    }
    out.push_str(remaining);
    out
}

pub fn validate_custom_headers(
    headers: &std::collections::BTreeMap<String, String>,
) -> Result<(), String> {
    if headers.len() > 64 {
        return Err("customHeaders 数量不得超过 64 条".into());
    }
    let mut seen = std::collections::HashSet::with_capacity(headers.len());
    for (name, value) in headers {
        if !is_valid_http_header_name(name) {
            return Err(format!("customHeaders 包含非法请求头名称 `{name}`"));
        }
        if is_forbidden_custom_header(name) {
            return Err(format!("customHeaders 不允许覆盖传输或鉴权关键头 `{name}`"));
        }
        if !seen.insert(name.to_ascii_lowercase()) {
            return Err(format!("customHeaders 包含重复请求头名称 `{name}`"));
        }
        if !is_valid_http_header_value(value) {
            return Err(format!(
                "customHeaders `{name}` 的值长度超限或包含非法控制/非 ASCII 字符"
            ));
        }
    }
    Ok(())
}

impl Endpoint {
    /// 调度分组:stickyGroup ?? 自身 id;只用于会话粘性归属。
    pub fn scheduling_group(&self) -> &str {
        self.sticky_group.as_deref().unwrap_or(&self.id)
    }

    /// 入口自带映射里命中该模型的规则。
    ///
    /// 精确模型名优先于前缀通配，避免旧配置迁移出的 `foo-*` 映射遮蔽用户
    /// 后续添加的 `foo-special` 精确映射；同一匹配级别仍保持配置顺序。
    pub fn mapping_for(&self, client_model: &str) -> Option<&ModelMapping> {
        let cleaned = model_name::clean(client_model);
        best_mapping(&self.mappings, &cleaned, |_| true)
    }

    pub fn has_capability(&self, capability: ModelCapability) -> bool {
        self.capabilities.contains(&capability)
    }

    /// Whether this endpoint accepts a native capability for `model`.
    /// Endpoint declarations are model-agnostic passthrough support; mapping
    /// declarations remain supported for existing configurations.
    pub fn supports_capability(&self, model: &str, capability: ModelCapability) -> bool {
        self.has_capability(capability) || self.mapping_for_capability(model, capability).is_some()
    }

    /// Find the best mapping that can serve a particular request capability.
    /// Capability filtering happens before precedence selection: an exact text
    /// mapping must not hide a wildcard video/Live mapping for the same model.
    /// Within the eligible set, exact client patterns still win over wildcard
    /// patterns and configuration order remains the final tie breaker.
    pub fn mapping_for_capability(
        &self,
        client_model: &str,
        capability: ModelCapability,
    ) -> Option<&ModelMapping> {
        let cleaned = model_name::clean(client_model);
        let serves = |mapping: &ModelMapping| {
            crate::capability::mapping_serves_capability(
                &mapping.capabilities,
                &mapping.client_pattern,
                &cleaned,
                capability,
            )
        };
        best_mapping(&self.mappings, &cleaned, serves)
    }
}

/// Return the most specific mapping that matches `client_model`.
///
/// Mapping order is a deterministic tie breaker, not the specificity rule:
/// an earlier `gpt-*` entry must not hide a later `gpt-image-*` entry.  The
/// iterator is scanned in configuration order and only a *strictly* better
/// rank replaces the current winner, so equal-length wildcards remain stable.
fn best_mapping<'a, F>(
    mappings: &'a [ModelMapping],
    client_model: &str,
    serves: F,
) -> Option<&'a ModelMapping>
where
    F: Fn(&ModelMapping) -> bool,
{
    let mut best: Option<(&ModelMapping, (u8, usize))> = None;
    for mapping in mappings {
        if !serves(mapping) {
            continue;
        }
        let Some(rank) = mapping_match_rank(&mapping.client_pattern, client_model) else {
            continue;
        };
        if best.as_ref().is_none_or(|(_, current)| rank > *current) {
            best = Some((mapping, rank));
        }
    }
    best.map(|(mapping, _)| mapping)
}

/// Exact matches outrank wildcards; among wildcards, the longest prefix wins.
/// `model_name::pattern_matches` currently supports only a trailing `*`, so
/// this rank deliberately mirrors that contract instead of treating an
/// embedded star as a glob.
fn mapping_match_rank(pattern: &str, client_model: &str) -> Option<(u8, usize)> {
    let cleaned_pattern = model_name::clean(pattern);
    let cleaned_model = model_name::clean(client_model);
    if cleaned_pattern == cleaned_model && !cleaned_pattern.is_empty() {
        return Some((2, cleaned_pattern.len()));
    }
    let prefix = cleaned_pattern.strip_suffix('*')?;
    // A bare `*` is the legacy catch-all mapping. It has the lowest
    // wildcard rank, but must still participate so older configurations keep
    // routing and catalog behaviour; more specific prefixes outrank it.
    if !cleaned_model.starts_with(prefix) {
        return None;
    }
    Some((1, prefix.len()))
}

/// 「获取模型」的缓存目录与状态,纯展示。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct EndpointCatalog {
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub status: String,
    #[serde(rename = "attemptedAt", default)]
    pub attempted_at: String,
    #[serde(rename = "updatedAt", default)]
    pub updated_at: String,
}

impl EndpointCatalog {
    pub fn is_empty(&self) -> bool {
        self.models.is_empty()
            && self.source.is_empty()
            && self.status.is_empty()
            && self.attempted_at.is_empty()
            && self.error.is_empty()
            && self.updated_at.is_empty()
    }
}

#[cfg(test)]
mod model_catalog_tests {
    use super::{AppConfig, EndpointCatalog, ModelCatalogSettings};

    #[test]
    fn old_config_gets_model_catalog_defaults() {
        let config: AppConfig = serde_json::from_str(
            r#"{"schemaVersion":7,"endpoints":[],"listener":{"host":"127.0.0.1","port":57878}}"#,
        )
        .unwrap();
        assert_eq!(config.model_catalog, ModelCatalogSettings::default());
    }

    #[test]
    fn endpoint_catalog_keeps_attempt_and_success_times() {
        let catalog: EndpointCatalog = serde_json::from_str(
            r#"{"models":["a"],"attemptedAt":"10","updatedAt":"9","status":"获取失败"}"#,
        )
        .unwrap();
        assert_eq!(catalog.attempted_at, "10");
        assert_eq!(catalog.updated_at, "9");
        assert_eq!(catalog.models, vec!["a"]);
    }

    #[test]
    fn refresh_interval_validation_rejects_out_of_range_values() {
        let mut settings = ModelCatalogSettings {
            refresh_interval_minutes: 14,
            ..ModelCatalogSettings::default()
        };
        assert!(settings.validate().is_err());
        settings.refresh_interval_minutes = 1441;
        assert!(settings.validate().is_err());
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelMapping {
    #[serde(rename = "metadataModel", default, skip_serializing_if = "is_none")]
    pub metadata_model: Option<String>,
    #[serde(rename = "metadataOverrides", default, skip_serializing_if = "is_none")]
    pub metadata_overrides: Option<ModelParameters>,
    #[serde(rename = "clientPattern")]
    pub client_pattern: String,
    #[serde(default)]
    pub context: ContextMode,
    /// 映射级首响应超时；与全局单次超时取较小值。
    #[serde(
        rename = "failoverTimeoutSeconds",
        default,
        skip_serializing_if = "is_none",
        serialize_with = "trim_opt_f64"
    )]
    pub failover_timeout_seconds: Option<f64>,
    #[serde(default)]
    pub thinking: ThinkingMode,
    /// adaptive 模式下覆盖客户端 effort；None 表示自动跟随客户端。
    #[serde(default, skip_serializing_if = "is_none")]
    pub effort: Option<model_name::ReasoningEffort>,
    /// 空串 = 与客户端模型同名。
    #[serde(rename = "upstreamModel", default)]
    pub upstream_model: String,
    /// Mapping-level capabilities. Empty means infer from `clientPattern`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<ModelCapability>,
}

/// Only descriptive fields may be overridden. Never grant tools or transports.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelParameters {
    /// Explicitly opt into replacing reported limits, never tools or routing grants.
    #[serde(skip_serializing_if = "is_false")]
    pub force: bool,
    #[serde(skip_serializing_if = "is_none")]
    pub context_window: Option<u64>,
    #[serde(skip_serializing_if = "is_none")]
    pub max_context_window: Option<u64>,
    #[serde(skip_serializing_if = "is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "is_none")]
    pub reasoning_levels: Option<Vec<String>>,
    #[serde(skip_serializing_if = "is_none")]
    pub default_reasoning_level: Option<String>,
    #[serde(skip_serializing_if = "is_none")]
    pub input_modalities: Option<Vec<String>>,
    #[serde(skip_serializing_if = "is_none")]
    pub output_modalities: Option<Vec<String>>,
}

impl ModelParameters {
    pub fn validate(&self) -> Result<(), String> {
        if [
            self.context_window,
            self.max_context_window,
            self.max_output_tokens,
        ]
        .into_iter()
        .flatten()
        .any(|n| n == 0 || n > i32::MAX as u64)
            || self
                .context_window
                .zip(self.max_context_window)
                .is_some_and(|(a, b)| a > b)
        {
            return Err("模型窗口或输出上限无效".into());
        }
        for list in [&self.input_modalities, &self.output_modalities]
            .into_iter()
            .flatten()
        {
            if list.is_empty()
                || list.len() > 8
                || list
                    .iter()
                    .any(|s| !matches!(s.as_str(), "text" | "image" | "audio" | "video" | "pdf"))
            {
                return Err("模型模态无效".into());
            }
        }
        if self.reasoning_levels.as_ref().is_some_and(|l| {
            l.is_empty()
                || l.len() > 32
                || l.iter()
                    .map(|v| v.to_ascii_lowercase())
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    != l.len()
                || l.iter()
                    .any(|s| model_name::ReasoningEffort::from_wire(s).is_none())
        }) || self.default_reasoning_level.as_ref().is_some_and(|s| {
            model_name::ReasoningEffort::from_wire(s).is_none()
                || self
                    .reasoning_levels
                    .as_ref()
                    .is_some_and(|l| !l.iter().any(|level| level.eq_ignore_ascii_case(s)))
        }) {
            return Err("推理档位或默认档位无效".into());
        }
        Ok(())
    }
}

impl ModelMapping {
    /// 上游模型名:留空表示与客户端模型同名。
    pub fn upstream_model_for(&self, client_model: &str) -> String {
        if self.upstream_model.is_empty() {
            client_model.to_string()
        } else {
            self.upstream_model.clone()
        }
    }
}

// ---------------------------------------------------------------------------
// 分流规则
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RequestKind {
    #[serde(rename = "websearch")]
    WebSearch,
    #[serde(rename = "webfetch")]
    WebFetch,
    #[serde(rename = "classifier")]
    Classifier,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FeatureRule {
    #[serde(default)]
    pub enabled: bool,
    pub id: String,
    #[serde(rename = "match", default)]
    pub match_: FeatureRuleMatch,
    #[serde(default)]
    pub name: String,
    pub target: FeatureRuleTarget,
}

/// 匹配条件;多字段为 AND,至少要有一个条件才可能命中。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct FeatureRuleMatch {
    #[serde(rename = "messagesContain", default, skip_serializing_if = "is_none")]
    pub messages_contain: Option<String>,
    #[serde(rename = "modelEquals", default, skip_serializing_if = "is_none")]
    pub model_equals: Option<String>,
    #[serde(rename = "requestKind", default, skip_serializing_if = "is_none")]
    pub request_kind: Option<RequestKind>,
    #[serde(rename = "systemContains", default, skip_serializing_if = "is_none")]
    pub system_contains: Option<String>,
    #[serde(rename = "toolTypePrefix", default, skip_serializing_if = "is_none")]
    pub tool_type_prefix: Option<String>,
}

/// 分流目标：`endpoint_id` 非空则只走该 Provider 并绕过映射筛选，
/// 入口停用/删除时自动降级为候选序列；`protocol_override` 覆盖入口自身协议
/// (JSON 键名就叫 `protocol`)。`model` 恒落盘(Swift 侧非 Optional)。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FeatureRuleTarget {
    #[serde(rename = "endpointID", default, skip_serializing_if = "is_none")]
    pub endpoint_id: Option<String>,
    /// 命中规则后覆盖客户端 effort；None = 跟随原请求。
    #[serde(default, skip_serializing_if = "is_none")]
    pub effort: Option<model_name::ReasoningEffort>,
    #[serde(default)]
    pub model: String,
    #[serde(rename = "protocol", default, skip_serializing_if = "is_none")]
    pub protocol_override: Option<ProviderProtocol>,
}

/// 内建分流规则的 canonical 定义:name/match 由代码维护,配置里被改坏会被纠回,
/// 只保留用户可编辑的 enabled 与 target。对齐 Swift `BuiltInFeatureRules`。
pub mod builtin_rules {
    use super::*;

    pub const IDS: [&str; 3] = ["websearch", "webfetch", "classifier"];

    pub fn is_builtin(id: &str) -> bool {
        IDS.contains(&id)
    }

    pub fn canonical() -> Vec<FeatureRule> {
        let target = |_: &str| FeatureRuleTarget {
            endpoint_id: None,
            effort: None,
            model: "claude-haiku-4-5-20251001".into(),
            protocol_override: None,
        };
        vec![
            FeatureRule {
                enabled: false,
                id: "websearch".into(),
                match_: FeatureRuleMatch {
                    request_kind: Some(RequestKind::WebSearch),
                    ..Default::default()
                },
                name: "WebSearch".into(),
                target: target("websearch"),
            },
            FeatureRule {
                enabled: false,
                id: "webfetch".into(),
                match_: FeatureRuleMatch {
                    request_kind: Some(RequestKind::WebFetch),
                    ..Default::default()
                },
                name: "WebFetch".into(),
                target: target("webfetch"),
            },
            FeatureRule {
                enabled: false,
                id: "classifier".into(),
                match_: FeatureRuleMatch {
                    request_kind: Some(RequestKind::Classifier),
                    ..Default::default()
                },
                name: "安全分类器".into(),
                target: target("classifier"),
            },
        ]
    }

    /// 内建三条按 canonical 顺序前置(纠正 name/match、保留 enabled/target,
    /// 缺失的补 canonical 停用态),自定义规则按原顺序排在其后。
    pub fn normalized(input: Vec<FeatureRule>) -> Vec<FeatureRule> {
        let mut output: Vec<FeatureRule> = canonical()
            .into_iter()
            .map(|canon| match input.iter().find(|r| r.id == canon.id) {
                Some(existing) => FeatureRule {
                    enabled: existing.enabled,
                    target: existing.target.clone(),
                    ..canon
                },
                None => canon,
            })
            .collect();
        output.extend(input.into_iter().filter(|r| !is_builtin(&r.id)));
        output
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ContextMode, FeatureRuleTarget, UserAgentMode, UserAgentRule, UserAgentSettings,
        validate_custom_headers, validate_proxy_url,
    };
    use crate::model_name::ReasoningEffort;
    use serde_json::json;

    #[test]
    fn context_mode_strip_uses_stable_wire_value() {
        assert_eq!(
            serde_json::to_string(&ContextMode::Strip).unwrap(),
            r#""strip""#
        );
        assert_eq!(
            serde_json::from_str::<ContextMode>(r#""strip""#).unwrap(),
            ContextMode::Strip
        );
    }

    #[test]
    fn feature_rule_effort_is_optional_and_round_trips() {
        let inherited: FeatureRuleTarget = serde_json::from_value(json!({
            "model": "gpt-5.6-luna"
        }))
        .unwrap();
        assert_eq!(inherited.effort, None);

        let overridden: FeatureRuleTarget = serde_json::from_value(json!({
            "model": "gpt-5.6-luna",
            "effort": "xhigh"
        }))
        .unwrap();
        assert_eq!(overridden.effort, Some(ReasoningEffort::Xhigh));
        assert_eq!(serde_json::to_value(overridden).unwrap()["effort"], "xhigh");
    }

    #[test]
    fn user_agent_settings_round_trip_and_validate_header_safety() {
        let settings = UserAgentSettings {
            openai: UserAgentRule {
                mode: UserAgentMode::Override,
                value: "gateway/1".into(),
            },
            ..Default::default()
        };
        let value = serde_json::to_value(&settings).unwrap();
        assert_eq!(value["openai"]["mode"], "override");
        assert_eq!(
            serde_json::from_value::<UserAgentSettings>(value).unwrap(),
            settings
        );
        assert!(
            UserAgentRule {
                value: "bad\nua".into(),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn proxy_url_and_custom_headers_validate_and_omit_when_empty() {
        assert!(validate_proxy_url("").is_ok());
        assert!(validate_proxy_url("socks5h://user:pass@127.0.0.1:1080").is_ok());
        assert!(validate_proxy_url("http://[::1]:8080").is_ok());
        assert!(validate_proxy_url("ftp://proxy.invalid:21").is_err());
        assert!(validate_proxy_url("http://127.0.0.1:1080/a\r\nb").is_err());
        assert!(validate_proxy_url("http://127.0.0.1:1080/a b").is_err());

        let mut headers = std::collections::BTreeMap::new();
        headers.insert("X-Org-Id".into(), "team-1".into());
        assert!(validate_custom_headers(&headers).is_ok());

        let mut dup_headers = std::collections::BTreeMap::new();
        dup_headers.insert("X-Test".into(), "1".into());
        dup_headers.insert("x-test".into(), "2".into());
        assert!(validate_custom_headers(&dup_headers).is_err());

        let mut bad_host = std::collections::BTreeMap::new();
        bad_host.insert("Host".into(), "evil.invalid".into());
        assert!(validate_custom_headers(&bad_host).is_err());

        let mut bad_val = std::collections::BTreeMap::new();
        bad_val.insert("X-Test".into(), "v\nnewline".into());
        assert!(validate_custom_headers(&bad_val).is_err());

        // Strict URL & header security checks.
        assert!(validate_proxy_url("http://user:p@ss@127.0.0.1:8080").is_err());
        assert!(validate_proxy_url("http://bad!host:8080").is_err());
        assert!(validate_proxy_url("http://127.0.0.1:8080?token=1").is_err());
        assert!(validate_proxy_url("http://user:p%40ss@127.0.0.1:8080").is_ok());

        for forbidden in [
            "Authorization",
            "x-api-key",
            "x-goog-api-key",
            "Content-Type",
            "Accept-Encoding",
            "Expect",
            "X-Forwarded-For",
        ] {
            let mut m = std::collections::BTreeMap::new();
            m.insert(forbidden.into(), "val".into());
            assert!(
                validate_custom_headers(&m).is_err(),
                "{forbidden} must be forbidden"
            );
        }
        let mut non_ascii = std::collections::BTreeMap::new();
        non_ascii.insert("X-Team".into(), "中文".into());
        assert!(validate_custom_headers(&non_ascii).is_err());

        let mut spaces_ok = std::collections::BTreeMap::new();
        spaces_ok.insert("X-Team".into(), "team alpha\t1".into());
        assert!(validate_custom_headers(&spaces_ok).is_ok());

        assert_eq!(
            super::mask_url_credentials("socks5h://u:p%40ss@127.0.0.1:1080"),
            "socks5h://***@127.0.0.1:1080"
        );
        assert_eq!(
            super::redact_url_userinfo_in_text(
                "connect failed via http://alice:secret@proxy.invalid:8080/path"
            ),
            "connect failed via http://***@proxy.invalid:8080/path"
        );
    }
}
