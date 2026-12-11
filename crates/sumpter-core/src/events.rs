//! 运行事件与内存统计快照；持久化由共享 runtime 的 SQLite store 负责。
//!
//! 当前 JSON 契约：
//! - `timestamp` 是 **Apple reference date(2001-01-01T00:00:00Z)秒数** 的浮点;
//! - 可选字段 None 时省略键;`id` 为大写 UUID;键序字母序;
//! - `durationMS` / `statusCode` 为整数;`kind` 是自由字符串("client"/"upstream"/"notify")。

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::config::ProviderProtocol;
use crate::routing::{RequestPurpose, RouteMode};

/// Apple reference date 与 Unix 纪元的偏移秒数。
pub const APPLE_EPOCH_OFFSET_SECS: f64 = 978_307_200.0;

pub fn unix_to_apple_epoch(unix_secs: f64) -> f64 {
    unix_secs - APPLE_EPOCH_OFFSET_SECS
}

pub fn apple_to_unix_epoch(apple_secs: f64) -> f64 {
    apple_secs + APPLE_EPOCH_OFFSET_SECS
}

pub const KIND_CLIENT: &str = "client";
pub const KIND_UPSTREAM: &str = "upstream";
pub const KIND_NOTIFY: &str = "notify";

/// 每类事件的缓冲上限(Swift `maxRecentEventsPerKind`)。
pub const MAX_RECENT_EVENTS_PER_KIND: usize = 200;

/// 客户端取消的记账状态码:不计成功也不计失败。
pub const STATUS_CLIENT_DISCONNECTED: i64 = 499;

/// 入站请求使用的传输形态。旧事件没有该字段时保持 `None`，避免把历史
/// HTTP 请求误判成 SSE 或 WebSocket。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeTransport {
    Http,
    Sse,
    Websocket,
}

impl RuntimeTransport {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Sse => "sse",
            Self::Websocket => "websocket",
        }
    }
}

/// 事件消息词表(docs/architecture.md §5.1)。
///
/// `RuntimeEvent.message` 只放机器可读 token(或「token: 原因」形状),多 token 用 `"; "`
/// 连接;中文翻译全部在 UI 层(Swift `RuntimeEventPresentation`)。改词表必须同步
/// spec §5.1、Swift 映射与两边清单测试,否则 UI 摘要会退回原始串。
pub mod message_tokens {
    /// 多 token 连接符。
    pub const JOIN: &str = "; ";
    /// `bridge <openai|openai-responses>`:该请求经协议桥接。
    pub const BRIDGE_PREFIX: &str = "bridge ";

    /// 入站方言透传生效(后接 chat|responses):出站即客户端方言,两侧零转换。
    pub const PASSTHROUGH_PREFIX: &str = "passthrough ";
    /// `deferred_rounds <n>`:兼容历史 token；任一可重试故障跨轮后记录总轮数 n(>1)。
    pub const DEFERRED_ROUNDS_PREFIX: &str = "deferred_rounds ";
    /// 该请求无 tools、仅单条 user 消息,且未命中任何已知的 CC 内部请求指纹。
    ///
    /// 只陈述事实不猜用途:CC 主对话恒定带 tools,所以这个形状基本只可能是内部辅助请求。
    /// 命中即提示「指纹可能随 CC 升级失配」——否则失配会静默退化成「普通请求」无人察觉。
    pub const UNMATCHED_NO_TOOLS: &str = "unmatched_no_tools";
    /// 全轮耗尽后的最终失败(响应体里也是这个 error)。
    pub const UPSTREAM_RETRYABLE_STATUS: &str = "upstream_retryable_status";
    /// 整轮结束无任何可重试状态也无传输错误(如全部入口被守卫跳过)。
    pub const ALL_ENDPOINTS_FAILED: &str = "all endpoints failed";
    /// 入站鉴权失败(401)。
    pub const INBOUND_AUTH_REQUIRED: &str = "inbound_auth_required";
    /// openai 系入口 + 请求带 tools,被守卫跳过(400 upstream 事件)。
    pub const OPENAI_TOOLS_UNSUPPORTED: &str = "openai_tools_unsupported";
    /// 请求体解析失败(400 client 事件)。
    pub const BODY_NOT_JSON: &str = "body is not JSON";
    /// `/v1/messages` 请求体不满足 Anthropic 的最低结构要求。
    pub const ANTHROPIC_REQUEST_INVALID: &str = "anthropic request shape invalid";

    /// 入站 OpenAI 兼容层转换失败(后接原因,如 missing model)。
    pub const INBOUND_CONVERT_FAILED_PREFIX: &str = "inbound_convert_failed: ";
    pub const BODY_NOT_OBJECT: &str = "body is not an object";
    /// `stream interrupted: <原因>`:已回写响应头后的断流/吐字超时。
    pub const STREAM_INTERRUPTED_PREFIX: &str = "stream interrupted: ";
    /// `client_disconnected*`:旧版客户端取消/连接断开 token（与 499 状态码成对）。
    pub const CLIENT_DISCONNECTED_PREFIX: &str = "client_disconnected";

    /// 组合 token:None/空串跳过;全空返回 None(事件不落 message 键)。
    pub fn join(parts: &[Option<String>]) -> Option<String> {
        let kept: Vec<&str> = parts
            .iter()
            .filter_map(|p| p.as_deref())
            .filter(|p| !p.is_empty())
            .collect();
        if kept.is_empty() {
            None
        } else {
            Some(kept.join(JOIN))
        }
    }
}

/// 事件阶段:进行中或已完成。事件生产者显式写入；缺失仅表示未记录，不推断完成。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuntimeEventPhase {
    #[serde(rename = "inFlight")]
    InFlight,
    #[serde(rename = "completed")]
    Completed,
}

/// 请求/尝试的最终结果。None 用于 in-flight、非请求事件或未报告结果。
///
/// 不能仅靠 HTTP 状态判断最终结果：响应头已经是 200 后仍可能发生流中断，
/// 此时线上状态仍是 200，但最终结果必须记为 failed。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeEventOutcome {
    Succeeded,
    Failed,
    Cancelled,
}

/// 结构化失败分类。字符串值是 stats/admin API 的稳定契约。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeFailureKind {
    ResponseTimeout,
    ResponseWaitTimeout,
    NoResponseRetryExhausted,
    ConnectionFailed,
    InvalidResponse,
    UpstreamHttpStatus,
    StreamIdleTimeout,
    StreamInterrupted,
    ResponseObservationFailed,
    UpstreamResponseIncomplete,
    UpstreamResponseFailed,
    EndpointsExhausted,
    ClientCancelled,
    ClientDisconnected,
    ClientRequestRejected,
    LocalAdmissionRejected,
}

impl RuntimeFailureKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ResponseTimeout => "response_timeout",
            Self::ResponseWaitTimeout => "response_wait_timeout",
            Self::NoResponseRetryExhausted => "no_response_retry_exhausted",
            Self::ConnectionFailed => "connection_failed",
            Self::InvalidResponse => "invalid_response",
            Self::UpstreamHttpStatus => "upstream_http_status",
            Self::StreamIdleTimeout => "stream_idle_timeout",
            Self::StreamInterrupted => "stream_interrupted",
            Self::ResponseObservationFailed => "response_observation_failed",
            Self::UpstreamResponseIncomplete => "upstream_response_incomplete",
            Self::UpstreamResponseFailed => "upstream_response_failed",
            Self::EndpointsExhausted => "endpoints_exhausted",
            Self::ClientCancelled => "client_cancelled",
            Self::ClientDisconnected => "client_disconnected",
            Self::ClientRequestRejected => "client_request_rejected",
            Self::LocalAdmissionRejected => "local_admission_rejected",
        }
    }
}

/// 入站客户端类型。字符串值是 stats/admin API 的稳定契约;判定只看入站
/// UA 与入站方言,不猜请求体内容。None = 升级前的旧事件,或请求在读到
/// 入站信息前就被拒。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    /// pi coding agent, independent of the upstream protocol or OAuth identity.
    Pi,
    ClaudeCode,
    Codex,
    /// Google Gemini CLI; identified from its documented GeminiCLI User-Agent.
    GeminiCli,
    /// Grok Build CLI；其公开客户端产品名仍沿用 `grok-shell`。
    GrokBuild,
    /// 常见第三方 Agent/桌面客户端；仅在 UA 明确包含产品标识时归因。
    Cursor,
    Cline,
    RooCode,
    Continue,
    Aider,
    OpenCode,
    Goose,
    OpenWebUi,
    Windsurf,
    KiloCode,
    LiteLlm,
    Ollama,
    LmStudio,
    Chatbox,
    /// DeepSeek Harness 官方出站身份(`deepseek-harness/<version> ...`)。
    #[serde(rename = "deepseek_harness")]
    DeepSeekHarness,
    /// WorkBuddy 官方客户端身份(`WorkBuddy/<version> ...`)。
    #[serde(rename = "workbuddy")]
    WorkBuddy,
    /// 经 OpenAI 兼容层入站但 UA 不是已知客户端。
    OpenaiCompat,
    /// Anthropic 入站且 UA 不是已知客户端(含缺 UA)。
    Unknown,
}

impl ClientKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
            Self::GeminiCli => "gemini_cli",
            Self::GrokBuild => "grok_build",
            Self::Cursor => "cursor",
            Self::Cline => "cline",
            Self::RooCode => "roo_code",
            Self::Continue => "continue",
            Self::Aider => "aider",
            Self::OpenCode => "open_code",
            Self::Goose => "goose",
            Self::OpenWebUi => "open_web_ui",
            Self::Windsurf => "windsurf",
            Self::KiloCode => "kilo_code",
            Self::LiteLlm => "lite_llm",
            Self::Ollama => "ollama",
            Self::LmStudio => "lm_studio",
            Self::Chatbox => "chatbox",
            Self::DeepSeekHarness => "deepseek_harness",
            Self::WorkBuddy => "workbuddy",
            Self::OpenaiCompat => "openai_compat",
            Self::Unknown => "unknown",
        }
    }

    /// UA 优先(claude-cli / codex / grok-shell 各有稳定产品名),UA 认不出再按
    /// `Originator` 产品标识判断，最后按入站方言兜底。`Originator` 是 Codex
    /// Desktop 在部分 WebRTC/Live 请求中唯一稳定的客户端身份；只看 UA 会把
    /// 这些请求错误记成 `openai_compat`。
    ///
    /// OpenAI 兼容层入站的未知 UA 记 openai_compat 而非 unknown ——「走哪个兼容层」
    /// 本身就是排障时最想知道的信息。
    pub fn detect(user_agent: Option<&str>, openai_inbound: bool) -> Self {
        Self::detect_with_originator(user_agent, None, openai_inbound)
    }

    /// Detect a client using both transport identity headers.  The originator
    /// value is deliberately treated as a product hint (not an authorization
    /// signal); it is bounded and normalized by the caller/header parser.
    pub fn detect_with_originator(
        user_agent: Option<&str>,
        originator: Option<&str>,
        openai_inbound: bool,
    ) -> Self {
        // Pi's explicit marker is the protocol-independent identity contract;
        // preserve it even when a gateway adds a generic/foreign User-Agent.
        if originator.is_some_and(|value| value.trim().eq_ignore_ascii_case("pi")) {
            return Self::Pi;
        }
        if let Some(ua) = user_agent {
            let ua = ua.trim();
            let pi_ua = ua.to_ascii_lowercase();
            if (pi_ua.starts_with("pi (") && pi_ua.ends_with(')'))
                || pi_ua.strip_prefix("pi/").is_some_and(|version| {
                    version.as_bytes().first().is_some_and(u8::is_ascii_digit)
                })
                || pi_ua == "pi-coding-agent"
            {
                return Self::Pi;
            }
            let lower = ua.to_ascii_lowercase();
            if lower.starts_with("claude-cli/")
                || lower.starts_with("claude-code/")
                || lower.starts_with("claude-user (claude-code/")
            {
                return Self::ClaudeCode;
            }
            if is_codex_user_agent(&lower) {
                return Self::Codex;
            }
            if lower.starts_with("geminicli/")
                || lower.starts_with("geminicli-")
                || (lower.starts_with("cloudcodevscode/")
                    && lower.contains("proxy_client=geminicli"))
            {
                return Self::GeminiCli;
            }
            // Grok Build 的 CLI UA 是 `grok-shell/<version>`；分页器会在它前面再带
            // `grok-pager/...`，所以按 CPA 一样匹配 UA 中的 grok-shell 产品标识。
            if lower.contains("grok-shell") {
                return Self::GrokBuild;
            }
            if let Some(kind) = detect_known_agent_user_agent(&lower) {
                return kind;
            }
        }
        if let Some(originator) = originator
            && is_codex_originator(originator)
        {
            return Self::Codex;
        }
        if openai_inbound {
            Self::OpenaiCompat
        } else {
            Self::Unknown
        }
    }
}

/// Recognize high-confidence third-party client markers without guessing from
/// generic SDK/browser UAs.  This list is intentionally explicit: UA strings
/// are caller-controlled and a broad substring match would create false
/// product attribution.  Add a token only when the product emits a stable
/// marker and cover it with a regression test.
fn detect_known_agent_user_agent(value: &str) -> Option<ClientKind> {
    let starts_with = |prefixes: &[&str]| prefixes.iter().any(|prefix| value.starts_with(prefix));
    if starts_with(&["cursor/", "cursor-agent/"]) {
        return Some(ClientKind::Cursor);
    }
    if starts_with(&["cline/", "cline-"]) {
        return Some(ClientKind::Cline);
    }
    if starts_with(&["roo-code/", "roo_cline/", "roocode/"]) {
        return Some(ClientKind::RooCode);
    }
    if starts_with(&["continue/", "continue-"]) {
        return Some(ClientKind::Continue);
    }
    if starts_with(&["aider/"]) {
        return Some(ClientKind::Aider);
    }
    if starts_with(&["opencode/", "opencode-"]) {
        return Some(ClientKind::OpenCode);
    }
    if starts_with(&["goose/"]) {
        return Some(ClientKind::Goose);
    }
    if starts_with(&["open-webui/", "openwebui/", "open webui/"]) {
        return Some(ClientKind::OpenWebUi);
    }
    if starts_with(&["windsurf/", "codeium/"]) {
        return Some(ClientKind::Windsurf);
    }
    if starts_with(&["kilo-code/", "kilocode/"]) {
        return Some(ClientKind::KiloCode);
    }
    if starts_with(&["litellm/"]) {
        return Some(ClientKind::LiteLlm);
    }
    if starts_with(&["ollama/"]) {
        return Some(ClientKind::Ollama);
    }
    if starts_with(&["lm-studio/", "lmstudio/"]) {
        return Some(ClientKind::LmStudio);
    }
    if starts_with(&["chatbox/"]) {
        return Some(ClientKind::Chatbox);
    }
    // DeepSeek Harness 官方 LLM attribution: `deepseek-harness/<version> (+url)`.
    if starts_with(&["deepseek-harness/"]) {
        return Some(ClientKind::DeepSeekHarness);
    }
    // WorkBuddy 常见桌面端形态以 `WorkBuddy/<version>` 开头;部分 CLI
    // 请求把 `CLI/<version>` 放在最前,但仍带有明确的 `WorkBuddy AI/<version>` 段。
    if starts_with(&["workbuddy/"]) || (starts_with(&["cli/"]) && value.contains("workbuddy ai/")) {
        return Some(ClientKind::WorkBuddy);
    }
    None
}

/// Recognize the first-party Codex User-Agent prefix without treating an
/// arbitrary product name such as `notcodex-proxy` as Codex.
fn is_codex_user_agent(value: &str) -> bool {
    value.starts_with("codex/")
        || value.starts_with("codex ")
        || value.starts_with("codex_")
        || value.starts_with("codex-")
}

/// Return whether an originator is one of the first-party Codex values sent
/// by the CLI, TUI, VS Code, Codex Work, ChatGPT remote clients, or the local
/// app-server bridge.
///
/// The value is an attribution hint only. Keep this list explicit rather
/// than accepting every `codex_*` string so an arbitrary OpenAI-compatible
/// client cannot relabel itself as Codex. A slash or whitespace suffix is
/// accepted for versioned product values such as `Codex Desktop/1.2`; the
/// upstream app-server contract also permits the explicit `Codex ...` form.
pub fn is_codex_originator(value: &str) -> bool {
    codex_originator_variant(value).is_some()
}

/// Map a first-party Codex originator to the stable analytics variant.
pub fn codex_originator_variant(value: &str) -> Option<&'static str> {
    let value = value.trim().to_ascii_lowercase();
    let matches = |token: &str| {
        value == token
            || value
                .strip_prefix(token)
                .is_some_and(|suffix| suffix.starts_with('/') || suffix.starts_with(' '))
    };
    [
        ("codex_work_desktop", "work_desktop"),
        ("codex_work_web", "work_web"),
        ("codex_work_mobile", "work_mobile"),
        ("codex_work_cca", "work_cca"),
        ("chatgpt_cca", "chatgpt_cca"),
        ("codex_desktop", "desktop"),
        ("codex_atlas", "chatgpt_atlas"),
        ("codex_chatgpt_desktop", "chatgpt_desktop"),
        ("codex_chatgpt_android_remote", "chatgpt_android_remote"),
        ("codex_chatgpt_ios_remote", "chatgpt_ios_remote"),
        ("codex_app_server_daemon", "app_server"),
        ("codex-app-server", "app_server"),
        ("codex-app-server-sdk", "app_server_sdk"),
        ("codex_mcp_server", "mcp_server"),
        ("codex_exec", "exec"),
        ("codex-cli", "cli"),
        ("codex_sdk_ts", "sdk"),
        ("codex_tui", "tui"),
        ("codex_cli", "cli"),
        ("codex-backend", "backend"),
        ("codex_vscode", "vscode"),
        ("codex-tui", "tui"),
        ("codex desktop", "desktop"),
        ("codex_cli_rs", "cli"),
    ]
    .into_iter()
    .find_map(|(token, variant)| matches(token).then_some(variant))
    .or_else(|| {
        value
            .strip_prefix("codex ")
            .filter(|suffix| !suffix.is_empty())
            .map(|_| "cli")
    })
}

/// 失败发生在哪个边界，用于区分“尚未收到响应头”和“200 已发出后断流”。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeFailurePhase {
    BeforeResponse,
    ResponseHeaders,
    ResponseStream,
}

impl RuntimeFailurePhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BeforeResponse => "before_response",
            Self::ResponseHeaders => "response_headers",
            Self::ResponseStream => "response_stream",
        }
    }
}

fn is_none<T>(v: &Option<T>) -> bool {
    v.is_none()
}

/// Codex turn metadata JSON 的防御性解析上限。超限只影响观测，不影响请求转发。
pub const CODEX_METADATA_MAX_JSON_BYTES: usize = 64 * 1024;
const CODEX_METADATA_MAX_ID_BYTES: usize = 128;
const CODEX_METADATA_MAX_LABEL_BYTES: usize = 128;
const LOCAL_USER_MAX_BYTES: usize = 32;
const CODEX_METADATA_MAX_AGENT_NAME_BYTES: usize = 256;
const CODEX_METADATA_MAX_PATH_BYTES: usize = 256;
const CODEX_METADATA_MAX_URL_BYTES: usize = 256;
// Runtime SQLite keeps a bounded source copy for local session/workspace
// attribution.  The source copy is deliberately separate from the compact
// display projection below; it never includes request credentials or bodies.
const CODEX_METADATA_MAX_SOURCE_ID_BYTES: usize = 256;
const CODEX_METADATA_MAX_SOURCE_LABEL_BYTES: usize = 512;
const CODEX_METADATA_MAX_SOURCE_PATH_BYTES: usize = 2048;
const CODEX_METADATA_MAX_SOURCE_WORKSPACES: usize = 32;
const CODEX_METADATA_MAX_WORKSPACES: usize = 32;
const CODEX_METADATA_MAX_REMOTE_URLS: usize = 32;
const CODEX_METADATA_MAX_NAMESPACES: usize = 64;
const CODEX_METADATA_MAX_FUNCTIONS_PER_NAMESPACE: usize = 128;
const CODEX_METADATA_MAX_FUNCTIONS_TOTAL: usize = 512;
const CODEX_METADATA_MAX_EXTRAS: usize = 16;
const CODEX_METADATA_MAX_EXTRA_KEY_BYTES: usize = 64;
const CODEX_METADATA_MAX_EXTRA_VALUE_BYTES: usize = 128;

/// Codex 工作区摘要。map 的 key 是折叠后的本地路径，不保存完整用户目录。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexWorkspaceMetadata {
    #[serde(
        rename = "associatedRemoteURLs",
        default,
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub associated_remote_urls: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub latest_git_commit_hash: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub has_changes: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexToolSourceMetadata {
    pub kind: String,
    #[serde(default, skip_serializing_if = "is_none")]
    pub server_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexToolFunctionMetadata {
    #[serde(default, skip_serializing_if = "is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub direct: Option<bool>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub code_mode_name: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub deferred: Option<bool>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub source: Option<CodexToolSourceMetadata>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexToolNamespaceMetadata {
    #[serde(default, skip_serializing_if = "is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub functions: BTreeMap<String, CodexToolFunctionMetadata>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexCompactionMetadata {
    #[serde(default, skip_serializing_if = "is_none")]
    pub trigger: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub implementation: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub strategy: Option<String>,
}

/// 客户端用入站 `X-Sumpter-*` header 补上的项目归因。
///
/// 给 Claude Code / Grok Build 这类**不上行 Codex workspace 结构**的客户端用：cwd 只在
/// 本机，不进推理请求，所以由 wrapper 按启动目录带上。带了工作区路径时 runtime 会升格成
/// `workspace_local`（界面「本地(user)」）；只有项目名、没有路径时仍是 `client_declared`。
///
/// 排在 Codex 结构化 `workspaces` 之后。四个 header 都在出站黑名单里，读完即剥离。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientDeclaredMetadata {
    /// Generated at ingestion, never reconstructed when reading historical events.
    #[serde(default, skip_serializing_if = "is_none")]
    pub workspace_identity: Option<WorkspaceIdentity>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub source_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub collector_version: Option<String>,
    /// Explicit client-declared task identity; never inferred from prompt text.
    #[serde(default, skip_serializing_if = "is_none")]
    pub agent_role: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub agent_name: Option<String>,
    /// 项目名。裸名字或路径皆可，归因时按路径末段取。
    #[serde(default, skip_serializing_if = "is_none")]
    pub project: Option<String>,
    /// 工作区路径，已按 [`sanitize_workspace_path`] 脱敏到尾两段，不含完整绝对路径。
    #[serde(default, skip_serializing_if = "is_none")]
    pub workspace: Option<String>,
    /// Git remote，已去掉凭据与 query/fragment。
    #[serde(rename = "gitRemote", default, skip_serializing_if = "is_none")]
    pub git_remote: Option<String>,
    /// 本机用户名（`X-Sumpter-User`），只用于来源文案「本地(kkl)」，不进项目 identity。
    #[serde(default, skip_serializing_if = "is_none")]
    pub user: Option<String>,
    /// 有界源项目名，仅用于本地 SQLite 复盘；显示/统计仍使用 `project`。
    #[serde(rename = "sourceProject", default, skip_serializing_if = "is_none")]
    pub source_project: Option<String>,
    /// 有界源工作区路径，仅用于本地 SQLite 复盘；不把原始 Git remote 凭据复制进来。
    #[serde(rename = "sourceWorkspace", default, skip_serializing_if = "is_none")]
    pub source_workspace: Option<String>,
    /// 有界源用户名，仅用于本地 SQLite 复盘。
    #[serde(rename = "sourceUser", default, skip_serializing_if = "is_none")]
    pub source_user: Option<String>,
}

impl ClientDeclaredMetadata {
    /// 从入站 header 解析客户端声明的项目归因。项目/工作区/remote/user 全缺时返回
    /// `None`，让未配置的用户与历史事件保持紧凑 wire 形状。
    ///
    /// 畸形输入（控制字符、超长、空值、非法用户名）一律丢弃该字段而不是报错——归因是
    /// 观测能力，不能影响请求转发。
    pub fn from_headers(headers: &[(String, String)]) -> Option<Self> {
        // 一次性 state：这些脱敏函数的 flags 服务于 Codex 观测口径，客户端声明不复用它的
        // redacted/conflict 报告，所以就地丢弃。
        let mut state = CodexMetadataParseState::default();

        let project_raw = Self::clean_header(headers, "x-sumpter-project", &mut state);
        let workspace_raw = Self::clean_header(headers, "x-sumpter-workspace", &mut state);
        let source_id = attribution_source_id(headers);
        let collector_version =
            Self::clean_header(headers, "x-sumpter-collector-version", &mut state).filter(
                |value| {
                    value.len() <= 64
                        && value
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
                },
            );
        let workspace_identity = workspace_raw.as_ref().and_then(|path| {
            WorkspaceIdentity::from_paths(std::slice::from_ref(path), source_id.as_deref())
        });
        let user_raw = Self::clean_header(headers, "x-sumpter-user", &mut state);
        let agent_role = Self::clean_header(headers, "x-sumpter-agent-role", &mut state)
            .and_then(|value| crate::client_attribution::role(&value).map(str::to_owned));
        let agent_name = Self::clean_header(headers, "x-sumpter-agent-name", &mut state)
            .filter(|value| value.len() <= 128);
        let project = project_raw
            .as_deref()
            .and_then(|raw| bounded_nonempty(raw, CODEX_METADATA_MAX_LABEL_BYTES, &mut state));
        let workspace = workspace_raw
            .as_deref()
            .map(|raw| sanitize_workspace_path(raw, &mut state));
        let source_project = project_raw.as_deref().and_then(|raw| {
            source_bounded_nonempty(raw, CODEX_METADATA_MAX_SOURCE_LABEL_BYTES, &mut state)
        });
        let source_workspace = workspace_raw.as_deref().and_then(|raw| {
            source_bounded_nonempty(raw, CODEX_METADATA_MAX_SOURCE_PATH_BYTES, &mut state)
        });
        let git_remote = Self::clean_header(headers, "x-sumpter-git-remote", &mut state)
            .and_then(|raw| sanitize_remote_url(&raw, &mut state));
        let user = user_raw
            .as_deref()
            .and_then(|raw| sanitize_local_user(raw, &mut state));
        let source_user = user_raw.as_deref().and_then(|raw| {
            source_bounded_nonempty(raw, CODEX_METADATA_MAX_SOURCE_LABEL_BYTES, &mut state)
                .and_then(|raw| sanitize_local_user(&raw, &mut state))
        });

        if project.is_none()
            && agent_role.is_none()
            && agent_name.is_none()
            && workspace.is_none()
            && git_remote.is_none()
            && user.is_none()
            && source_project.is_none()
            && source_workspace.is_none()
            && source_user.is_none()
        {
            return None;
        }
        Some(Self {
            workspace_identity,
            source_id,
            collector_version,
            project,
            agent_role,
            agent_name,
            workspace,
            git_remote,
            user,
            source_project,
            source_workspace,
            source_user,
        })
    }

    /// 取 header 并拒掉空值与含控制字符的值（与 analytics 侧 session id 同口径）。
    fn clean_header(
        headers: &[(String, String)],
        name: &str,
        state: &mut CodexMetadataParseState,
    ) -> Option<String> {
        let value = first_header_value(headers, name, state)?;
        // pi uses ASCII-safe URI encoding because fetch headers cannot carry
        // arbitrary Unicode. Only decode explicitly marked attribution fields.
        let value = if first_header_value(headers, "x-sumpter-attribution-encoding", state)
            .as_deref()
            == Some("uri-v1")
        {
            decode_attribution_header(&value)?
        } else {
            value
        };
        if value.chars().any(char::is_control) {
            return None;
        }
        let trimmed = value.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            return None;
        }
        Some(trimmed.to_string())
    }
}

/// Opaque workspace identity and safe display name are deliberately separate.
/// An optional random collector source scopes identical paths on different hosts.
/// This is observation metadata, not authentication or a confidentiality boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceIdentity {
    pub version: u8,
    pub key: String,
    pub name: String,
    pub scoped: bool,
}

impl WorkspaceIdentity {
    fn from_paths(paths: &[String], source: Option<&str>) -> Option<Self> {
        if paths.is_empty() || paths.len() > CODEX_METADATA_MAX_SOURCE_WORKSPACES {
            return None;
        }
        let mut normalized = Vec::new();
        for raw in paths {
            if raw.len() > CODEX_METADATA_MAX_SOURCE_PATH_BYTES || raw.chars().any(char::is_control)
            {
                return None;
            }
            let raw = raw.trim();
            let windows = raw.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                && raw.as_bytes().get(1) == Some(&b':')
                && raw.as_bytes().get(2).is_some_and(|b| b"/\\".contains(b));
            if !raw.starts_with('/') && !windows {
                return None;
            }
            let path = if windows {
                raw.replace('\\', "/")
            } else {
                raw.to_owned()
            };
            let mut parts = Vec::new();
            for part in path
                .split('/')
                .filter(|part| !part.is_empty() && *part != ".")
            {
                if part == ".." {
                    if parts.len() > usize::from(windows) {
                        parts.pop();
                    }
                } else {
                    parts.push(part);
                }
            }
            if parts.is_empty() {
                return None;
            }
            normalized.push(format!(
                "{}:/{}",
                if windows { "windows" } else { "posix" },
                parts.join("/")
            ));
        }
        normalized.sort();
        normalized.dedup();
        let mut name = if normalized.len() == 1 {
            normalized[0].rsplit('/').next()?.to_owned()
        } else {
            "multiple_workspaces".into()
        };
        while name.len() > CODEX_METADATA_MAX_LABEL_BYTES {
            name.pop();
        }
        let encoded = serde_json::to_vec(&("workspace-v2", source, &normalized)).ok()?;
        Some(Self {
            version: 2,
            key: format!("{:x}", Sha256::digest(encoded)),
            name,
            scoped: source.is_some(),
        })
    }
}

fn attribution_source_id(headers: &[(String, String)]) -> Option<String> {
    let mut values = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("x-sumpter-source-id"));
    let value = values.next()?.1.trim();
    if values.any(|(_, other)| other.trim() != value)
        || value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return None;
    }
    Some(value.to_owned())
}

fn decode_attribution_header(value: &str) -> Option<String> {
    if value.len() > 3 * 4096 {
        return None;
    }
    let mut decoded = Vec::with_capacity(value.len());
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            decoded.push((high * 16 + low) as u8);
        } else {
            decoded.push(byte);
        }
    }
    String::from_utf8(decoded).ok()
}

/// Grok Build 采样客户端在推理请求上带的身份 / 会话 header。
///
/// 对照 grok-build `xai-grok-sampler::client::GrokRequestHeaders` 与进程级
/// `x-grok-client-*`：会话、对话、请求、agent、回合、模型覆盖、客户端标识/版本/模式。
/// cwd 与 git 不进推理请求（走 GCS `metadata.json`），项目归因仍靠 wrapper 的
/// `X-Sumpter-*`，本结构只做事件详情观测。
///
/// 不保存凭据、OTel `traceparent`、MCP `x-grok-managed-gateway`、OAuth
/// `x-grok-client-surface`；响应侧 `x-grok-context-window` 也不是客户端身份。
/// `ChatCompletionRequest` 上的 `x_grok_*` 字段在 grok-build 里是
/// `#[serde(skip)]`，wire 身份以 header 为准。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrokMetadata {
    #[serde(rename = "sessionID", default, skip_serializing_if = "is_none")]
    pub session_id: Option<String>,
    #[serde(rename = "convID", default, skip_serializing_if = "is_none")]
    pub conv_id: Option<String>,
    #[serde(rename = "requestID", default, skip_serializing_if = "is_none")]
    pub request_id: Option<String>,
    #[serde(rename = "agentID", default, skip_serializing_if = "is_none")]
    pub agent_id: Option<String>,
    #[serde(rename = "turnIndex", default, skip_serializing_if = "is_none")]
    pub turn_index: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub transient_retry: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub model_override: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub client_identifier: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub client_version: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub client_mode: Option<String>,
    #[serde(rename = "deploymentID", default, skip_serializing_if = "is_none")]
    pub deployment_id: Option<String>,
    /// xAI 账号 ID 观测值，不是 API key。
    #[serde(rename = "userID", default, skip_serializing_if = "is_none")]
    pub user_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub user_agent: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub compactions_remaining: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub compaction_at: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub doom_loop_check: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub exact_repetition_check: Option<String>,
}

impl GrokMetadata {
    /// 从入站 header 解析 Grok 客户端观测字段。全部缺省时返回 `None`，保持旧事件
    /// 紧凑 wire。畸形/超长输入丢弃该字段，不影响转发。
    pub fn from_headers(headers: &[(String, String)]) -> Option<Self> {
        let mut state = CodexMetadataParseState::default();
        let session_id = grok_header(
            headers,
            "x-grok-session-id",
            CODEX_METADATA_MAX_ID_BYTES,
            &mut state,
        );
        let conv_id = grok_header(
            headers,
            "x-grok-conv-id",
            CODEX_METADATA_MAX_ID_BYTES,
            &mut state,
        );
        let request_id = grok_header(
            headers,
            "x-grok-req-id",
            CODEX_METADATA_MAX_ID_BYTES,
            &mut state,
        );
        let agent_id = grok_header(
            headers,
            "x-grok-agent-id",
            CODEX_METADATA_MAX_ID_BYTES,
            &mut state,
        );
        let turn_index = grok_header(
            headers,
            "x-grok-turn-idx",
            CODEX_METADATA_MAX_LABEL_BYTES,
            &mut state,
        );
        let transient_retry = grok_header(
            headers,
            "x-grok-transient-retry",
            CODEX_METADATA_MAX_LABEL_BYTES,
            &mut state,
        );
        let model_override = grok_header(
            headers,
            "x-grok-model-override",
            CODEX_METADATA_MAX_LABEL_BYTES,
            &mut state,
        );
        let client_identifier = grok_header(
            headers,
            "x-grok-client-identifier",
            CODEX_METADATA_MAX_LABEL_BYTES,
            &mut state,
        );
        let client_version = grok_header(
            headers,
            "x-grok-client-version",
            CODEX_METADATA_MAX_LABEL_BYTES,
            &mut state,
        );
        let client_mode = grok_header(
            headers,
            "x-grok-client-mode",
            CODEX_METADATA_MAX_LABEL_BYTES,
            &mut state,
        );
        let deployment_id = grok_header(
            headers,
            "x-grok-deployment-id",
            CODEX_METADATA_MAX_ID_BYTES,
            &mut state,
        );
        let user_id = grok_header(
            headers,
            "x-grok-user-id",
            CODEX_METADATA_MAX_ID_BYTES,
            &mut state,
        );
        let compactions_remaining = grok_header(
            headers,
            "x-compactions-remaining",
            CODEX_METADATA_MAX_LABEL_BYTES,
            &mut state,
        );
        let compaction_at = grok_header(
            headers,
            "x-compaction-at",
            CODEX_METADATA_MAX_LABEL_BYTES,
            &mut state,
        );
        let doom_loop_check = grok_header(
            headers,
            "x-grok-doom-loop-check",
            CODEX_METADATA_MAX_LABEL_BYTES,
            &mut state,
        );
        let exact_repetition_check = grok_header(
            headers,
            "x-grok-exact-repetition-check",
            CODEX_METADATA_MAX_LABEL_BYTES,
            &mut state,
        );

        let has_grok_fields = session_id.is_some()
            || conv_id.is_some()
            || request_id.is_some()
            || agent_id.is_some()
            || turn_index.is_some()
            || transient_retry.is_some()
            || model_override.is_some()
            || client_identifier.is_some()
            || client_version.is_some()
            || client_mode.is_some()
            || deployment_id.is_some()
            || user_id.is_some()
            || compactions_remaining.is_some()
            || compaction_at.is_some()
            || doom_loop_check.is_some()
            || exact_repetition_check.is_some();

        let user_agent = grok_header(
            headers,
            "user-agent",
            CODEX_METADATA_MAX_AGENT_NAME_BYTES,
            &mut state,
        )
        .filter(|ua| grok_user_agent_is_relevant(ua, has_grok_fields));

        if !has_grok_fields && user_agent.is_none() {
            return None;
        }
        Some(Self {
            session_id,
            conv_id,
            request_id,
            agent_id,
            turn_index,
            transient_retry,
            model_override,
            client_identifier,
            client_version,
            client_mode,
            deployment_id,
            user_id,
            user_agent,
            compactions_remaining,
            compaction_at,
            doom_loop_check,
            exact_repetition_check,
        })
    }

    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

fn grok_header(
    headers: &[(String, String)],
    name: &str,
    max_bytes: usize,
    state: &mut CodexMetadataParseState,
) -> Option<String> {
    let value = first_header_value(headers, name, state)?;
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    bounded_nonempty(trimmed, max_bytes, state)
}

fn grok_user_agent_is_relevant(user_agent: &str, has_grok_fields: bool) -> bool {
    let lower = user_agent.to_ascii_lowercase();
    has_grok_fields
        || lower.contains("grok-shell")
        || lower.contains("grok-pager")
        || lower.contains("grok-desktop")
}

/// Codex Responses 的有界安全观测形状。
///
/// canonical 来源是请求体 `client_metadata["x-codex-turn-metadata"]`；flat body 与
/// HTTP header 只作兼容回退。结构不保存鉴权、prompt、turn state 或 tracing 原值；
/// `source*` 字段只保留有界的 installation/workspace 原值，供本地 SQLite 复盘归属。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexMetadata {
    #[serde(default, skip_serializing_if = "is_none")]
    pub workspace_identity: Option<WorkspaceIdentity>,
    /// 稳定 SHA-256 短指纹，不是安装 ID 原文。
    #[serde(rename = "installationID", default, skip_serializing_if = "is_none")]
    pub installation_id: Option<String>,
    /// 本地复盘用的有界源 installation ID；兼容展示字段仍保留短指纹。
    #[serde(
        rename = "sourceInstallationID",
        default,
        skip_serializing_if = "is_none"
    )]
    pub source_installation_id: Option<String>,
    #[serde(rename = "sessionID", default, skip_serializing_if = "is_none")]
    pub session_id: Option<String>,
    #[serde(rename = "threadID", default, skip_serializing_if = "is_none")]
    pub thread_id: Option<String>,
    /// Codex multi-agent 路径，例如 `/root` 或 `/root/worker`。
    #[serde(default, skip_serializing_if = "is_none")]
    pub agent_name: Option<String>,
    #[serde(rename = "turnID", default, skip_serializing_if = "is_none")]
    pub turn_id: Option<String>,
    #[serde(rename = "windowID", default, skip_serializing_if = "is_none")]
    pub window_id: Option<String>,
    #[serde(rename = "windowNumber", default, skip_serializing_if = "is_none")]
    pub window_number: Option<u64>,
    #[serde(rename = "contextWindowID", default, skip_serializing_if = "is_none")]
    pub context_window_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub request_kind: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub history_initialization: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub analytics_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub mcp_attribution: Option<CodexMcpAttribution>,
    #[serde(
        rename = "forkedFromThreadID",
        default,
        skip_serializing_if = "is_none"
    )]
    pub forked_from_thread_id: Option<String>,
    #[serde(
        rename = "forkedFromOrdinalExclusive",
        default,
        skip_serializing_if = "is_none"
    )]
    pub forked_from_ordinal_exclusive: Option<u64>,
    #[serde(rename = "parentThreadID", default, skip_serializing_if = "is_none")]
    pub parent_thread_id: Option<String>,
    #[serde(rename = "parentTurnID", default, skip_serializing_if = "is_none")]
    pub parent_turn_id: Option<String>,
    #[serde(rename = "rootTurnID", default, skip_serializing_if = "is_none")]
    pub root_turn_id: Option<String>,
    /// `x-openai-subagent` 的兼容 header 值，例如 thread spawn 的 `collab_spawn`。
    #[serde(default, skip_serializing_if = "is_none")]
    pub subagent_header: Option<String>,
    /// canonical 值；thread spawn 对应 `thread_spawn`，与 header 值刻意不同。
    #[serde(default, skip_serializing_if = "is_none")]
    pub subagent_kind: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub thread_source: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub turn_trigger: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub sandbox: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub sandbox_mode: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub auto_review_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub node_repl_auto_review_required: Option<bool>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub node_repl_disabled: Option<bool>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub history_ingest_requested: Option<bool>,
    #[serde(
        rename = "turnStartedAtUnixMS",
        default,
        skip_serializing_if = "is_none"
    )]
    pub turn_started_at_unix_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub workspaces: BTreeMap<String, CodexWorkspaceMetadata>,
    /// 本地复盘用的有界源工作区路径；统计投影仍只使用 `workspaces` 的脱敏键。
    #[serde(
        rename = "sourceWorkspacePaths",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub source_workspace_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tool_namespaces_info: BTreeMap<String, CodexToolNamespaceMetadata>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub compaction: Option<CodexCompactionMetadata>,
    /// 通过 Codex 自身 key/value 约束且不属于保留字段的扩展元数据。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extras: BTreeMap<String, String>,
    /// 其余安全 transport 投影。
    #[serde(default, skip_serializing_if = "is_none")]
    pub originator: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub beta_features: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub memgen_request: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub responses_lite: Option<String>,
    #[serde(
        rename = "wsStreamRequestStartMS",
        default,
        skip_serializing_if = "is_none"
    )]
    pub ws_stream_request_start_ms: Option<i64>,
    /// 实际观察到的来源，按解析优先级排列。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    /// 只记录被主动脱敏/忽略的字段名，不记录对应原值。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redacted_fields: Vec<String>,
    #[serde(default)]
    pub malformed: bool,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub has_conflicts: bool,
    /// `field:ignoredSource`；canonical 值总是优先，冲突列表不含原值。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<String>,
    #[serde(default)]
    pub is_subagent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct CodexMetadataCandidate {
    installation_id: Option<String>,
    source_installation_id: Option<String>,
    session_id: Option<String>,
    thread_id: Option<String>,
    agent_name: Option<String>,
    turn_id: Option<String>,
    window_id: Option<String>,
    window_number: Option<u64>,
    context_window_id: Option<String>,
    request_kind: Option<String>,
    history_initialization: Option<String>,
    analytics_enabled: Option<bool>,
    mcp_attribution: Option<CodexMcpAttribution>,
    forked_from_thread_id: Option<String>,
    forked_from_ordinal_exclusive: Option<u64>,
    parent_thread_id: Option<String>,
    parent_turn_id: Option<String>,
    root_turn_id: Option<String>,
    subagent_header: Option<String>,
    subagent_kind: Option<String>,
    thread_source: Option<String>,
    turn_trigger: Option<String>,
    sandbox: Option<String>,
    sandbox_mode: Option<String>,
    auto_review_enabled: Option<bool>,
    node_repl_auto_review_required: Option<bool>,
    node_repl_disabled: Option<bool>,
    history_ingest_requested: Option<bool>,
    turn_started_at_unix_ms: Option<i64>,
    workspaces: Option<BTreeMap<String, CodexWorkspaceMetadata>>,
    source_workspace_paths: Option<Vec<String>>,
    tool_namespaces_info: Option<BTreeMap<String, CodexToolNamespaceMetadata>>,
    compaction: Option<CodexCompactionMetadata>,
    extras: BTreeMap<String, String>,
    originator: Option<String>,
    beta_features: Option<String>,
    memgen_request: Option<String>,
    responses_lite: Option<String>,
    ws_stream_request_start_ms: Option<i64>,
}

impl CodexMetadataCandidate {
    fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Default)]
struct CodexMetadataParseState {
    observed: bool,
    malformed: bool,
    truncated: bool,
    sources: Vec<String>,
    redacted_fields: Vec<String>,
    conflicts: Vec<String>,
}

impl CodexMetadataParseState {
    fn source(&mut self, source: &str) {
        self.observed = true;
        push_unique(&mut self.sources, source.to_string());
    }

    fn redact(&mut self, field: &str) {
        self.observed = true;
        push_unique(&mut self.redacted_fields, field.to_string());
    }

    fn conflict(&mut self, field: &str, ignored_source: &str) {
        self.observed = true;
        push_unique(&mut self.conflicts, format!("{field}:{ignored_source}"));
    }
}

impl CodexMetadata {
    /// 从 Responses 请求体与原始 header 中解析 Codex 元数据。
    ///
    /// 优先级：canonical body > flat body > canonical header > direct headers >
    /// `thread-id`/`x-client-request-id` 与 `session-id` identity fallback。
    /// 任意畸形/超限输入只会设置 flags，调用者应继续原样转发请求。
    pub fn from_request(headers: &[(String, String)], body: Option<&Value>) -> Option<Self> {
        let mut state = CodexMetadataParseState::default();
        let mut merged = CodexMetadataCandidate::default();

        // WebSocket `response.create` frames and a few Live clients put the
        // product marker directly on the envelope instead of inside
        // `client_metadata`.  It is still only an observational hint, but
        // retaining it here lets client attribution survive a generic UA.
        if let Some(object) = body.and_then(Value::as_object)
            && let Some(originator) = object_string(
                object,
                "originator",
                CODEX_METADATA_MAX_LABEL_BYTES,
                &mut state,
            )
        {
            state.source("bodyOriginator");
            merge_candidate(
                &mut merged,
                CodexMetadataCandidate {
                    originator: Some(originator),
                    ..CodexMetadataCandidate::default()
                },
                "bodyOriginator",
                &mut state,
            );
        }

        if let Some(client_metadata) = body.and_then(Value::as_object).and_then(|body| {
            object_value(body, "client_metadata").or_else(|| object_value(body, "clientMetadata"))
        }) {
            match client_metadata {
                Value::Object(object) => {
                    record_redacted_client_metadata(object, &mut state);
                    if let Some(canonical) = object.get("x-codex-turn-metadata") {
                        state.source("bodyCanonical");
                        if let Some(candidate) = parse_canonical_value(canonical, &mut state) {
                            merge_candidate(&mut merged, candidate, "bodyCanonical", &mut state);
                        }
                    }
                    let flat = parse_flat_client_metadata(object, &mut state);
                    merge_candidate(&mut merged, flat, "bodyFlat", &mut state);
                }
                Value::Null => {}
                _ => {
                    state.observed = true;
                    state.malformed = true;
                }
            }
        }

        if let Some(raw) = first_header_value(headers, "x-codex-turn-metadata", &mut state) {
            state.source("headerCanonical");
            if let Some(candidate) = parse_metadata_json(&raw, &mut state) {
                merge_candidate(&mut merged, candidate, "headerCanonical", &mut state);
            }
        }

        record_redacted_headers(headers, &mut state);
        let direct = parse_direct_headers(headers, &mut state);
        merge_candidate(&mut merged, direct, "headers", &mut state);
        let fallback = parse_identity_fallback(headers, &mut state);
        merge_candidate(&mut merged, fallback, "identityFallback", &mut state);

        if !state.observed && merged.is_empty() {
            return None;
        }

        let internal = matches!(
            merged.thread_source.as_deref(),
            Some("guardian_review" | "memory_consolidation")
        ) || matches!(
            merged
                .subagent_kind
                .as_deref()
                .or(merged.subagent_header.as_deref()),
            Some("guardian" | "memory_consolidation")
        );
        let is_subagent = !internal
            && (merged.subagent_header.is_some()
                || merged.subagent_kind.is_some()
                || merged.thread_source.as_deref() == Some("subagent"));
        // A fork records inherited history, not an explicit parent-task relationship.
        let parent_thread_id = merged.parent_thread_id;

        let workspace_identity = if state.truncated {
            None
        } else {
            let source = attribution_source_id(headers);
            WorkspaceIdentity::from_paths(
                merged.source_workspace_paths.as_deref().unwrap_or_default(),
                source.as_deref().or(merged.installation_id.as_deref()),
            )
        };

        Some(Self {
            workspace_identity,
            installation_id: merged.installation_id,
            source_installation_id: merged.source_installation_id,
            session_id: merged.session_id,
            thread_id: merged.thread_id,
            agent_name: merged.agent_name,
            turn_id: merged.turn_id,
            window_id: merged.window_id,
            window_number: merged.window_number,
            context_window_id: merged.context_window_id,
            request_kind: merged.request_kind,
            history_initialization: merged.history_initialization,
            analytics_enabled: merged.analytics_enabled,
            mcp_attribution: merged.mcp_attribution,
            forked_from_thread_id: merged.forked_from_thread_id,
            forked_from_ordinal_exclusive: merged.forked_from_ordinal_exclusive,
            parent_thread_id,
            parent_turn_id: merged.parent_turn_id,
            root_turn_id: merged.root_turn_id,
            subagent_header: merged.subagent_header,
            subagent_kind: merged.subagent_kind,
            thread_source: merged.thread_source,
            turn_trigger: merged.turn_trigger,
            sandbox: merged.sandbox,
            sandbox_mode: merged.sandbox_mode,
            auto_review_enabled: merged.auto_review_enabled,
            node_repl_auto_review_required: merged.node_repl_auto_review_required,
            node_repl_disabled: merged.node_repl_disabled,
            history_ingest_requested: merged.history_ingest_requested,
            turn_started_at_unix_ms: merged.turn_started_at_unix_ms,
            workspaces: merged.workspaces.unwrap_or_default(),
            source_workspace_paths: merged.source_workspace_paths.unwrap_or_default(),
            tool_namespaces_info: merged.tool_namespaces_info.unwrap_or_default(),
            compaction: merged.compaction,
            extras: merged.extras,
            originator: merged.originator,
            beta_features: merged.beta_features,
            memgen_request: merged.memgen_request,
            responses_lite: merged.responses_lite,
            ws_stream_request_start_ms: merged.ws_stream_request_start_ms,
            sources: state.sources,
            redacted_fields: state.redacted_fields,
            malformed: state.malformed,
            truncated: state.truncated,
            has_conflicts: !state.conflicts.is_empty(),
            conflicts: state.conflicts,
            is_subagent,
        })
    }

    /// 是否有可展示的 Codex 身份。Grok 请求常带 OTel `traceparent`，解析器会因此
    /// 落一条只有 redacted/sources 的空 Codex 元数据；事件详情不能把它当成代理身份。
    pub fn has_request_identity(&self) -> bool {
        self.installation_id.is_some()
            || self.source_installation_id.is_some()
            || self.session_id.is_some()
            || self.thread_id.is_some()
            || self.agent_name.is_some()
            || self.turn_id.is_some()
            || self.window_id.is_some()
            || self.context_window_id.is_some()
            || self.request_kind.is_some()
            || self.forked_from_thread_id.is_some()
            || self.parent_thread_id.is_some()
            || self.parent_turn_id.is_some()
            || self.root_turn_id.is_some()
            || self.subagent_header.is_some()
            || self.subagent_kind.is_some()
            || self.thread_source.is_some()
            || self.sandbox.is_some()
            || self.sandbox_mode.is_some()
            || !self.workspaces.is_empty()
            || self.originator.is_some()
            || self.is_subagent
    }
}

/// Stable classification of Codex thread sources for analytics and display.
///
/// `ThreadSource::Feature(String)` is intentionally open-ended in Codex, so
/// the raw `threadSource` remains the detail value while this enum provides a
/// bounded dimension.  This classification is observational only; it must not
/// affect routing, authorization, or billing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexThreadClass {
    User,
    Ambient,
    System,
    Title,
    Automation,
    AutomatedReview,
    GuardianReview,
    MemoryConsolidation,
    Subagent,
    Feature,
    Unknown,
}

impl CodexThreadClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Ambient => "ambient",
            Self::System => "system",
            Self::Title => "title",
            Self::Automation => "automation",
            Self::AutomatedReview => "automated_review",
            Self::GuardianReview => "guardian_review",
            Self::MemoryConsolidation => "memory_consolidation",
            Self::Subagent => "subagent",
            Self::Feature => "feature",
            Self::Unknown => "unknown",
        }
    }
}

/// Shared role projection; explicit internal origins are not spawned agents.
pub fn codex_agent_role(metadata: &CodexMetadata) -> &'static str {
    match codex_thread_class(Some(metadata)) {
        CodexThreadClass::GuardianReview => return "guardian",
        CodexThreadClass::MemoryConsolidation => return "memory",
        CodexThreadClass::AutomatedReview => return "review",
        CodexThreadClass::Title => return "title",
        CodexThreadClass::Automation => return "automation",
        CodexThreadClass::System => return "system",
        CodexThreadClass::Ambient => return "ambient",
        _ => {}
    }
    match metadata
        .subagent_kind
        .as_deref()
        .or(metadata.subagent_header.as_deref())
    {
        Some("thread_spawn" | "collab_spawn" | "compact" | "subagent") => "subagent",
        Some(_) => "unknown",
        None if metadata.thread_source.as_deref() == Some("subagent") => "subagent",
        None if matches!(
            metadata.thread_source.as_deref(),
            Some("cli" | "tui" | "vscode" | "desktop" | "user")
        ) =>
        {
            "root"
        }
        _ => "unknown",
    }
}

/// Bounded request-purpose dimension, independent of routing RequestPurpose.
pub fn codex_request_kind(metadata: Option<&CodexMetadata>) -> &'static str {
    let Some(m) = metadata else {
        return "unknown";
    };
    if let Some(kind) = m
        .request_kind
        .as_deref()
        .and_then(crate::client_attribution::ObservedRequestKind::parse)
        && kind != crate::client_attribution::ObservedRequestKind::Unknown
    {
        return kind.as_str();
    }
    for raw in [
        m.request_kind.as_deref(),
        m.thread_source.as_deref(),
        m.subagent_header.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(kind) = crate::client_attribution::native_task(raw) {
            return kind;
        }
    }
    "unknown"
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexMcpAttribution {
    pub status: String,
    #[serde(default, skip_serializing_if = "is_none")]
    pub error_reason: Option<String>,
    pub source_count: u64,
}

/// Whether an event can be safely attributed to a project dimension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexAttributionScope {
    Project,
    InternalFeature,
    Unknown,
}

impl CodexAttributionScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::InternalFeature => "internal_feature",
            Self::Unknown => "unknown",
        }
    }
}

/// Classify the raw Codex thread source without treating arbitrary feature
/// names as project identities.
pub fn codex_thread_class(metadata: Option<&CodexMetadata>) -> CodexThreadClass {
    let Some(metadata) = metadata else {
        return CodexThreadClass::Unknown;
    };
    let source = metadata
        .thread_source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(source) = source else {
        // Compatibility headers also identify internal Codex sessions. Keep
        // the original threadSource absent rather than fabricating canonical data.
        let kind = metadata
            .subagent_kind
            .as_deref()
            .or(metadata.subagent_header.as_deref());
        return match kind {
            Some("guardian") => CodexThreadClass::GuardianReview,
            Some("memory_consolidation") => CodexThreadClass::MemoryConsolidation,
            Some("review") => CodexThreadClass::AutomatedReview,
            Some("thread_spawn" | "collab_spawn" | "compact") => CodexThreadClass::Subagent,
            _ if metadata.request_kind.as_deref() == Some("memory")
                || metadata.memgen_request.as_deref() == Some("true") =>
            {
                CodexThreadClass::MemoryConsolidation
            }
            _ => CodexThreadClass::Unknown,
        };
    };
    let source = source.trim();
    if source.is_empty() {
        return CodexThreadClass::Unknown;
    }
    match source {
        "user" => CodexThreadClass::User,
        "system" => CodexThreadClass::System,
        "title" | "thread_title" => CodexThreadClass::Title,
        "automation" => CodexThreadClass::Automation,
        "automated_review" => CodexThreadClass::AutomatedReview,
        "guardian_review" => CodexThreadClass::GuardianReview,
        "memory_consolidation" => CodexThreadClass::MemoryConsolidation,
        "subagent" => CodexThreadClass::Subagent,
        value if value.starts_with("ambient") => CodexThreadClass::Ambient,
        _ => CodexThreadClass::Feature,
    }
}

/// Derive attribution scope independently from the thread class.  A backend
/// feature with an explicit workspace is still attributable to that project;
/// an ambient feature without workspace evidence is kept in a separate
/// internal scope instead of inflating `unidentified_project`.
pub fn codex_attribution_scope(
    metadata: Option<&CodexMetadata>,
    declared: Option<&ClientDeclaredMetadata>,
) -> CodexAttributionScope {
    let has_workspace = metadata.is_some_and(|metadata| !metadata.workspaces.is_empty());
    let has_declared_project = declared.is_some_and(|declared| {
        declared
            .project
            .as_deref()
            .or(declared.workspace.as_deref())
            .or(declared.git_remote.as_deref())
            .is_some_and(|value| !value.trim().is_empty())
    });
    if has_workspace || has_declared_project {
        return CodexAttributionScope::Project;
    }
    match codex_thread_class(metadata) {
        CodexThreadClass::Ambient
        | CodexThreadClass::System
        | CodexThreadClass::Title
        | CodexThreadClass::Automation
        | CodexThreadClass::AutomatedReview
        | CodexThreadClass::GuardianReview
        | CodexThreadClass::MemoryConsolidation
        | CodexThreadClass::Subagent => CodexAttributionScope::InternalFeature,
        CodexThreadClass::User | CodexThreadClass::Feature | CodexThreadClass::Unknown => {
            CodexAttributionScope::Unknown
        }
    }
}

fn parse_canonical_value(
    value: &Value,
    state: &mut CodexMetadataParseState,
) -> Option<CodexMetadataCandidate> {
    match value {
        Value::String(raw) => parse_metadata_json(raw, state),
        // 接受中间件错误解包后的对象以保住观测字段，同时明确标记非标准 wire。
        Value::Object(object) => {
            state.malformed = true;
            Some(parse_metadata_object(object, state))
        }
        Value::Null => None,
        _ => {
            state.malformed = true;
            None
        }
    }
}

fn parse_metadata_json(
    raw: &str,
    state: &mut CodexMetadataParseState,
) -> Option<CodexMetadataCandidate> {
    if raw.len() > CODEX_METADATA_MAX_JSON_BYTES {
        state.truncated = true;
        return None;
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(object)) => Some(parse_metadata_object(&object, state)),
        Ok(_) | Err(_) => {
            state.malformed = true;
            None
        }
    }
}

fn parse_metadata_object(
    object: &Map<String, Value>,
    state: &mut CodexMetadataParseState,
) -> CodexMetadataCandidate {
    let mut metadata = CodexMetadataCandidate {
        installation_id: object_installation_id(object, "installation_id", state),
        source_installation_id: object_source_string(
            object,
            "installation_id",
            CODEX_METADATA_MAX_SOURCE_ID_BYTES,
            state,
        ),
        session_id: object_string(object, "session_id", CODEX_METADATA_MAX_ID_BYTES, state),
        thread_id: object_string(object, "thread_id", CODEX_METADATA_MAX_ID_BYTES, state),
        agent_name: object_string(
            object,
            "agent_name",
            CODEX_METADATA_MAX_AGENT_NAME_BYTES,
            state,
        ),
        turn_id: object_string(object, "turn_id", CODEX_METADATA_MAX_ID_BYTES, state),
        window_id: object_string(object, "window_id", CODEX_METADATA_MAX_ID_BYTES, state),
        window_number: object_u64(object, "window_number", state),
        context_window_id: object_string(
            object,
            "context_window_id",
            CODEX_METADATA_MAX_ID_BYTES,
            state,
        ),
        request_kind: object_string(
            object,
            "request_kind",
            CODEX_METADATA_MAX_LABEL_BYTES,
            state,
        ),
        forked_from_thread_id: object_string(
            object,
            "forked_from_thread_id",
            CODEX_METADATA_MAX_ID_BYTES,
            state,
        ),
        forked_from_ordinal_exclusive: object_u64(object, "forked_from_ordinal_exclusive", state),
        parent_thread_id: object_string(
            object,
            "parent_thread_id",
            CODEX_METADATA_MAX_ID_BYTES,
            state,
        ),
        parent_turn_id: object_string(object, "parent_turn_id", CODEX_METADATA_MAX_ID_BYTES, state),
        root_turn_id: object_string(object, "root_turn_id", CODEX_METADATA_MAX_ID_BYTES, state),
        subagent_kind: object_string(
            object,
            "subagent_kind",
            CODEX_METADATA_MAX_LABEL_BYTES,
            state,
        ),
        thread_source: object_string(
            object,
            "thread_source",
            CODEX_METADATA_MAX_LABEL_BYTES,
            state,
        ),
        turn_trigger: object_string(
            object,
            "turn_trigger",
            CODEX_METADATA_MAX_LABEL_BYTES,
            state,
        ),
        sandbox: object_string(object, "sandbox", CODEX_METADATA_MAX_LABEL_BYTES, state),
        sandbox_mode: object_string(
            object,
            "sandbox_mode",
            CODEX_METADATA_MAX_LABEL_BYTES,
            state,
        ),
        auto_review_enabled: object_bool(object, "auto_review_enabled", state),
        node_repl_auto_review_required: object_bool(
            object,
            "node_repl_auto_review_required",
            state,
        ),
        node_repl_disabled: object_bool(object, "node_repl_disabled", state),
        history_ingest_requested: object_bool(object, "history_ingest_requested", state),
        history_initialization: object_string(
            object,
            "history_initialization",
            CODEX_METADATA_MAX_LABEL_BYTES,
            state,
        ),
        analytics_enabled: object_bool(object, "analytics_enabled", state),
        turn_started_at_unix_ms: object_i64(object, "turn_started_at_unix_ms", state),
        workspaces: object
            .get("workspaces")
            .and_then(|value| parse_workspaces(value, state)),
        source_workspace_paths: object
            .get("workspaces")
            .and_then(|value| source_workspace_paths(value, state)),
        tool_namespaces_info: object
            .get("tool_namespaces_info")
            .and_then(|value| parse_tool_namespaces(value, state)),
        compaction: object
            .get("compaction")
            .and_then(|value| parse_compaction(value, state)),
        // Canonical Codex metadata may carry the product identity in the
        // body.  Keep it bounded just like the header/flat projections so a
        // body-only Live request is still attributable to Codex Desktop.
        originator: object_string(object, "originator", CODEX_METADATA_MAX_LABEL_BYTES, state),
        ..CodexMetadataCandidate::default()
    };

    for (key, value) in object {
        if is_known_canonical_key(key) {
            continue;
        }
        if is_sensitive_metadata_key(key) {
            state.redact(key);
            continue;
        }
        let Some(raw) = value.as_str() else {
            // 未知结构化字段留给未来版本，不误当作字符串 extra。
            continue;
        };
        if metadata.extras.len() >= CODEX_METADATA_MAX_EXTRAS {
            state.truncated = true;
            continue;
        }
        if !valid_extra_key(key) || key.len() > CODEX_METADATA_MAX_EXTRA_KEY_BYTES {
            state.malformed = true;
            continue;
        }
        if let Some(value) = bounded_nonempty(raw, CODEX_METADATA_MAX_EXTRA_VALUE_BYTES, state) {
            metadata.extras.insert(key.clone(), value);
        }
    }
    metadata
}

fn parse_flat_client_metadata(
    object: &Map<String, Value>,
    state: &mut CodexMetadataParseState,
) -> CodexMetadataCandidate {
    let mut metadata = CodexMetadataCandidate {
        mcp_attribution: object
            .get("mcp_attribution")
            .and_then(|value| parse_mcp_attribution(value, state)),
        installation_id: object_installation_id(object, "x-codex-installation-id", state),
        source_installation_id: object_source_string(
            object,
            "x-codex-installation-id",
            CODEX_METADATA_MAX_SOURCE_ID_BYTES,
            state,
        ),
        session_id: object_string(object, "session_id", CODEX_METADATA_MAX_ID_BYTES, state),
        thread_id: object_string(object, "thread_id", CODEX_METADATA_MAX_ID_BYTES, state),
        agent_name: object_string(
            object,
            "agent_name",
            CODEX_METADATA_MAX_AGENT_NAME_BYTES,
            state,
        ),
        turn_id: object_string(object, "turn_id", CODEX_METADATA_MAX_ID_BYTES, state),
        window_id: object_string(
            object,
            "x-codex-window-id",
            CODEX_METADATA_MAX_ID_BYTES,
            state,
        ),
        parent_thread_id: object_string(
            object,
            "x-codex-parent-thread-id",
            CODEX_METADATA_MAX_ID_BYTES,
            state,
        ),
        parent_turn_id: object_string(object, "parent_turn_id", CODEX_METADATA_MAX_ID_BYTES, state),
        root_turn_id: object_string(object, "root_turn_id", CODEX_METADATA_MAX_ID_BYTES, state),
        subagent_header: object_string(
            object,
            "x-openai-subagent",
            CODEX_METADATA_MAX_LABEL_BYTES,
            state,
        ),
        originator: object_string(object, "originator", CODEX_METADATA_MAX_LABEL_BYTES, state),
        beta_features: object_string(
            object,
            "x-codex-beta-features",
            CODEX_METADATA_MAX_LABEL_BYTES,
            state,
        ),
        memgen_request: object_string(
            object,
            "x-openai-memgen-request",
            CODEX_METADATA_MAX_LABEL_BYTES,
            state,
        ),
        ws_stream_request_start_ms: object_i64(object, "x-codex-ws-stream-request-start-ms", state),
        ..CodexMetadataCandidate::default()
    };
    let direct_lite = object_string(
        object,
        "x-openai-internal-codex-responses-lite",
        CODEX_METADATA_MAX_LABEL_BYTES,
        state,
    );
    let websocket_lite = object_string(
        object,
        "ws_request_header_x_openai_internal_codex_responses_lite",
        CODEX_METADATA_MAX_LABEL_BYTES,
        state,
    );
    metadata.responses_lite = direct_lite.or_else(|| websocket_lite.clone());
    if metadata.responses_lite.is_some()
        && websocket_lite.is_some()
        && metadata.responses_lite != websocket_lite
    {
        state.conflict("responsesLite", "bodyFlatWebSocketProjection");
    }
    metadata
}

fn parse_direct_headers(
    headers: &[(String, String)],
    state: &mut CodexMetadataParseState,
) -> CodexMetadataCandidate {
    CodexMetadataCandidate {
        installation_id: header_installation_id(headers, "x-codex-installation-id", state),
        source_installation_id: header_source_string(
            headers,
            "x-codex-installation-id",
            CODEX_METADATA_MAX_SOURCE_ID_BYTES,
            state,
        ),
        window_id: header_string(
            headers,
            "x-codex-window-id",
            CODEX_METADATA_MAX_ID_BYTES,
            state,
        ),
        parent_thread_id: header_string(
            headers,
            "x-codex-parent-thread-id",
            CODEX_METADATA_MAX_ID_BYTES,
            state,
        ),
        subagent_header: header_string(
            headers,
            "x-openai-subagent",
            CODEX_METADATA_MAX_LABEL_BYTES,
            state,
        ),
        originator: header_string(headers, "originator", CODEX_METADATA_MAX_LABEL_BYTES, state),
        beta_features: header_string(
            headers,
            "x-codex-beta-features",
            CODEX_METADATA_MAX_LABEL_BYTES,
            state,
        ),
        memgen_request: header_string(
            headers,
            "x-openai-memgen-request",
            CODEX_METADATA_MAX_LABEL_BYTES,
            state,
        ),
        responses_lite: header_string(
            headers,
            "x-openai-internal-codex-responses-lite",
            CODEX_METADATA_MAX_LABEL_BYTES,
            state,
        ),
        ws_stream_request_start_ms: header_i64(
            headers,
            "x-codex-ws-stream-request-start-ms",
            state,
        ),
        ..CodexMetadataCandidate::default()
    }
}

fn parse_identity_fallback(
    headers: &[(String, String)],
    state: &mut CodexMetadataParseState,
) -> CodexMetadataCandidate {
    let session_dash = header_string(headers, "session-id", CODEX_METADATA_MAX_ID_BYTES, state);
    let session_underscore =
        header_string(headers, "session_id", CODEX_METADATA_MAX_ID_BYTES, state);
    if session_dash.is_some() && session_underscore.is_some() && session_dash != session_underscore
    {
        state.conflict("sessionID", "session_id");
    }

    let thread_dash = header_string(headers, "thread-id", CODEX_METADATA_MAX_ID_BYTES, state);
    let thread_underscore = header_string(headers, "thread_id", CODEX_METADATA_MAX_ID_BYTES, state);
    let client_request = header_string(
        headers,
        "x-client-request-id",
        CODEX_METADATA_MAX_ID_BYTES,
        state,
    );
    let thread_id = thread_dash
        .clone()
        .or_else(|| thread_underscore.clone())
        .or_else(|| client_request.clone());
    for (source, value) in [
        ("thread_id", thread_underscore.as_ref()),
        ("x-client-request-id", client_request.as_ref()),
    ] {
        if thread_id
            .as_ref()
            .is_some_and(|preferred| value.is_some_and(|fallback| fallback != preferred))
        {
            state.conflict("threadID", source);
        }
    }

    let turn_dash = header_string(headers, "turn-id", CODEX_METADATA_MAX_ID_BYTES, state);
    let turn_underscore = header_string(headers, "turn_id", CODEX_METADATA_MAX_ID_BYTES, state);
    if turn_dash.is_some() && turn_underscore.is_some() && turn_dash != turn_underscore {
        state.conflict("turnID", "turn_id");
    }

    CodexMetadataCandidate {
        session_id: session_dash.or(session_underscore),
        thread_id,
        turn_id: turn_dash.or(turn_underscore),
        ..CodexMetadataCandidate::default()
    }
}

fn merge_candidate(
    target: &mut CodexMetadataCandidate,
    source: CodexMetadataCandidate,
    source_name: &str,
    state: &mut CodexMetadataParseState,
) {
    if source.is_empty() {
        return;
    }
    state.source(source_name);
    macro_rules! merge {
        ($field:ident, $wire:literal) => {
            merge_field(&mut target.$field, source.$field, $wire, source_name, state);
        };
    }
    merge!(installation_id, "installationID");
    merge!(source_installation_id, "sourceInstallationID");
    merge!(session_id, "sessionID");
    merge!(thread_id, "threadID");
    merge!(agent_name, "agentName");
    merge!(turn_id, "turnID");
    merge!(window_id, "windowID");
    merge!(window_number, "windowNumber");
    merge!(context_window_id, "contextWindowID");
    merge!(request_kind, "requestKind");
    merge!(history_initialization, "historyInitialization");
    merge!(analytics_enabled, "analyticsEnabled");
    merge!(mcp_attribution, "mcpAttribution");
    merge!(forked_from_thread_id, "forkedFromThreadID");
    merge!(forked_from_ordinal_exclusive, "forkedFromOrdinalExclusive");
    merge!(parent_thread_id, "parentThreadID");
    merge!(parent_turn_id, "parentTurnID");
    merge!(root_turn_id, "rootTurnID");
    merge!(subagent_header, "subagentHeader");
    merge!(subagent_kind, "subagentKind");
    merge!(thread_source, "threadSource");
    merge!(turn_trigger, "turnTrigger");
    merge!(sandbox, "sandbox");
    merge!(sandbox_mode, "sandboxMode");
    merge!(auto_review_enabled, "autoReviewEnabled");
    merge!(node_repl_auto_review_required, "nodeReplAutoReviewRequired");
    merge!(node_repl_disabled, "nodeReplDisabled");
    merge!(history_ingest_requested, "historyIngestRequested");
    merge!(turn_started_at_unix_ms, "turnStartedAtUnixMS");
    merge!(workspaces, "workspaces");
    merge!(source_workspace_paths, "sourceWorkspacePaths");
    merge!(tool_namespaces_info, "toolNamespacesInfo");
    merge!(compaction, "compaction");
    merge!(originator, "originator");
    merge!(beta_features, "betaFeatures");
    merge!(memgen_request, "memgenRequest");
    merge!(responses_lite, "responsesLite");
    merge!(ws_stream_request_start_ms, "wsStreamRequestStartMS");

    for (key, value) in source.extras {
        match target.extras.get(&key) {
            Some(existing) if existing != &value => {
                state.conflict(&format!("extras.{key}"), source_name);
            }
            Some(_) => {}
            None => {
                target.extras.insert(key, value);
            }
        }
    }
}

fn merge_field<T: PartialEq>(
    target: &mut Option<T>,
    source: Option<T>,
    field: &str,
    source_name: &str,
    state: &mut CodexMetadataParseState,
) {
    let Some(source) = source else {
        return;
    };
    match target {
        Some(preferred) if preferred != &source => state.conflict(field, source_name),
        Some(_) => {}
        None => *target = Some(source),
    }
}

fn object_installation_id(
    object: &Map<String, Value>,
    key: &str,
    state: &mut CodexMetadataParseState,
) -> Option<String> {
    let value = object.get(key)?;
    if value.is_null() {
        return None;
    }
    let Some(raw) = value.as_str() else {
        state.malformed = true;
        return None;
    };
    installation_fingerprint(raw, state)
}

/// Read a bounded source value without applying the display/privacy projection.
/// The caller has already selected a metadata field (never a prompt/body or
/// credential field), and control characters are rejected before persistence.
fn object_source_string(
    object: &Map<String, Value>,
    key: &str,
    max_bytes: usize,
    state: &mut CodexMetadataParseState,
) -> Option<String> {
    let value = object.get(key)?;
    if value.is_null() {
        return None;
    }
    let Some(raw) = value.as_str() else {
        state.malformed = true;
        return None;
    };
    source_bounded_nonempty(raw, max_bytes, state)
}

fn object_string(
    object: &Map<String, Value>,
    key: &str,
    max_bytes: usize,
    state: &mut CodexMetadataParseState,
) -> Option<String> {
    let value = object_value(object, key)?;
    if value.is_null() {
        return None;
    }
    let Some(raw) = value.as_str() else {
        state.malformed = true;
        return None;
    };
    bounded_nonempty(raw, max_bytes, state)
}

/// Look up metadata keys case-insensitively.  Codex Desktop has emitted both
/// canonical snake_case keys and transport-normalized variants such as
/// `Originator`/`ClientMetadata`; accepting the latter affects observation
/// only and never changes the bytes sent upstream.
fn object_value<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    object.get(key).or_else(|| {
        object
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value)
    })
}

fn object_bool(
    object: &Map<String, Value>,
    key: &str,
    state: &mut CodexMetadataParseState,
) -> Option<bool> {
    let value = object.get(key)?;
    if value.is_null() {
        return None;
    }
    value.as_bool().or_else(|| {
        state.malformed = true;
        None
    })
}

fn object_i64(
    object: &Map<String, Value>,
    key: &str,
    state: &mut CodexMetadataParseState,
) -> Option<i64> {
    let value = object.get(key)?;
    if value.is_null() {
        return None;
    }
    if let Some(number) = value.as_i64() {
        return Some(number);
    }
    if let Some(raw) = value.as_str() {
        return raw.parse::<i64>().ok().or_else(|| {
            state.malformed = true;
            None
        });
    }
    state.malformed = true;
    None
}

fn object_u64(
    object: &Map<String, Value>,
    key: &str,
    state: &mut CodexMetadataParseState,
) -> Option<u64> {
    let value = object.get(key)?;
    if value.is_null() {
        return None;
    }
    value.as_u64().or_else(|| {
        state.malformed = true;
        None
    })
}

fn parse_workspaces(
    value: &Value,
    state: &mut CodexMetadataParseState,
) -> Option<BTreeMap<String, CodexWorkspaceMetadata>> {
    if value.is_null() {
        return None;
    }
    let Some(object) = value.as_object() else {
        state.malformed = true;
        return None;
    };
    let mut workspaces = BTreeMap::new();
    for (index, (path, value)) in object.iter().enumerate() {
        if index >= CODEX_METADATA_MAX_WORKSPACES {
            state.truncated = true;
            break;
        }
        let Some(workspace) = value.as_object() else {
            state.malformed = true;
            continue;
        };
        let mut remotes = BTreeMap::new();
        if let Some(value) = workspace.get("associated_remote_urls") {
            if let Some(object) = value.as_object() {
                for (remote_index, (name, value)) in object.iter().enumerate() {
                    if remote_index >= CODEX_METADATA_MAX_REMOTE_URLS {
                        state.truncated = true;
                        break;
                    }
                    let Some(raw_url) = value.as_str() else {
                        state.malformed = true;
                        continue;
                    };
                    let Some(name) = bounded_nonempty(name, CODEX_METADATA_MAX_LABEL_BYTES, state)
                    else {
                        continue;
                    };
                    if let Some(url) = sanitize_remote_url(raw_url, state) {
                        remotes.insert(name, url);
                    }
                }
            } else if !value.is_null() {
                state.malformed = true;
            }
        }
        let metadata = CodexWorkspaceMetadata {
            associated_remote_urls: remotes,
            latest_git_commit_hash: object_string(
                workspace,
                "latest_git_commit_hash",
                CODEX_METADATA_MAX_ID_BYTES,
                state,
            ),
            has_changes: object_bool(workspace, "has_changes", state),
        };
        let key = unique_map_key(
            &workspaces,
            sanitize_workspace_path(path, state),
            CODEX_METADATA_MAX_PATH_BYTES,
            state,
        );
        workspaces.insert(key, metadata);
    }
    Some(workspaces)
}

fn parse_tool_namespaces(
    value: &Value,
    state: &mut CodexMetadataParseState,
) -> Option<BTreeMap<String, CodexToolNamespaceMetadata>> {
    if value.is_null() {
        return None;
    }
    let Some(object) = value.as_object() else {
        state.malformed = true;
        return None;
    };
    let mut namespaces = BTreeMap::new();
    let mut total_functions = 0usize;
    for (index, (effective_name, value)) in object.iter().enumerate() {
        if index >= CODEX_METADATA_MAX_NAMESPACES {
            state.truncated = true;
            break;
        }
        let Some(namespace) = value.as_object() else {
            state.malformed = true;
            continue;
        };
        let mut functions = BTreeMap::new();
        if let Some(value) = namespace.get("functions") {
            if let Some(object) = value.as_object() {
                for (function_index, (effective_function_name, value)) in object.iter().enumerate()
                {
                    if function_index >= CODEX_METADATA_MAX_FUNCTIONS_PER_NAMESPACE
                        || total_functions >= CODEX_METADATA_MAX_FUNCTIONS_TOTAL
                    {
                        state.truncated = true;
                        break;
                    }
                    let Some(function) = value.as_object() else {
                        state.malformed = true;
                        continue;
                    };
                    let source = function
                        .get("source")
                        .and_then(|value| parse_tool_source(value, state));
                    let metadata = CodexToolFunctionMetadata {
                        name: object_string(
                            function,
                            "name",
                            CODEX_METADATA_MAX_LABEL_BYTES,
                            state,
                        ),
                        direct: object_bool(function, "direct", state),
                        code_mode_name: object_string(
                            function,
                            "code_mode_name",
                            CODEX_METADATA_MAX_LABEL_BYTES,
                            state,
                        ),
                        deferred: object_bool(function, "deferred", state),
                        source,
                    };
                    let Some(key) = bounded_nonempty(
                        effective_function_name,
                        CODEX_METADATA_MAX_LABEL_BYTES,
                        state,
                    ) else {
                        continue;
                    };
                    functions.insert(key, metadata);
                    total_functions += 1;
                }
            } else if !value.is_null() {
                state.malformed = true;
            }
        }
        let metadata = CodexToolNamespaceMetadata {
            name: object_string(namespace, "name", CODEX_METADATA_MAX_LABEL_BYTES, state),
            functions,
        };
        let Some(key) = bounded_nonempty(effective_name, CODEX_METADATA_MAX_LABEL_BYTES, state)
        else {
            continue;
        };
        namespaces.insert(key, metadata);
    }
    Some(namespaces)
}

fn parse_tool_source(
    value: &Value,
    state: &mut CodexMetadataParseState,
) -> Option<CodexToolSourceMetadata> {
    if value.is_null() {
        return None;
    }
    let Some(object) = value.as_object() else {
        state.malformed = true;
        return None;
    };
    let Some(kind) = object_string(object, "kind", CODEX_METADATA_MAX_LABEL_BYTES, state) else {
        state.malformed = true;
        return None;
    };
    Some(CodexToolSourceMetadata {
        kind,
        server_name: object_string(object, "server_name", CODEX_METADATA_MAX_LABEL_BYTES, state),
    })
}

fn parse_mcp_attribution(
    value: &Value,
    state: &mut CodexMetadataParseState,
) -> Option<CodexMcpAttribution> {
    let raw = value.as_str()?;
    if raw.len() > 16 * 1024 {
        state.truncated = true;
        return None;
    }
    let parsed: Value = match serde_json::from_str(raw) {
        Ok(value) => value,
        Err(_) => {
            state.malformed = true;
            return None;
        }
    };
    let status = match parsed.get("status").and_then(Value::as_str) {
        Some(value @ ("none" | "complete" | "attribution_error")) => value,
        _ => {
            state.malformed = true;
            return None;
        }
    };
    let error_reason = parsed
        .get("error_reason")
        .and_then(Value::as_str)
        .map(|reason| {
            match reason {
                "history_missing_checkpoint"
                | "checkpoint_invalid"
                | "checkpoint_source_conflict"
                | "source_invalid"
                | "recorder_poisoned"
                | "restored_error_unknown"
                | "payload_too_large"
                | "serialization_failed" => reason,
                _ => "unknown",
            }
            .to_owned()
        });
    // Count provenance records; never retain connector/tool names or source payloads.
    let source_count = parsed
        .get("sources")
        .and_then(Value::as_array)
        .map_or(0, |sources| sources.len() as u64);
    Some(CodexMcpAttribution {
        status: status.into(),
        error_reason,
        source_count,
    })
}

fn parse_compaction(
    value: &Value,
    state: &mut CodexMetadataParseState,
) -> Option<CodexCompactionMetadata> {
    if value.is_null() {
        return None;
    }
    let Some(object) = value.as_object() else {
        state.malformed = true;
        return None;
    };
    Some(CodexCompactionMetadata {
        trigger: object_string(object, "trigger", CODEX_METADATA_MAX_LABEL_BYTES, state),
        reason: object_string(object, "reason", CODEX_METADATA_MAX_LABEL_BYTES, state),
        implementation: object_string(
            object,
            "implementation",
            CODEX_METADATA_MAX_LABEL_BYTES,
            state,
        ),
        phase: object_string(object, "phase", CODEX_METADATA_MAX_LABEL_BYTES, state),
        strategy: object_string(object, "strategy", CODEX_METADATA_MAX_LABEL_BYTES, state),
    })
}

fn first_header_value(
    headers: &[(String, String)],
    name: &str,
    state: &mut CodexMetadataParseState,
) -> Option<String> {
    let mut values = headers
        .iter()
        .filter(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim());
    let first = values.next()?.to_string();
    if values.any(|value| value != first) {
        state.conflict(name, "duplicateHeader");
    }
    Some(first)
}

fn header_string(
    headers: &[(String, String)],
    name: &str,
    max_bytes: usize,
    state: &mut CodexMetadataParseState,
) -> Option<String> {
    first_header_value(headers, name, state)
        .and_then(|value| bounded_nonempty(&value, max_bytes, state))
}

fn header_installation_id(
    headers: &[(String, String)],
    name: &str,
    state: &mut CodexMetadataParseState,
) -> Option<String> {
    first_header_value(headers, name, state)
        .and_then(|value| installation_fingerprint(&value, state))
}

fn header_source_string(
    headers: &[(String, String)],
    name: &str,
    max_bytes: usize,
    state: &mut CodexMetadataParseState,
) -> Option<String> {
    first_header_value(headers, name, state)
        .and_then(|value| source_bounded_nonempty(&value, max_bytes, state))
}

fn header_i64(
    headers: &[(String, String)],
    name: &str,
    state: &mut CodexMetadataParseState,
) -> Option<i64> {
    let value = first_header_value(headers, name, state)?;
    value.parse::<i64>().ok().or_else(|| {
        state.malformed = true;
        None
    })
}

fn installation_fingerprint(raw: &str, state: &mut CodexMetadataParseState) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.len() > CODEX_METADATA_MAX_ID_BYTES {
        state.truncated = true;
    }
    state.redact("installationID");
    let digest = Sha256::digest(raw.as_bytes());
    let mut fingerprint = String::from("sha256:");
    for byte in digest.iter().take(8) {
        let _ = write!(&mut fingerprint, "{byte:02x}");
    }
    Some(fingerprint)
}

fn source_bounded_nonempty(
    raw: &str,
    max_bytes: usize,
    state: &mut CodexMetadataParseState,
) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    bounded_nonempty(raw, max_bytes, state)
}

/// Keep only workspace path keys from Codex's bounded metadata map.  Workspace
/// details (commit/remotes) remain in the compact projection; in particular,
/// remote URLs are never copied as source values because they may contain
/// credentials.
fn source_workspace_paths(
    value: &Value,
    state: &mut CodexMetadataParseState,
) -> Option<Vec<String>> {
    if value.is_null() {
        return None;
    }
    let Some(object) = value.as_object() else {
        state.malformed = true;
        return None;
    };
    let mut paths = Vec::new();
    for (index, path) in object.keys().enumerate() {
        if index >= CODEX_METADATA_MAX_SOURCE_WORKSPACES {
            state.truncated = true;
            break;
        }
        if let Some(path) =
            source_bounded_nonempty(path, CODEX_METADATA_MAX_SOURCE_PATH_BYTES, state)
            && !paths.contains(&path)
        {
            paths.push(path);
        }
    }
    Some(paths)
}

fn bounded_nonempty(
    raw: &str,
    max_bytes: usize,
    state: &mut CodexMetadataParseState,
) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.len() <= max_bytes {
        return Some(raw.to_string());
    }
    state.truncated = true;
    let mut end = max_bytes;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    Some(raw[..end].to_string())
}

fn sanitize_workspace_path(raw: &str, state: &mut CodexMetadataParseState) -> String {
    let normalized = raw.replace('\\', "/");
    let parts: Vec<&str> = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    let display = match parts.as_slice() {
        [] => "workspace".to_string(),
        [only] => (*only).to_string(),
        [parent, child] => format!("{parent}/{child}"),
        _ => format!(".../{}/{}", parts[parts.len() - 2], parts[parts.len() - 1]),
    };
    if display != raw {
        state.redact("workspaces.path");
    }
    bounded_nonempty(&display, CODEX_METADATA_MAX_PATH_BYTES, state)
        .unwrap_or_else(|| "workspace".to_string())
}

/// 从本机工作区路径取出 POSIX 用户名，只用于「本地(kkl)」展示。
///
/// 认 `/Users/<user>/…`、`/home/<user>/…` 以及 Windows `C:\Users\<user>\…`。
/// `Shared`/`Public` 不是账号。脱敏后的 `.../parent/child` 没有 home 段，返回 None。
pub fn local_user_from_workspace_path(path: &str) -> Option<String> {
    let normalized = path.replace('\\', "/");
    let parts: Vec<&str> = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    for window in parts.windows(2) {
        let (home, user) = (window[0], window[1]);
        if !home.eq_ignore_ascii_case("Users") && !home.eq_ignore_ascii_case("home") {
            continue;
        }
        if user.eq_ignore_ascii_case("Shared") || user.eq_ignore_ascii_case("Public") {
            continue;
        }
        if user.len() > LOCAL_USER_MAX_BYTES {
            continue;
        }
        if user
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Some(user.to_string());
        }
    }
    None
}

/// POSIX-ish 用户名：可见 ASCII、无路径分隔，只用于「本地(kkl)」来源文案。
fn sanitize_local_user(raw: &str, state: &mut CodexMetadataParseState) -> Option<String> {
    let value = bounded_nonempty(raw, LOCAL_USER_MAX_BYTES, state)?;
    if value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        Some(value)
    } else {
        None
    }
}

fn sanitize_remote_url(raw: &str, state: &mut CodexMetadataParseState) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cut = [trimmed.find('?'), trimmed.find('#')]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(trimmed.len());
    let without_suffix = &trimmed[..cut];
    let sanitized = if let Some(scheme_end) = without_suffix.find("://") {
        let scheme = &without_suffix[..scheme_end + 3];
        let rest = &without_suffix[scheme_end + 3..];
        let authority_end = rest.find('/').unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        format!("{scheme}{host}{}", &rest[authority_end..])
    } else if let Some((_, suffix)) = without_suffix.rsplit_once('@') {
        suffix.to_string()
    } else {
        without_suffix.to_string()
    };
    if sanitized != trimmed {
        state.redact("workspaces.remoteURL");
    }
    bounded_nonempty(&sanitized, CODEX_METADATA_MAX_URL_BYTES, state)
}

fn unique_map_key<T>(
    map: &BTreeMap<String, T>,
    base: String,
    max_bytes: usize,
    state: &mut CodexMetadataParseState,
) -> String {
    if !map.contains_key(&base) {
        return base;
    }
    for suffix in 2..=CODEX_METADATA_MAX_WORKSPACES + 1 {
        let marker = format!("#{suffix}");
        let budget = max_bytes.saturating_sub(marker.len());
        let prefix = bounded_nonempty(&base, budget, state).unwrap_or_else(|| "workspace".into());
        let candidate = format!("{prefix}{marker}");
        if !map.contains_key(&candidate) {
            return candidate;
        }
    }
    state.truncated = true;
    format!("workspace#{}", map.len() + 1)
}

fn valid_extra_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

fn is_known_canonical_key(key: &str) -> bool {
    matches!(
        key,
        "installation_id"
            | "originator"
            | "session_id"
            | "thread_id"
            | "agent_name"
            | "turn_id"
            | "window_id"
            | "window_number"
            | "context_window_id"
            | "request_kind"
            | "history_initialization"
            | "analytics_enabled"
            | "forked_from_thread_id"
            | "forked_from_ordinal_exclusive"
            | "parent_thread_id"
            | "parent_turn_id"
            | "root_turn_id"
            | "subagent_kind"
            | "thread_source"
            | "turn_trigger"
            | "sandbox"
            | "sandbox_mode"
            | "auto_review_enabled"
            | "node_repl_auto_review_required"
            | "node_repl_disabled"
            | "history_ingest_requested"
            | "workspaces"
            | "tool_namespaces_info"
            | "turn_started_at_unix_ms"
            | "compaction"
            | "code_mode_tool_names"
    )
}

fn is_sensitive_metadata_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization"
            | "x-api-key"
            | "api_key"
            | "cookie"
            | "set-cookie"
            | "x-oai-attestation"
            | "x-codex-routing-hint"
            | "x-codex-turn-state"
            | "traceparent"
            | "tracestate"
            | "ws_request_header_traceparent"
            | "ws_request_header_tracestate"
            | "prompt"
            | "instructions"
            | "input"
            | "output"
            | "body"
    ) || lower.contains("api_key")
        || lower.contains("authorization")
        || lower.contains("cookie")
        || lower.contains("attestation")
        || lower.contains("routing_hint")
        || lower.contains("turn_state")
}

fn record_redacted_client_metadata(
    object: &Map<String, Value>,
    state: &mut CodexMetadataParseState,
) {
    for key in object.keys() {
        if is_sensitive_metadata_key(key) {
            state.redact(key);
        }
    }
}

fn record_redacted_headers(headers: &[(String, String)], state: &mut CodexMetadataParseState) {
    for (name, _) in headers {
        if matches!(
            name.to_ascii_lowercase().as_str(),
            "x-oai-attestation"
                | "x-codex-routing-hint"
                | "x-codex-turn-state"
                | "traceparent"
                | "tracestate"
        ) {
            state.redact(&name.to_ascii_lowercase());
        }
    }
}

fn push_unique(values: &mut Vec<String>, value: String) {
    if !values.contains(&value) {
        values.push(value);
    }
}

/// 一次响应流的脱敏观测摘要。不保存 prompt、响应正文、请求头或鉴权信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ResponseUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
    /// OpenAI Responses/Chat 的 output_tokens_details.reasoning_tokens。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamTrace {
    /// Observed first-to-last incremental output span, before local buffering.
    /// Absent for single-batch, sub-100ms, non-stream or unavailable observations.
    /// This is a transfer/generation estimate, not provider-internal decoding time.
    #[serde(rename = "outputSpanMS", default, skip_serializing_if = "is_none")]
    pub output_span_ms: Option<i64>,
    /// Number of distinct network chunks that produced incremental output.
    #[serde(rename = "outputBatchCount", default, skip_serializing_if = "is_none")]
    pub output_batch_count: Option<u64>,
    /// Whether incremental reasoning/thinking deltas were observed in the stream.
    #[serde(
        rename = "reasoningOutputObserved",
        default,
        skip_serializing_if = "is_none"
    )]
    pub reasoning_output_observed: Option<bool>,
    /// Elapsed milliseconds spent waiting on provider-side tool execution inside an output window.
    #[serde(rename = "serverToolPauseMS", default, skip_serializing_if = "is_none")]
    pub server_tool_pause_ms: Option<i64>,
    /// Provider-reported elapsed time from response creation to completion.
    #[serde(
        rename = "providerResponseDurationMS",
        default,
        skip_serializing_if = "is_none"
    )]
    pub provider_response_duration_ms: Option<i64>,
    #[serde(rename = "toolCallsTruncated", default)]
    pub tool_calls_truncated: bool,
    /// Cache field authority and bounded observation gaps, separate from usage totals.
    #[serde(
        rename = "cacheReadEvidence",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub cache_read_evidence: Option<crate::cache_read::CacheReadEvidence>,
    #[serde(rename = "chunkCount", default, skip_serializing_if = "is_none")]
    pub chunk_count: Option<u64>,
    #[serde(rename = "bytesReceived", default, skip_serializing_if = "is_none")]
    pub bytes_received: Option<u64>,
    #[serde(rename = "maxChunkGapMS", default, skip_serializing_if = "is_none")]
    pub max_chunk_gap_ms: Option<i64>,
    #[serde(rename = "lastChunkAtMS", default, skip_serializing_if = "is_none")]
    pub last_chunk_at_ms: Option<i64>,
    #[serde(rename = "terminalEvent", default, skip_serializing_if = "is_none")]
    pub terminal_event: Option<String>,
    /// 上游协议公开的 token 计数；不含正文或价格推断。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ResponseUsage>,
    /// Anthropic `stop_reason` 或 OpenAI `finish_reason` 的有界值。
    #[serde(rename = "stopReason", default, skip_serializing_if = "is_none")]
    pub stop_reason: Option<String>,
    /// 脱敏的原生 WebSocket 连接摘要。帧正文、关闭 reason、SDP 和凭据永不写入。
    #[serde(rename = "websocketTrace", default, skip_serializing_if = "is_none")]
    pub websocket_trace: Option<WebSocketTrace>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct WebSocketTrace {
    /// Logical create requests, separate from the single connection event.
    #[serde(default, skip_serializing_if = "is_none")]
    pub requests: Option<crate::responses_observation::ResponsesRequestSummary>,
    /// Actual downstream HTTP upgrade status; separate from the Provider handshake.
    #[serde(default, skip_serializing_if = "is_none")]
    pub client_handshake_status: Option<i64>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub stage: Option<String>,
    #[serde(
        rename = "firstMessageWaitMS",
        default,
        skip_serializing_if = "is_none"
    )]
    pub first_message_wait_ms: Option<i64>,
    /// Upstream handshake status (normally 101; an HTTP rejection is kept as
    /// the received status when the connection never became a relay).
    #[serde(default, skip_serializing_if = "is_none")]
    pub handshake_status: Option<i64>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub bytes_sent: Option<u64>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub bytes_received: Option<u64>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub client_message_count: Option<u64>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub upstream_message_count: Option<u64>,
    /// Close code observed from the downstream/client side.
    #[serde(default, skip_serializing_if = "is_none")]
    pub client_close_code: Option<i64>,
    /// Close code observed from the selected upstream Provider.
    #[serde(default, skip_serializing_if = "is_none")]
    pub upstream_close_code: Option<i64>,
    /// Which side ended the relay: `client`, `upstream`, or `relay_error`.
    #[serde(default, skip_serializing_if = "is_none")]
    pub closed_by: Option<String>,
    /// Bounded, control-character-free relay error token. Frame/body/reason
    /// text is never persisted.
    #[serde(default, skip_serializing_if = "is_none")]
    pub relay_error: Option<String>,
    /// Allowlisted underlying transport error category; relay_error identifies the operation.
    #[serde(default, skip_serializing_if = "is_none")]
    pub transport_error_kind: Option<String>,
    /// Last bounded upstream Responses event type observed before failure.
    #[serde(default, skip_serializing_if = "is_none")]
    pub last_event_type: Option<String>,
    /// Configured post-handshake idle timeout when it terminated the relay.
    #[serde(rename = "idleTimeoutMS", default, skip_serializing_if = "is_none")]
    pub idle_timeout_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub abnormal_close: Option<bool>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub attempt_count: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticHeader {
    pub name: String,
    pub value: String,
}

/// Reversible payload encoding. Missing on legacy text-only captures.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticDataEncoding {
    #[default]
    Utf8,
    Base64,
}

impl DiagnosticDataEncoding {
    pub fn is_utf8(&self) -> bool {
        *self == Self::Utf8
    }
    pub fn storage_bytes(self) -> usize {
        if self == Self::Base64 { 6 } else { 0 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticChunk {
    #[serde(rename = "atMS")]
    pub at_ms: i64,
    pub bytes: u64,
    pub data: std::sync::Arc<str>,
    #[serde(default, skip_serializing_if = "DiagnosticDataEncoding::is_utf8")]
    pub data_encoding: DiagnosticDataEncoding,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticAttemptCapture {
    pub id: String,
    #[serde(rename = "endpointID")]
    pub endpoint_id: String,
    pub endpoint_name: String,
    pub protocol: String,
    #[serde(rename = "sourceFormat", default, skip_serializing_if = "is_none")]
    pub source_format: Option<ProviderProtocol>,
    #[serde(rename = "targetFormat", default, skip_serializing_if = "is_none")]
    pub target_format: Option<ProviderProtocol>,
    #[serde(rename = "routeMode", default, skip_serializing_if = "is_none")]
    pub route_mode: Option<RouteMode>,
    #[serde(rename = "startedAtMS")]
    pub started_at_ms: i64,
    pub outbound_method: String,
    #[serde(rename = "outboundURL")]
    pub outbound_url: String,
    pub outbound_headers: Vec<DiagnosticHeader>,
    pub outbound_body: std::sync::Arc<str>,
    #[serde(default, skip_serializing_if = "DiagnosticDataEncoding::is_utf8")]
    pub outbound_body_encoding: DiagnosticDataEncoding,
    pub outbound_body_bytes: u64,
    #[serde(default)]
    pub outbound_body_truncated: bool,
    pub response_status: Option<u16>,
    pub response_headers: Vec<DiagnosticHeader>,
    pub upstream_chunks: Vec<DiagnosticChunk>,
    pub error: Option<String>,
    #[serde(rename = "completedAtMS")]
    pub completed_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticRequestCapture {
    /// Metadata-only WebSocket capture. No frame payloads or close reason text.
    #[serde(default, skip_serializing_if = "is_none")]
    pub websocket_trace: Option<WebSocketTrace>,
    // ID 结尾字段必须显式 rename:详情端点直接序列化这个结构体,而 WebUI/macOS 读的是
    // 大写口径，与诊断索引的手写 JSON 一致。
    #[serde(rename = "requestID")]
    pub request_id: String,
    pub timestamp: f64,
    pub method: String,
    pub path: String,
    pub inbound_headers: Vec<DiagnosticHeader>,
    pub inbound_body: std::sync::Arc<str>,
    #[serde(default, skip_serializing_if = "DiagnosticDataEncoding::is_utf8")]
    pub inbound_body_encoding: DiagnosticDataEncoding,
    pub inbound_body_bytes: u64,
    #[serde(default)]
    pub inbound_body_truncated: bool,
    pub client_kind: ClientKind,
    pub request_purpose: RequestPurpose,
    pub client_model: String,
    pub effective_model: String,
    #[serde(rename = "featureRuleID")]
    pub feature_rule_id: Option<String>,
    /// 客户端 `X-Sumpter-*` 声明的项目归因(与事件里同一份,已脱敏、有界)。捕获里带上,
    /// 排障时不必再去 inbound_headers 里翻这三个 header。Codex 的结构化 workspace 不复制
    /// 进来:它在 inbound_body 的 client_metadata 里,体积不可控。
    #[serde(rename = "clientDeclared", default, skip_serializing_if = "is_none")]
    pub client_declared: Option<ClientDeclaredMetadata>,
    #[serde(rename = "sourceFormat", default, skip_serializing_if = "is_none")]
    pub source_format: Option<ProviderProtocol>,
    #[serde(rename = "targetFormat", default, skip_serializing_if = "is_none")]
    pub target_format: Option<ProviderProtocol>,
    #[serde(rename = "routeMode", default, skip_serializing_if = "is_none")]
    pub route_mode: Option<RouteMode>,
    pub attempts: Vec<DiagnosticAttemptCapture>,
    pub client_chunks: Vec<DiagnosticChunk>,
    #[serde(rename = "completedAtMS")]
    pub completed_at_ms: Option<i64>,
    pub status_code: Option<i64>,
    pub outcome: Option<RuntimeEventOutcome>,
    pub failure_kind: Option<RuntimeFailureKind>,
    pub failure_detail: Option<String>,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticCaptureSnapshot {
    pub enabled: bool,
    pub started_at: Option<f64>,
    pub max_bytes: usize,
    pub captured_bytes: usize,
    #[serde(default)]
    pub limit_reached: bool,
    #[serde(default, skip_serializing_if = "is_none")]
    pub stop_reason: Option<String>,
    pub records: Vec<DiagnosticRequestCapture>,
}

impl Default for DiagnosticCaptureSnapshot {
    fn default() -> Self {
        Self {
            enabled: false,
            started_at: None,
            max_bytes: 512 * 1024 * 1024,
            captured_bytes: 0,
            limit_reached: false,
            stop_reason: None,
            records: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuntimeEvent {
    #[serde(rename = "inboundToken", default, skip_serializing_if = "is_none")]
    pub inbound_token: Option<crate::config::InboundTokenIdentity>,
    /// Observation-only, frozen at ingestion. None denotes a historical event.
    #[serde(rename = "requestKind", default, skip_serializing_if = "is_none")]
    pub request_kind: Option<crate::client_attribution::ObservedRequestKind>,
    #[serde(rename = "clientAttribution", default, skip_serializing_if = "is_none")]
    pub client_attribution: Option<crate::client_attribution::ClientAttribution>,
    #[serde(
        rename = "requestTrace",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub request_trace: Option<crate::request_policy::RequestTrace>,
    /// 事件记录的客户端地址：按 X-Real-IP、X-Forwarded-For、入站 TCP 对端的顺序
    /// 取第一个合法值；转发头由请求方声明，不校验来源。旧事件或没有网络上下文时为空。
    #[serde(rename = "sourceIP", default, skip_serializing_if = "is_none")]
    pub source_ip: Option<String>,
    #[serde(
        rename = "sessionSource",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub session_source: Option<String>,
    /// Explicit original notification hook, never inferred from its message.
    #[serde(rename = "hookEvent", default, skip_serializing_if = "Option::is_none")]
    pub hook_event: Option<String>,
    /// Derived API summary, refreshed at every event write boundary.
    #[serde(rename = "cacheRead", default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<crate::cache_read::CacheReadSummary>,
    /// 入站客户端类型(client/upstream 请求事件都会记录)。None 表示旧 stats.json
    /// 或没有入站客户端的 notify；显式 Unknown 才表示无法识别的 Anthropic 客户端。
    #[serde(rename = "clientKind", default, skip_serializing_if = "is_none")]
    pub client_kind: Option<ClientKind>,
    /// Stable client variant derived from the inbound UA/originator.
    #[serde(rename = "clientVariant", default, skip_serializing_if = "is_none")]
    pub client_variant: Option<String>,
    /// Agent role derived from Codex/agent metadata.
    #[serde(rename = "agentRole", default, skip_serializing_if = "is_none")]
    pub agent_role: Option<String>,
    #[serde(rename = "agentName", default, skip_serializing_if = "is_none")]
    pub agent_name: Option<String>,
    #[serde(rename = "parentThreadId", default, skip_serializing_if = "is_none")]
    pub parent_thread_id: Option<String>,
    #[serde(rename = "parentTurnId", default, skip_serializing_if = "is_none")]
    pub parent_turn_id: Option<String>,
    #[serde(rename = "rootTurnId", default, skip_serializing_if = "is_none")]
    pub root_turn_id: Option<String>,
    /// Codex 入站线程/回合/子代理元数据；旧 stats.json 没有时保持 None。
    #[serde(rename = "codexMetadata", default, skip_serializing_if = "is_none")]
    pub codex_metadata: Option<CodexMetadata>,
    /// 客户端自己用 `X-Sumpter-*` header 声明的项目归因；未配置或旧事件为 None。
    /// 可信度低于 `codex_metadata`，归因时只作兜底。
    #[serde(rename = "clientDeclared", default, skip_serializing_if = "is_none")]
    pub client_declared: Option<ClientDeclaredMetadata>,
    /// Grok Build 采样请求的客户端/会话观测字段；非 Grok 或旧事件为 None。
    #[serde(rename = "grokMetadata", default, skip_serializing_if = "is_none")]
    pub grok_metadata: Option<GrokMetadata>,
    #[serde(rename = "clientModel", default, skip_serializing_if = "is_none")]
    pub client_model: Option<String>,
    /// 入站路径确定的真实协议；None 仅表示旧 stats 或尚未完成路由定型。
    #[serde(rename = "sourceFormat", default, skip_serializing_if = "is_none")]
    pub source_format: Option<ProviderProtocol>,
    /// 本次请求实际选择的真实出站协议；绝不会写入 Auto。
    #[serde(rename = "targetFormat", default, skip_serializing_if = "is_none")]
    pub target_format: Option<ProviderProtocol>,
    /// 本次请求走原生适配还是协议桥接。
    #[serde(rename = "routeMode", default, skip_serializing_if = "is_none")]
    pub route_mode: Option<RouteMode>,
    /// HTTP、SSE 或 WebSocket；旧事件没有该字段。
    #[serde(default, skip_serializing_if = "is_none")]
    pub transport: Option<RuntimeTransport>,
    #[serde(rename = "durationMS", default)]
    pub duration_ms: i64,
    /// 路由定型后的**逻辑模型**(分流规则 target.model / 映射前的客户端模型),
    /// 与 `upstream_model`(实际发给上游的模型名,可能是中转站私有别名)分工:
    /// 前者是「这次请求按哪个模型路由」,后者是「线上真正发出去的串」。
    /// None = 来自升级前的 stats.json,或事件在路由定型前就被拒。
    #[serde(rename = "effectiveModel", default, skip_serializing_if = "is_none")]
    pub effective_model: Option<String>,
    #[serde(rename = "endpointID", default, skip_serializing_if = "is_none")]
    pub endpoint_id: Option<String>,
    #[serde(rename = "endpointName", default, skip_serializing_if = "is_none")]
    pub endpoint_name: Option<String>,
    #[serde(rename = "modelGroupID", default, skip_serializing_if = "is_none")]
    pub model_group_id: Option<String>,
    #[serde(rename = "modelGroupName", default, skip_serializing_if = "is_none")]
    pub model_group_name: Option<String>,
    #[serde(default)]
    pub failover: bool,
    #[serde(rename = "featureRuleID", default, skip_serializing_if = "is_none")]
    pub feature_rule_id: Option<String>,
    /// 有界、去 URL/凭据后的技术详情；面向详情页与排障，不作为分类依据。
    #[serde(rename = "failureDetail", default, skip_serializing_if = "is_none")]
    pub failure_detail: Option<String>,
    #[serde(rename = "failureKind", default, skip_serializing_if = "is_none")]
    pub failure_kind: Option<RuntimeFailureKind>,
    #[serde(rename = "failurePhase", default, skip_serializing_if = "is_none")]
    pub failure_phase: Option<RuntimeFailurePhase>,
    /// 大写 UUID 串;upsert 键。
    pub id: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "is_none")]
    pub message: Option<String>,
    /// 本轮流中实际观察到的工具调用名称；None 表示旧事件或尚未观察到调用。
    #[serde(rename = "toolCalls", default, skip_serializing_if = "is_none")]
    pub tool_calls: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub outcome: Option<RuntimeEventOutcome>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub phase: Option<RuntimeEventPhase>,
    /// None 仅表示事件来自升级前的 stats.json,或事件本身不是模型请求。
    #[serde(rename = "requestPurpose", default, skip_serializing_if = "is_none")]
    pub request_purpose: Option<RequestPurpose>,
    /// 一次客户端请求及其全部上游尝试共享；与每行唯一的 `id` 分工。
    #[serde(rename = "requestID", default, skip_serializing_if = "is_none")]
    pub request_id: Option<String>,
    /// 入站 HTTP method。只保存规范化后的短 token，不含 header/body。
    #[serde(rename = "requestMethod", default, skip_serializing_if = "is_none")]
    pub request_method: Option<String>,
    /// 入站 URL path；刻意去掉 query，避免把临时 token 或用户参数写入统计。
    #[serde(rename = "requestPath", default, skip_serializing_if = "is_none")]
    pub request_path: Option<String>,
    /// 路径与 Live/Realtime 身份判定得到的稳定意图标签，例如 `responses`、
    /// `live`、`videos`。它描述选路面，不替代 requestPurpose 的业务用途。
    #[serde(rename = "routeIntent", default, skip_serializing_if = "is_none")]
    pub route_intent: Option<String>,
    /// 客户端提供的稳定会话标识（例如 Claude Code session header）。
    /// 只保存有界、无控制字符的标识，不保存会话正文。
    #[serde(rename = "sessionID", default, skip_serializing_if = "is_none")]
    pub session_id: Option<String>,
    /// 0 = 进行中且尚未拿到响应头;收到响应头后进行中事件保留真实 HTTP 状态;
    /// 499 = 客户端取消。
    #[serde(rename = "statusCode", default)]
    pub status_code: i64,
    /// 会话粘性归属键(affinity 哈希,非会话 ID 原文)。用于运维面按项目清除
    /// 粘性归属:统计端先按 project 聚合出键,再把键交给引擎清除。
    /// None = 请求未建立粘性(早期拒绝、WebSocket 合成键)或旧事件。
    #[serde(rename = "stickyKey", default, skip_serializing_if = "is_none")]
    pub sticky_key: Option<String>,
    /// Apple reference date 秒数。
    #[serde(default)]
    pub timestamp: f64,
    /// 首字节耗时(ms):到上游响应头 accepted 为止。
    /// None = 从未 accepted(规划/鉴权失败、全轮耗尽)或来自升级前的 stats.json。
    ///
    /// **两类事件口径不同**:client 事件是客户端视角的总等待(含 failover 与跨轮
    /// 重跑的全部时间);upstream 事件只是该次尝试自身的响应头延迟。
    #[serde(rename = "ttfbMS", default, skip_serializing_if = "is_none")]
    pub ttfb_ms: Option<i64>,
    /// Final upstream attempt timing used for generated-output speed. Kept
    /// separate from client-visible timing, which may include retries.
    #[serde(
        rename = "upstreamDurationMS",
        default,
        skip_serializing_if = "is_none"
    )]
    pub upstream_duration_ms: Option<i64>,
    #[serde(rename = "upstreamTTFBMS", default, skip_serializing_if = "is_none")]
    pub upstream_ttfb_ms: Option<i64>,
    /// 请求级流诊断；旧事件没有该字段时保持 None。
    #[serde(rename = "streamTrace", default, skip_serializing_if = "is_none")]
    pub stream_trace: Option<StreamTrace>,
    /// 实际生效的超时阈值。response_timeout 是全局与映射级阈值的较小值；
    /// stream_idle_timeout 是响应头之后的块间空闲阈值。
    #[serde(rename = "timeoutMS", default, skip_serializing_if = "is_none")]
    pub timeout_ms: Option<i64>,
    #[serde(rename = "upstreamHost", default, skip_serializing_if = "is_none")]
    pub upstream_host: Option<String>,
    /// **实际发给上游的模型名**(经入口映射,可能是中转站私有别名)。
    /// 逻辑模型见 `effective_model`。
    #[serde(rename = "upstreamModel", default, skip_serializing_if = "is_none")]
    pub upstream_model: Option<String>,
    /// 实际收到的上游 HTTP 状态。None 表示连接/超时发生在响应头之前。
    #[serde(
        rename = "upstreamStatusCode",
        default,
        skip_serializing_if = "is_none"
    )]
    pub upstream_status_code: Option<i64>,
    /// 上游返回的请求追踪 ID（仅采纳安全的响应头白名单）。
    #[serde(rename = "upstreamRequestID", default, skip_serializing_if = "is_none")]
    pub upstream_request_id: Option<String>,
}

impl RuntimeEvent {
    /// Return the best bounded client attribution available on the event.
    ///
    /// Older stored events may have been written as `openai_compat` before a
    /// Codex originator was added to the recognized first-party set. Upgrade
    /// only when the retained metadata contains a known Codex originator;
    /// generic or malformed metadata remains unchanged.
    pub fn attributed_client_kind(&self) -> Option<ClientKind> {
        if self.client_attribution.is_some() {
            return self.client_kind;
        }
        if matches!(
            self.client_kind,
            Some(ClientKind::OpenaiCompat | ClientKind::Unknown) | None
        ) && self
            .codex_metadata
            .as_ref()
            .and_then(|metadata| metadata.originator.as_deref())
            .is_some_and(is_codex_originator)
        {
            Some(ClientKind::Codex)
        } else {
            self.client_kind
        }
    }

    /// Return a stable client variant for attribution and analytics.
    pub fn derived_client_variant(&self) -> &'static str {
        if self.client_attribution.is_some() {
            return self
                .client_variant
                .as_deref()
                .and_then(crate::client_attribution::variant)
                .unwrap_or("unknown");
        }
        let attributed_client_kind = self.attributed_client_kind();
        let codex_originator_variant = (attributed_client_kind == Some(ClientKind::Codex))
            .then(|| {
                self.codex_metadata
                    .as_ref()
                    .and_then(|metadata| metadata.originator.as_deref())
                    .and_then(codex_originator_variant)
            })
            .flatten();
        if let Some(value) = self.client_variant.as_deref() {
            if attributed_client_kind == Some(ClientKind::Codex)
                && matches!(value, "cli" | "unknown")
                && let Some(variant) = codex_originator_variant
            {
                return variant;
            }
            return match value {
                "cli" => "cli",
                "tui" => "tui",
                "desktop" => "desktop",
                "work_desktop" => "work_desktop",
                "work_web" => "work_web",
                "work_mobile" => "work_mobile",
                "work_cca" => "work_cca",
                "chatgpt_cca" => "chatgpt_cca",
                "chatgpt_atlas" => "chatgpt_atlas",
                "chatgpt_desktop" => "chatgpt_desktop",
                "chatgpt_android_remote" => "chatgpt_android_remote",
                "chatgpt_ios_remote" => "chatgpt_ios_remote",
                "app_server" => "app_server",
                "app_server_sdk" => "app_server_sdk",
                "mcp_server" => "mcp_server",
                "exec" => "exec",
                "backend" => "backend",
                "vscode" => "vscode",
                "sdk" => "sdk",
                "web" => "web",
                _ => "unknown",
            };
        }
        match attributed_client_kind {
            Some(ClientKind::Codex) => codex_originator_variant.unwrap_or("cli"),
            Some(ClientKind::ClaudeCode) => "cli",
            Some(
                ClientKind::GeminiCli
                | ClientKind::GrokBuild
                | ClientKind::Cursor
                | ClientKind::Cline
                | ClientKind::RooCode
                | ClientKind::Continue
                | ClientKind::Aider
                | ClientKind::OpenCode
                | ClientKind::Goose
                | ClientKind::OpenWebUi
                | ClientKind::Windsurf
                | ClientKind::KiloCode
                | ClientKind::LiteLlm
                | ClientKind::Ollama
                | ClientKind::LmStudio
                | ClientKind::Chatbox
                | ClientKind::DeepSeekHarness
                | ClientKind::WorkBuddy
                | ClientKind::Pi,
            ) => "cli",
            Some(ClientKind::OpenaiCompat | ClientKind::Unknown) | None => "unknown",
        }
    }

    /// Return a normalized root/subagent/internal role.
    pub fn derived_agent_role(&self) -> &'static str {
        if self.client_attribution.is_some() {
            return self
                .agent_role
                .as_deref()
                .and_then(crate::client_attribution::role)
                .unwrap_or("unknown");
        }
        if let Some(metadata) = &self.codex_metadata {
            return codex_agent_role(metadata);
        }
        match self.agent_role.as_deref().or_else(|| {
            self.client_declared
                .as_ref()
                .and_then(|m| m.agent_role.as_deref())
        }) {
            Some("root") => "root",
            Some("subagent") => "subagent",
            Some("guardian") => "guardian",
            Some("review") => "review",
            Some("memory") => "memory",
            Some("title") => "title",
            Some("automation") => "automation",
            Some("system") => "system",
            Some("ambient") => "ambient",
            _ => "unknown",
        }
    }

    pub fn is_in_flight(&self) -> bool {
        self.phase == Some(RuntimeEventPhase::InFlight)
    }

    /// HTTP 状态与最终执行结果分别记录；缺 outcome 时不能从状态码推断。
    pub fn is_succeeded(&self) -> bool {
        !self.is_in_flight() && self.outcome == Some(RuntimeEventOutcome::Succeeded)
    }

    pub fn is_failed(&self) -> bool {
        !self.is_in_flight() && self.outcome == Some(RuntimeEventOutcome::Failed)
    }

    pub fn is_cancelled(&self) -> bool {
        !self.is_in_flight() && self.outcome == Some(RuntimeEventOutcome::Cancelled)
    }

    /// 展示用:按类型过滤并按时间降序;时间戳相同保持原数组顺序(插入序,新的在前)。
    /// 引擎的 upsert 原地更新不移动行位置,排序统一放展示层。
    pub fn ordered<'a>(
        events: &'a [RuntimeEvent],
        kind_filter: Option<&str>,
    ) -> Vec<&'a RuntimeEvent> {
        let mut filtered: Vec<&RuntimeEvent> = events
            .iter()
            .filter(|e| kind_filter.is_none_or(|k| e.kind == k))
            .collect();
        // sort_by 是稳定排序:同 timestamp 保持原序。
        filtered.sort_by(|a, b| {
            b.timestamp
                .partial_cmp(&a.timestamp)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        filtered
    }

    /// 按事件类型各留最近 `per_kind_limit` 条(入参新→旧,返回保持原顺序)。
    /// 进行中事件全量保留，历史窗口上限不能使仍在执行的请求消失。
    pub fn trimmed(events: Vec<RuntimeEvent>, per_kind_limit: usize) -> Vec<RuntimeEvent> {
        if events.len() <= per_kind_limit {
            return events;
        }
        let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        events
            .into_iter()
            .filter(|event| {
                if event.is_in_flight() {
                    return true;
                }
                let count = counts.entry(event.kind.clone()).or_insert(0);
                if *count < per_kind_limit {
                    *count += 1;
                    true
                } else {
                    false
                }
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct RuntimeSnapshot {
    #[serde(rename = "clientFailures", default)]
    pub client_failures: i64,
    #[serde(rename = "clientRequests", default)]
    pub client_requests: i64,
    #[serde(rename = "clientSuccesses", default)]
    pub client_successes: i64,
    #[serde(default)]
    pub failovers: i64,
    #[serde(rename = "recentEvents", default)]
    pub recent_events: Vec<RuntimeEvent>,
    #[serde(rename = "upstreamAttempts", default)]
    pub upstream_attempts: i64,
    #[serde(rename = "upstreamFailures", default)]
    pub upstream_failures: i64,
    #[serde(rename = "upstreamSuccesses", default)]
    pub upstream_successes: i64,
}

impl RuntimeSnapshot {
    /// 插入或原地更新事件:同 id 原地覆盖(数组位置不动,保住 in-flight→完成的行位置);
    /// 新事件插到最前,并按 per-kind 上限裁剪。**计数不在这里**——in-flight 插入不计数,
    /// 完成时由引擎按口径计数一次。
    pub fn upsert_event(&mut self, mut event: RuntimeEvent) {
        event.refresh_cache_read();
        if let Some(existing) = self.recent_events.iter_mut().find(|e| e.id == event.id) {
            *existing = event;
            return;
        }
        self.recent_events.insert(0, event);
        let events = std::mem::take(&mut self.recent_events);
        self.recent_events = RuntimeEvent::trimmed(events, MAX_RECENT_EVENTS_PER_KIND);
    }

    pub fn from_json(data: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(data)
    }

    pub fn to_json_pretty(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 诊断捕获**详情**是 Admin API 直接序列化这个结构体的结果(索引记录反而是
    /// `engine.rs` 手写的 `json!`,那边一直是 `requestID`/`featureRuleID` 大写口径)。
    /// 一旦 ID 结尾字段落到 serde 的 camelCase 规则上就会变成 `requestId`/`endpointId`,
    /// 而 WebUI 读 `record.requestID`、`attempt.endpointID`/`attempt.outboundURL`,
    /// macOS 侧那三个字段还是非可选的——整条详情会直接解码失败。
    #[test]
    fn diagnostic_capture_detail_wire_keeps_uppercase_id_keys() {
        let payload = serde_json::json!({
            "requestID": "REQ-1",
            "timestamp": 1.0,
            "method": "POST",
            "path": "/v1/messages",
            "inboundHeaders": [],
            "inboundBody": "{}",
            "inboundBodyBytes": 2,
            "clientKind": "claude_code",
            "requestPurpose": "standard",
            "clientModel": "claude-opus-5",
            "effectiveModel": "claude-opus-5",
            "featureRuleID": "rule-1",
            "attempts": [{
                "id": "A-1",
                "endpointID": "ep-1",
                "endpointName": "up",
                "protocol": "anthropic",
                "startedAtMS": 1,
                "outboundMethod": "POST",
                "outboundURL": "https://up.invalid/v1/messages",
                "outboundHeaders": [],
                "outboundBody": "{}",
                "outboundBodyBytes": 2,
                "responseStatus": 200,
                "responseHeaders": [],
                "upstreamChunks": [],
                "error": null,
                "completedAtMS": 5,
            }],
            "clientChunks": [],
            "completedAtMS": 6,
            "statusCode": 200,
            "outcome": "succeeded",
            "failureKind": null,
            "failureDetail": null,
        });
        let record: DiagnosticRequestCapture =
            serde_json::from_value(payload).expect("当前诊断形状必须可读");
        let snapshot_record = record.clone();
        assert!(std::sync::Arc::ptr_eq(
            &record.inbound_body,
            &snapshot_record.inbound_body
        ));
        assert!(std::sync::Arc::ptr_eq(
            &record.attempts[0].outbound_body,
            &snapshot_record.attempts[0].outbound_body,
        ));
        let wire = serde_json::to_value(&record).expect("序列化");

        assert_eq!(wire["requestID"], "REQ-1");
        assert_eq!(wire["inboundBody"], "{}");
        assert_eq!(wire["featureRuleID"], "rule-1");
        assert_eq!(wire["attempts"][0]["endpointID"], "ep-1");
        assert_eq!(
            wire["attempts"][0]["outboundURL"],
            "https://up.invalid/v1/messages"
        );
        for stale in ["requestId", "featureRuleId"] {
            assert!(wire.get(stale).is_none(), "详情 wire 残留小写键 {stale}");
        }
        for stale in ["endpointId", "outboundUrl"] {
            assert!(
                wire["attempts"][0].get(stale).is_none(),
                "尝试 wire 残留小写键 {stale}"
            );
        }
    }

    fn event(id: &str, kind: &str, ts: f64) -> RuntimeEvent {
        RuntimeEvent {
            inbound_token: None,
            request_kind: None,
            client_attribution: None,
            request_trace: None,
            source_ip: None,
            session_source: None,
            hook_event: None,
            cache_read: None,
            client_kind: None,
            client_variant: None,
            agent_role: None,
            agent_name: None,
            parent_thread_id: None,
            parent_turn_id: None,
            root_turn_id: None,
            codex_metadata: None,
            client_declared: None,
            grok_metadata: None,
            client_model: None,
            source_format: None,
            target_format: None,
            route_mode: None,
            transport: None,
            duration_ms: 0,
            effective_model: None,
            endpoint_id: None,
            endpoint_name: None,
            model_group_id: None,
            model_group_name: None,
            failover: false,
            feature_rule_id: None,
            failure_detail: None,
            failure_kind: None,
            failure_phase: None,
            id: id.into(),
            kind: kind.into(),
            message: None,
            tool_calls: None,
            outcome: None,
            phase: None,
            request_purpose: None,
            request_id: None,
            request_method: None,
            request_path: None,
            route_intent: None,
            session_id: None,
            sticky_key: None,
            status_code: 200,
            timestamp: ts,
            ttfb_ms: None,
            upstream_duration_ms: None,
            upstream_ttfb_ms: None,
            stream_trace: None,
            timeout_ms: None,
            upstream_host: None,
            upstream_model: None,
            upstream_request_id: None,
            upstream_status_code: None,
        }
    }

    fn in_flight(id: &str, kind: &str, ts: f64) -> RuntimeEvent {
        RuntimeEvent {
            session_source: None,
            hook_event: None,
            cache_read: None,
            phase: Some(RuntimeEventPhase::InFlight),
            status_code: 0,
            ..event(id, kind, ts)
        }
    }

    #[test]
    fn upsert_updates_in_place_without_moving() {
        let mut snapshot = RuntimeSnapshot::default();
        snapshot.upsert_event(event("a", KIND_CLIENT, 1.0));
        snapshot.upsert_event(in_flight("b", KIND_UPSTREAM, 2.0));
        snapshot.upsert_event(event("c", KIND_CLIENT, 3.0));
        assert_eq!(snapshot.recent_events[1].id, "b");

        // 原地更新 b:位置不动、内容替换。
        snapshot.upsert_event(RuntimeEvent {
            session_source: None,
            hook_event: None,
            cache_read: None,
            phase: None,
            status_code: 200,
            timestamp: 9.0,
            ..event("b", KIND_UPSTREAM, 9.0)
        });
        assert_eq!(snapshot.recent_events.len(), 3);
        assert_eq!(snapshot.recent_events[1].id, "b");
        assert_eq!(snapshot.recent_events[1].status_code, 200);
        assert!(!snapshot.recent_events[1].is_in_flight());
    }

    #[test]
    fn trim_keeps_per_kind_quota_and_in_flight_extra() {
        let mut events = Vec::new();
        // 新→旧:300 条 upstream、3 条 client、250 条 in-flight upstream。
        for i in 0..250 {
            events.push(in_flight(
                &format!("f{i}"),
                KIND_UPSTREAM,
                1000.0 - i as f64,
            ));
        }
        for i in 0..300 {
            events.push(event(&format!("u{i}"), KIND_UPSTREAM, 900.0 - i as f64));
        }
        for i in 0..3 {
            events.push(event(&format!("c{i}"), KIND_CLIENT, 500.0 - i as f64));
        }
        let trimmed = RuntimeEvent::trimmed(events, 200);
        let upstream_completed = trimmed
            .iter()
            .filter(|e| e.kind == KIND_UPSTREAM && !e.is_in_flight())
            .count();
        let upstream_in_flight = trimmed
            .iter()
            .filter(|e| e.kind == KIND_UPSTREAM && e.is_in_flight())
            .count();
        let clients = trimmed.iter().filter(|e| e.kind == KIND_CLIENT).count();
        assert_eq!(upstream_completed, 200); // 完成配额
        assert_eq!(upstream_in_flight, 250); // 进行中全量保留
        assert_eq!(clients, 3); // client 不被 upstream 挤掉
        // 保留的是最新的(数组前端)。
        assert!(trimmed.iter().any(|e| e.id == "u0"));
        assert!(!trimmed.iter().any(|e| e.id == "u299"));
    }

    #[test]
    fn ordered_filters_and_sorts_stable() {
        let events = vec![
            event("a", KIND_CLIENT, 5.0),
            event("b", KIND_UPSTREAM, 7.0),
            event("c", KIND_CLIENT, 7.0),
            event("d", KIND_CLIENT, 6.0),
        ];
        let ordered = RuntimeEvent::ordered(&events, Some(KIND_CLIENT));
        let ids: Vec<&str> = ordered.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["c", "d", "a"]);
        let all = RuntimeEvent::ordered(&events, None);
        let ids: Vec<&str> = all.iter().map(|e| e.id.as_str()).collect();
        // 同戳 7.0:保持原数组顺序 b 在 c 前。
        assert_eq!(ids, vec!["b", "c", "d", "a"]);
    }

    #[test]
    fn runtime_snapshot_roundtrip_matches_swift_shape() {
        // 当前运行快照的 Swift/Rust 公共形状。
        let source = r#"{
  "clientFailures" : 7,
  "clientRequests" : 76,
  "clientSuccesses" : 68,
  "failovers" : 0,
  "recentEvents" : [
    {
      "durationMS" : 9581,
      "endpointID" : "main-a",
      "endpointName" : "A",
      "failover" : false,
      "id" : "EED36CA5-7D07-4F67-8307-F0E810E6730F",
      "kind" : "upstream",
      "phase" : "inFlight",
      "requestPurpose" : "standard",
      "statusCode" : 200,
      "timestamp" : 807287975.215088,
      "ttfbMS" : 812,
      "upstreamHost" : "example.com",
      "upstreamModel" : "claude-fable-5"
    }
  ],
  "upstreamAttempts" : 80,
  "upstreamFailures" : 9,
  "upstreamSuccesses" : 71
}"#;
        let snapshot = RuntimeSnapshot::from_json(source).expect("decode swift stats");
        assert_eq!(snapshot.client_requests, 76);
        let ev = &snapshot.recent_events[0];
        assert_eq!(ev.duration_ms, 9581);
        // 首字节远早于流结束:这正是 ttfbMS 存在的意义(单看 durationMS 分不清
        // 「上游卡住」和「正常长输出」)。
        assert_eq!(ev.ttfb_ms, Some(812));
        assert!(ev.is_in_flight());
        assert_eq!(
            ev.request_purpose,
            Some(crate::routing::RequestPurpose::Standard)
        );
        assert!((apple_to_unix_epoch(ev.timestamp) - 1_785_595_175.215_088).abs() < 1.0);

        // 重编码后的值树保持公共 wire 形状。
        let reencoded = snapshot.to_json_pretty().unwrap();
        let original: serde_json::Value = serde_json::from_str(source).unwrap();
        let ours: serde_json::Value = serde_json::from_str(&reencoded).unwrap();
        assert_eq!(original, ours);

        // 缺 requestPurpose / phase / ttfbMS 的旧事件正常往返,且不凭空产出新键
        // ——老版 app 写出的 stats.json 必须原样读回,否则回退一次就丢数据。
        let legacy = r#"{"recentEvents":[{"durationMS":5,"failover":false,"id":"X","kind":"client","statusCode":200,"timestamp":1.5}]}"#;
        let snapshot = RuntimeSnapshot::from_json(legacy).unwrap();
        assert_eq!(snapshot.recent_events[0].request_purpose, None);
        assert_eq!(snapshot.recent_events[0].outcome, None);
        assert_eq!(snapshot.recent_events[0].failure_kind, None);
        assert_eq!(snapshot.recent_events[0].request_id, None);
        assert_eq!(snapshot.recent_events[0].phase, None);
        assert_eq!(snapshot.recent_events[0].ttfb_ms, None);
        assert_eq!(snapshot.recent_events[0].effective_model, None);
        assert_eq!(snapshot.recent_events[0].client_kind, None);
        assert!(!snapshot.recent_events[0].is_in_flight());
        assert!(!snapshot.to_json_pretty().unwrap().contains("ttfbMS"));
        assert!(
            !snapshot
                .to_json_pretty()
                .unwrap()
                .contains("effectiveModel"),
            "老 stats.json 不得凭空长出 effectiveModel 键"
        );
        assert!(
            !snapshot.to_json_pretty().unwrap().contains("clientKind"),
            "老 stats.json 不得凭空长出 clientKind 键"
        );
    }

    #[test]
    fn client_kind_detect_prefers_user_agent_over_dialect() {
        // CC 的 UA 产品名稳定,版本号随升级变化,只认前缀。
        assert_eq!(
            ClientKind::detect(Some("claude-cli/2.1.220 (external, cli)"), false),
            ClientKind::ClaudeCode
        );
        assert_eq!(
            ClientKind::detect(Some("claude-code/2.1.220 (cli)"), false),
            ClientKind::ClaudeCode
        );
        assert_eq!(
            ClientKind::detect(
                Some("Claude-User (claude-code/2.1.220; +https://support.anthropic.com/)"),
                false
            ),
            ClientKind::ClaudeCode
        );
        // 即使经兼容层入站,UA 说是 CC 就是 CC。
        assert_eq!(
            ClientKind::detect(Some("claude-cli/1.0.0"), true),
            ClientKind::ClaudeCode
        );
        // Codex 的 UA 形态多变(codex_cli_rs / Codex.app 等),大小写不敏感地认子串。
        assert_eq!(
            ClientKind::detect(Some("codex_cli_rs/0.5.0"), true),
            ClientKind::Codex
        );
        assert_eq!(
            ClientKind::detect(
                Some("GeminiCLI/0.1.0/gemini-2.5-pro (darwin; arm64; cli)"),
                true
            ),
            ClientKind::GeminiCli
        );
        assert_eq!(
            ClientKind::detect(Some("Codex/151.0 Desktop"), false),
            ClientKind::Codex
        );
        assert_eq!(
            ClientKind::detect(Some("notcodex-proxy/1.0"), true),
            ClientKind::OpenaiCompat
        );
        // Grok Build 对外仍使用 grok-shell 产品名；pager 形态也会保留该段。
        assert_eq!(
            ClientKind::detect(Some("grok-shell/0.2.119 (macos; aarch64)"), true),
            ClientKind::GrokBuild
        );
        assert_eq!(
            ClientKind::detect(
                Some("grok-pager/0.2.119 grok-shell/0.2.119 (macos; aarch64)"),
                true
            ),
            ClientKind::GrokBuild
        );
        for (ua, expected) in [
            ("Cursor/0.48.6", ClientKind::Cursor),
            ("Cline/3.14.0", ClientKind::Cline),
            ("roo-code/3.20.0", ClientKind::RooCode),
            ("Continue/1.0.0", ClientKind::Continue),
            ("aider/0.86.1", ClientKind::Aider),
            ("OpenCode/0.1.0", ClientKind::OpenCode),
            ("goose/1.2.0", ClientKind::Goose),
            ("open-webui/0.6.0", ClientKind::OpenWebUi),
            ("Windsurf/1.9.0", ClientKind::Windsurf),
            ("kilo-code/4.0.0", ClientKind::KiloCode),
            ("LiteLLM/1.74.0", ClientKind::LiteLlm),
            ("Ollama/0.12.0", ClientKind::Ollama),
            ("LM-Studio/0.3.0", ClientKind::LmStudio),
            ("Chatbox/1.20.0", ClientKind::Chatbox),
            (
                "deepseek-harness/0.2.2-alpha.2 (+https://github.com/deepseek-ai/deepseek-harness)",
                ClientKind::DeepSeekHarness,
            ),
            (
                "WorkBuddy/5.5.6 WorkBuddy AI/5.5.6 CLI/5.5.6",
                ClientKind::WorkBuddy,
            ),
            (
                "WorkBuddy/5.5.6 WorkBuddy/5.5.6 CLI/5.5.6",
                ClientKind::WorkBuddy,
            ),
            ("CLI/2.137.1 WorkBuddy AI/2.137.1", ClientKind::WorkBuddy),
        ] {
            assert_eq!(
                ClientKind::detect(Some(ua), true),
                expected,
                "UA {ua} should retain its high-confidence product attribution"
            );
        }
        // A generic SDK/browser marker must remain a protocol-level fallback.
        assert_eq!(
            ClientKind::detect(Some("OpenAI/Python 1.99.0"), true),
            ClientKind::OpenaiCompat
        );
        // 未知 UA:按入站方言兜底,缺 UA 同理。
        assert_eq!(
            ClientKind::detect(Some("curl/8.7.1"), true),
            ClientKind::OpenaiCompat
        );
        assert_eq!(
            ClientKind::detect(Some("curl/8.7.1"), false),
            ClientKind::Unknown
        );
        assert_eq!(ClientKind::detect(None, true), ClientKind::OpenaiCompat);
        assert_eq!(ClientKind::detect(None, false), ClientKind::Unknown);
    }

    #[test]
    fn client_kind_detects_codex_originator_when_user_agent_is_generic_or_missing() {
        for originator in [
            "Codex Desktop",
            "Codex Desktop/1.2",
            "codex_cli_rs",
            "codex-tui",
            "codex_vscode",
            "codex_work_desktop",
            "codex_work_web",
            "codex_work_mobile",
            "codex_work_cca",
            "chatgpt_cca",
            "codex_desktop",
            "codex_atlas",
            "codex_chatgpt_desktop",
            "codex_chatgpt_android_remote",
            "codex_chatgpt_ios_remote",
            "codex_app_server_daemon",
            "codex-app-server",
            "codex-app-server-sdk",
            "codex_mcp_server",
            "codex_exec",
            "codex-cli",
            "codex_sdk_ts",
            "codex_tui",
            "codex_cli",
            "codex-backend",
            "Codex Something Else",
        ] {
            assert_eq!(
                ClientKind::detect_with_originator(Some("Mozilla/5.0"), Some(originator), true,),
                ClientKind::Codex,
                "originator {originator}"
            );
        }
        assert_eq!(
            ClientKind::detect_with_originator(Some("codex_cli_rs/1.0"), Some("other"), true,),
            ClientKind::Codex
        );
        // UA remains authoritative when it identifies another first-party
        // client; an untrusted Originator must not override it.
        assert_eq!(
            ClientKind::detect_with_originator(
                Some("claude-cli/2.1.0"),
                Some("Codex Desktop"),
                true,
            ),
            ClientKind::ClaudeCode
        );
        assert_eq!(
            ClientKind::detect_with_originator(None, Some("codex_work_web_extra"), true),
            ClientKind::OpenaiCompat
        );
        assert!(!is_codex_originator("codex_work_web_extra"));
        assert_eq!(codex_originator_variant("codex_work_web_extra"), None);
    }

    #[test]
    fn codex_metadata_reads_originator_from_canonical_body() {
        let body = serde_json::json!({
            "client_metadata": {
                "x-codex-turn-metadata":
                    "{\"originator\":\"Codex Desktop/1.2\",\"thread_source\":\"user\"}"
            }
        });
        let metadata = CodexMetadata::from_request(&[], Some(&body)).expect("metadata");
        assert_eq!(metadata.originator.as_deref(), Some("Codex Desktop/1.2"));
        assert_eq!(
            ClientKind::detect_with_originator(
                Some("Mozilla/5.0"),
                metadata.originator.as_deref(),
                true,
            ),
            ClientKind::Codex
        );
    }

    #[test]
    fn client_kind_wire_values_are_stable() {
        // 字符串值是 stats/admin API 契约,Swift 侧按同名解码。
        for (kind, wire) in [
            (ClientKind::ClaudeCode, "claude_code"),
            (ClientKind::Codex, "codex"),
            (ClientKind::GeminiCli, "gemini_cli"),
            (ClientKind::GrokBuild, "grok_build"),
            (ClientKind::Cursor, "cursor"),
            (ClientKind::Cline, "cline"),
            (ClientKind::RooCode, "roo_code"),
            (ClientKind::Continue, "continue"),
            (ClientKind::Aider, "aider"),
            (ClientKind::OpenCode, "open_code"),
            (ClientKind::Goose, "goose"),
            (ClientKind::OpenWebUi, "open_web_ui"),
            (ClientKind::Windsurf, "windsurf"),
            (ClientKind::KiloCode, "kilo_code"),
            (ClientKind::LiteLlm, "lite_llm"),
            (ClientKind::Ollama, "ollama"),
            (ClientKind::LmStudio, "lm_studio"),
            (ClientKind::Chatbox, "chatbox"),
            (ClientKind::DeepSeekHarness, "deepseek_harness"),
            (ClientKind::WorkBuddy, "workbuddy"),
            (ClientKind::OpenaiCompat, "openai_compat"),
            (ClientKind::Unknown, "unknown"),
        ] {
            assert_eq!(kind.as_str(), wire);
            assert_eq!(serde_json::to_value(kind).unwrap(), serde_json::json!(wire));
            assert_eq!(
                serde_json::from_value::<ClientKind>(serde_json::json!(wire)).unwrap(),
                kind
            );
        }
    }

    #[test]
    fn explicit_unknown_client_is_distinct_from_legacy_missing_client_kind() {
        let legacy = event("legacy", KIND_CLIENT, 1.0);
        let legacy_json = serde_json::to_value(&legacy).unwrap();
        assert_eq!(legacy.client_kind, None);
        assert!(legacy_json.get("clientKind").is_none());

        let unknown = RuntimeEvent {
            session_source: None,
            hook_event: None,
            cache_read: None,
            client_kind: Some(ClientKind::Unknown),
            ..event("unknown", KIND_CLIENT, 2.0)
        };
        assert_eq!(
            serde_json::to_value(&unknown).unwrap()["clientKind"],
            serde_json::json!("unknown")
        );
    }

    #[test]
    fn structured_failure_preserves_http_status_without_inferring_missing_outcome() {
        assert_eq!(
            RuntimeFailureKind::ClientRequestRejected.as_str(),
            "client_request_rejected"
        );
        assert_eq!(
            serde_json::to_value(RuntimeFailureKind::ClientRequestRejected).unwrap(),
            serde_json::json!("client_request_rejected")
        );

        let mut current = event("REQUEST-1", KIND_CLIENT, 2.0);
        current.status_code = 200;
        current.outcome = Some(RuntimeEventOutcome::Failed);
        current.failure_kind = Some(RuntimeFailureKind::StreamInterrupted);
        current.failure_phase = Some(RuntimeFailurePhase::ResponseStream);
        current.failure_detail = Some("connection reset by peer".into());
        current.request_id = Some("REQUEST-1".into());
        current.upstream_status_code = Some(200);
        assert!(current.is_failed());
        assert!(!current.is_succeeded());

        let encoded = serde_json::to_string(&current).unwrap();
        let decoded: RuntimeEvent = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, current);

        for status in [200, 499, 503] {
            let mut missing_outcome = event("missing-outcome", KIND_CLIENT, 1.0);
            missing_outcome.status_code = status;
            missing_outcome.outcome = None;
            assert!(!missing_outcome.is_succeeded());
            assert!(!missing_outcome.is_cancelled());
            assert!(!missing_outcome.is_failed());
        }

        let mut in_flight_with_headers = event("streaming", KIND_CLIENT, 3.0);
        in_flight_with_headers.status_code = 200;
        in_flight_with_headers.phase = Some(RuntimeEventPhase::InFlight);
        assert!(!in_flight_with_headers.is_succeeded());
        assert!(!in_flight_with_headers.is_failed());
    }

    #[test]
    fn stream_trace_roundtrips_with_camel_case_wire_names() {
        let mut current = event("trace", KIND_CLIENT, 1.0);
        current.stream_trace = Some(StreamTrace {
            output_span_ms: Some(1000),
            output_batch_count: Some(4),
            reasoning_output_observed: Some(false),
            server_tool_pause_ms: Some(250),
            provider_response_duration_ms: Some(9000),
            tool_calls_truncated: false,
            cache_read_evidence: None,
            chunk_count: Some(3),
            bytes_received: Some(128),
            max_chunk_gap_ms: Some(60_000),
            last_chunk_at_ms: Some(60_100),
            terminal_event: None,
            usage: Some(ResponseUsage {
                input_tokens: Some(10),
                output_tokens: Some(42),
                ..ResponseUsage::default()
            }),
            stop_reason: Some("end_turn".into()),
            websocket_trace: None,
        });
        let encoded = serde_json::to_value(&current).unwrap();
        assert_eq!(encoded["streamTrace"]["outputSpanMS"], 1000);
        assert_eq!(encoded["streamTrace"]["outputBatchCount"], 4);
        assert_eq!(encoded["streamTrace"]["reasoningOutputObserved"], false);
        assert_eq!(encoded["streamTrace"]["serverToolPauseMS"], 250);
        assert_eq!(encoded["streamTrace"]["providerResponseDurationMS"], 9000);
        assert_eq!(encoded["streamTrace"]["chunkCount"], 3);
        assert_eq!(encoded["streamTrace"]["maxChunkGapMS"], 60_000);
        assert_eq!(encoded["streamTrace"]["usage"]["inputTokens"], 10);
        assert_eq!(encoded["streamTrace"]["stopReason"], "end_turn");
        assert!(
            !encoded["streamTrace"]
                .as_object()
                .unwrap()
                .contains_key("terminalEvent")
        );
        assert_eq!(
            serde_json::from_value::<RuntimeEvent>(encoded).unwrap(),
            current
        );
    }

    #[test]
    fn runtime_protocol_observability_roundtrips_and_legacy_events_omit_it() {
        let legacy = event("legacy-protocol", KIND_CLIENT, 1.0);
        let legacy_json = serde_json::to_value(&legacy).unwrap();
        assert!(legacy_json.get("sourceFormat").is_none());
        assert!(legacy_json.get("targetFormat").is_none());
        assert!(legacy_json.get("routeMode").is_none());

        let current = RuntimeEvent {
            session_source: None,
            hook_event: None,
            cache_read: None,
            source_format: Some(ProviderProtocol::OpenAIResponses),
            target_format: Some(ProviderProtocol::Anthropic),
            route_mode: Some(RouteMode::Translated),
            ..event("protocol", KIND_UPSTREAM, 2.0)
        };
        let encoded = serde_json::to_value(&current).unwrap();
        assert_eq!(encoded["sourceFormat"], "openai-responses");
        assert_eq!(encoded["targetFormat"], "anthropic");
        assert_eq!(encoded["routeMode"], "translated");
        assert_eq!(
            serde_json::from_value::<RuntimeEvent>(encoded).unwrap(),
            current
        );
    }

    #[test]
    fn explicit_pi_task_identity_is_bounded_and_does_not_invent_parent_links() {
        let headers = vec![
            ("x-sumpter-agent-role".into(), "memory".into()),
            (
                "x-sumpter-agent-name".into(),
                "observational-memory%2Fobserver".into(),
            ),
            ("x-sumpter-attribution-encoding".into(), "uri-v1".into()),
        ];
        let mut value = event("pi-task", KIND_CLIENT, 1.0);
        value.client_kind = Some(ClientKind::Pi);
        value.client_declared = ClientDeclaredMetadata::from_headers(&headers);
        value.refresh_cache_read();
        assert_eq!(value.agent_role.as_deref(), Some("memory"));
        assert_eq!(
            value.agent_name.as_deref(),
            Some("observational-memory/observer")
        );
        assert!(value.parent_thread_id.is_none());
        assert!(value.parent_turn_id.is_none());
        assert!(value.codex_metadata.is_none());
        assert!(
            ClientDeclaredMetadata::from_headers(&[
                ("x-sumpter-agent-role".into(), "made-up".into()),
                ("x-sumpter-agent-name".into(), "x".repeat(129)),
            ])
            .is_none()
        );
    }

    #[test]
    fn client_declared_metadata_sanitizes_paths_and_rejects_unusable_values() {
        let headers = vec![
            ("X-Sumpter-Project".into(), "  automode-proxy  ".into()),
            (
                "x-sumpter-workspace".into(),
                "/Users/kkl/.claude/automode-proxy".into(),
            ),
            (
                "x-sumpter-git-remote".into(),
                "https://user:token@github.com/domoxiaojun/sumpter.git?ref=main".into(),
            ),
        ];
        let declared = ClientDeclaredMetadata::from_headers(&headers).expect("declared");
        // header 名大小写不敏感,值 trim。
        assert_eq!(declared.project.as_deref(), Some("automode-proxy"));
        // 绝对路径只留脱敏尾两段,不暴露完整本机路径。
        assert_eq!(
            declared.workspace.as_deref(),
            Some(".../.claude/automode-proxy")
        );
        // 凭据与 query 都被剥掉。
        assert_eq!(
            declared.git_remote.as_deref(),
            Some("https://github.com/domoxiaojun/sumpter.git")
        );

        let with_user = ClientDeclaredMetadata::from_headers(&[
            ("x-sumpter-project".into(), "sumpter".into()),
            (
                "x-sumpter-workspace".into(),
                "/Users/kkl/Documents/claude/sumpter".into(),
            ),
            ("x-sumpter-user".into(), "kkl".into()),
        ])
        .expect("declared");
        assert_eq!(with_user.user.as_deref(), Some("kkl"));
        assert_eq!(with_user.source_user.as_deref(), Some("kkl"));
        assert!(
            ClientDeclaredMetadata::from_headers(&[("x-sumpter-user".into(), "kkl/root".into())])
                .is_none(),
            "带路径分隔的用户名必须丢弃"
        );
        assert!(
            ClientDeclaredMetadata::from_headers(&[("x-sumpter-user".into(), "用户".into())])
                .is_none(),
            "非 ASCII 用户名必须丢弃"
        );

        // 空值、纯空白、含控制字符一律丢弃该字段。
        let bad = vec![
            ("x-sumpter-project".into(), "   ".into()),
            ("x-sumpter-workspace".into(), "ok\u{7}bell".into()),
            ("x-sumpter-git-remote".into(), String::new()),
        ];
        assert!(ClientDeclaredMetadata::from_headers(&bad).is_none());

        // 三个 header 全缺 -> None,保持未配置用户与旧事件的紧凑 wire 形状。
        assert!(ClientDeclaredMetadata::from_headers(&[]).is_none());

        // 超长 project 被截断而不是整体丢弃。
        let long = vec![("x-sumpter-project".into(), "p".repeat(4096))];
        let truncated = ClientDeclaredMetadata::from_headers(&long).expect("declared");
        assert_eq!(
            truncated.project.as_deref().map(str::len),
            Some(CODEX_METADATA_MAX_LABEL_BYTES)
        );
    }

    #[test]
    fn local_user_from_workspace_path_reads_home_segments() {
        assert_eq!(
            local_user_from_workspace_path("/Users/kkl/Documents/claude/sumpter").as_deref(),
            Some("kkl")
        );
        assert_eq!(
            local_user_from_workspace_path("/home/kkl/.codex/work").as_deref(),
            Some("kkl")
        );
        assert_eq!(
            local_user_from_workspace_path(r"C:\Users\kkl\src\app").as_deref(),
            Some("kkl")
        );
        assert_eq!(
            local_user_from_workspace_path("/Users/user.name-1/proj").as_deref(),
            Some("user.name-1")
        );
        assert!(local_user_from_workspace_path("/Users/Shared/Documents").is_none());
        assert!(local_user_from_workspace_path(".../claude/sumpter").is_none());
        assert!(local_user_from_workspace_path("/opt/sumpter").is_none());
        assert!(local_user_from_workspace_path("/Users/kkl/root").is_some());
    }

    #[test]
    fn workspace_v2_identity_uses_full_paths_source_scope_and_bounded_display() {
        let identity = |path: &str, source: Option<&str>| {
            WorkspaceIdentity::from_paths(&[path.to_owned()], source).unwrap()
        };
        let a = identity("/srv/customer-a/apps/api", Some("host-a"));
        let b = identity("/srv/customer-b/apps/api", Some("host-a"));
        assert_eq!(a.name, b.name);
        assert_ne!(a.key, b.key);
        assert_eq!(
            a,
            identity("/srv/./customer-a/apps/x/../api/", Some("host-a"))
        );
        assert_ne!(
            a.key,
            identity("/srv/customer-a/apps/api", Some("host-b")).key
        );
        assert_ne!(
            identity("/a", None).key,
            identity("/a", Some("unscoped")).key
        );
        assert_ne!(identity(r"/a\b", None).key, identity("/a/b", None).key);
        assert_ne!(identity("C:/a", None).key, identity("/C:/a", None).key);
        assert_eq!(identity(r"C:\a\b", None).key, identity("C:/a/b", None).key);
        assert!(
            identity(&format!("/{}", "中文".repeat(200)), None)
                .name
                .len()
                <= CODEX_METADATA_MAX_LABEL_BYTES
        );
        for invalid in ["relative/path", ".../apps/api", "/a\nb"] {
            assert!(WorkspaceIdentity::from_paths(&[invalid.into()], None).is_none());
        }
        assert_eq!(
            WorkspaceIdentity::from_paths(&["/a".into(), "/b".into()], None),
            WorkspaceIdentity::from_paths(&["/b".into(), "/a".into(), "/a".into()], None)
        );
    }

    #[test]
    fn workspace_v2_ingestion_does_not_reconstruct_historical_identity() {
        let mut headers = vec![
            (
                "x-sumpter-workspace".into(),
                "/srv/customer-a/apps/api".into(),
            ),
            ("x-sumpter-source-id".into(), "host-a".into()),
            ("x-sumpter-collector-version".into(), "2.0.0-test".into()),
        ];
        let current = ClientDeclaredMetadata::from_headers(&headers).unwrap();
        assert_eq!(current.workspace.as_deref(), Some(".../apps/api"));
        assert!(current.workspace_identity.as_ref().unwrap().scoped);
        assert_eq!(current.collector_version.as_deref(), Some("2.0.0-test"));
        headers.push(("X-Sumpter-Source-Id".into(), "host-b".into()));
        assert!(
            ClientDeclaredMetadata::from_headers(&headers)
                .unwrap()
                .source_id
                .is_none()
        );
        let legacy: ClientDeclaredMetadata = serde_json::from_value(serde_json::json!({
            "workspace": ".../apps/api", "sourceWorkspace": "/srv/customer-a/apps/api"
        }))
        .unwrap();
        assert!(legacy.workspace_identity.is_none());
        assert!(
            serde_json::to_value(legacy)
                .unwrap()
                .get("workspaceIdentity")
                .is_none()
        );
    }

    #[test]
    fn client_declared_metadata_is_omitted_from_the_wire_when_absent() {
        let mut event = event("E1", KIND_CLIENT, 1.0);
        let json = serde_json::to_value(&event).expect("encode");
        assert!(
            json.get("clientDeclared").is_none(),
            "缺省不落键,旧事件 round-trip 形状不变"
        );

        event.client_declared = Some(ClientDeclaredMetadata {
            agent_role: None,
            agent_name: None,
            project: Some("demo".into()),
            workspace: None,
            git_remote: None,
            user: None,
            source_project: None,
            source_workspace: None,
            source_user: None,
            ..ClientDeclaredMetadata::default()
        });
        let json = serde_json::to_value(&event).expect("encode");
        assert_eq!(
            json["clientDeclared"],
            serde_json::json!({"project": "demo"}),
            "只落非空字段,camelCase 键名"
        );
        let back: RuntimeEvent = serde_json::from_value(json).expect("decode");
        assert_eq!(back.client_declared, event.client_declared);
    }

    #[test]
    fn grok_metadata_parses_sampling_headers_and_is_omitted_when_absent() {
        let headers = vec![
            ("X-Grok-Session-Id".into(), "  sess-1  ".into()),
            ("x-grok-conv-id".into(), "conv-1".into()),
            ("x-grok-req-id".into(), "req-1".into()),
            ("x-grok-agent-id".into(), "agent-1".into()),
            ("x-grok-turn-idx".into(), "3".into()),
            ("x-grok-transient-retry".into(), "1".into()),
            ("x-grok-model-override".into(), "grok-4.6".into()),
            ("x-grok-client-identifier".into(), "grok-shell".into()),
            ("x-grok-client-version".into(), "0.2.119".into()),
            ("x-grok-client-mode".into(), "interactive".into()),
            ("x-grok-deployment-id".into(), "deploy-1".into()),
            ("x-grok-user-id".into(), "user-1".into()),
            ("x-compactions-remaining".into(), "1".into()),
            ("x-compaction-at".into(), "80000".into()),
            ("x-grok-doom-loop-check".into(), "1024".into()),
            ("x-grok-exact-repetition-check".into(), "64".into()),
            (
                "User-Agent".into(),
                "grok-pager/0.2.119 grok-shell/0.2.119 (macos; aarch64)".into(),
            ),
            (
                "traceparent".into(),
                "00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbb-01".into(),
            ),
            ("authorization".into(), "Bearer do-not-store".into()),
        ];
        let grok = GrokMetadata::from_headers(&headers).expect("grok metadata");
        assert_eq!(grok.session_id.as_deref(), Some("sess-1"));
        assert_eq!(grok.conv_id.as_deref(), Some("conv-1"));
        assert_eq!(grok.request_id.as_deref(), Some("req-1"));
        assert_eq!(grok.agent_id.as_deref(), Some("agent-1"));
        assert_eq!(grok.turn_index.as_deref(), Some("3"));
        assert_eq!(grok.transient_retry.as_deref(), Some("1"));
        assert_eq!(grok.model_override.as_deref(), Some("grok-4.6"));
        assert_eq!(grok.client_identifier.as_deref(), Some("grok-shell"));
        assert_eq!(grok.client_version.as_deref(), Some("0.2.119"));
        assert_eq!(grok.client_mode.as_deref(), Some("interactive"));
        assert_eq!(grok.deployment_id.as_deref(), Some("deploy-1"));
        assert_eq!(grok.user_id.as_deref(), Some("user-1"));
        assert_eq!(grok.compactions_remaining.as_deref(), Some("1"));
        assert_eq!(grok.compaction_at.as_deref(), Some("80000"));
        assert_eq!(grok.doom_loop_check.as_deref(), Some("1024"));
        assert_eq!(grok.exact_repetition_check.as_deref(), Some("64"));
        assert_eq!(
            grok.user_agent.as_deref(),
            Some("grok-pager/0.2.119 grok-shell/0.2.119 (macos; aarch64)")
        );

        assert!(
            GrokMetadata::from_headers(&[("x-grok-session-id".into(), "bad\nsession".into())])
                .is_none()
        );
        assert!(GrokMetadata::from_headers(&[]).is_none());
        assert!(
            GrokMetadata::from_headers(&[("user-agent".into(), "curl/8.0".into(),)]).is_none(),
            "非 Grok UA 且无 x-grok-* 时不应落元数据"
        );

        let ua_only =
            GrokMetadata::from_headers(&[("user-agent".into(), "grok-shell/0.2.119".into())])
                .expect("ua only");
        assert_eq!(ua_only.user_agent.as_deref(), Some("grok-shell/0.2.119"));
        assert!(ua_only.session_id.is_none());

        let mut event = event("E-GROK", KIND_CLIENT, 1.0);
        let json = serde_json::to_value(&event).expect("encode");
        assert!(
            json.get("grokMetadata").is_none(),
            "缺省不落键,旧事件 round-trip 形状不变"
        );
        event.grok_metadata = Some(grok.clone());
        let json = serde_json::to_value(&event).expect("encode");
        assert_eq!(json["grokMetadata"]["sessionID"], "sess-1");
        assert_eq!(json["grokMetadata"]["convID"], "conv-1");
        assert!(json["grokMetadata"].get("authorization").is_none());
        let back: RuntimeEvent = serde_json::from_value(json).expect("decode");
        assert_eq!(back.grok_metadata, event.grok_metadata);

        let empty_codex = CodexMetadata::from_request(
            &[(
                "traceparent".into(),
                "00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbb-01".into(),
            )],
            None,
        )
        .expect("otel still marks Codex parser observed");
        assert!(
            !empty_codex.has_request_identity(),
            "只有 redacted OTel 不能当成 Codex 代理身份"
        );
    }

    #[test]
    fn codex_metadata_parser_covers_sources_precedence_and_safe_boundaries() {
        let headers = vec![
            ("x-codex-installation-id".into(), "install-secret".into()),
            ("x-openai-subagent".into(), "collab_spawn".into()),
            ("x-codex-parent-thread-id".into(), "parent-header".into()),
            ("x-codex-turn-metadata".into(), r#"{"thread_id":"thread-header","agent_name":"/root/header","turn_id":"turn-header","parent_thread_id":"parent-canonical","subagent_kind":"thread_spawn"}"#.into()),
            ("authorization".into(), "Bearer do-not-store".into()),
        ];
        let body = serde_json::json!({
            "client_metadata": {
                "x-codex-turn-metadata": r#"{"thread_id":"thread-body","agent_name":"/root/worker","turn_id":"turn-body","workspaces":{"/Users/kkl/Documents/automode-proxy":{"latest_git_commit_hash":"abc"}}}"#,
                "agent_name":"/root/flat",
                "thread_id":"thread-flat",
                "prompt":"do-not-store"
            }
        });
        let metadata = CodexMetadata::from_request(&headers, Some(&body)).unwrap();
        assert_eq!(metadata.thread_id.as_deref(), Some("thread-body"));
        assert_eq!(metadata.agent_name.as_deref(), Some("/root/worker"));
        assert!(
            metadata
                .conflicts
                .iter()
                .any(|value| value == "agentName:bodyFlat")
        );
        assert!(!metadata.extras.contains_key("agent_name"));
        assert!(
            metadata
                .conflicts
                .iter()
                .any(|value| value == "agentName:headerCanonical")
        );
        assert_eq!(
            metadata.parent_thread_id.as_deref(),
            Some("parent-canonical")
        );
        assert_eq!(metadata.subagent_header.as_deref(), Some("collab_spawn"));
        assert!(metadata.is_subagent);
        assert!(!metadata.malformed);
        assert_ne!(metadata.installation_id.as_deref(), Some("install-secret"));
        assert_eq!(
            metadata.source_installation_id.as_deref(),
            Some("install-secret")
        );
        assert!(metadata.redacted_fields.iter().any(|v| v == "prompt"));
        assert_eq!(
            metadata.source_workspace_paths,
            vec!["/Users/kkl/Documents/automode-proxy".to_string()]
        );
        let encoded = serde_json::to_string(&metadata).unwrap();
        assert!(encoded.contains(r#""agentName":"/root/worker""#));
        assert!(!encoded.contains("do-not-store"));
        assert!(encoded.contains("sourceInstallationID"));

        let malformed =
            CodexMetadata::from_request(&[("x-codex-turn-metadata".into(), "{".into())], None)
                .unwrap();
        assert!(malformed.malformed);
        let oversized = "x".repeat(CODEX_METADATA_MAX_JSON_BYTES + 1);
        let oversized =
            CodexMetadata::from_request(&[("x-codex-turn-metadata".into(), oversized)], None)
                .unwrap();
        assert!(!oversized.malformed);
        assert!(oversized.truncated);

        let long_agent_name = format!("/root/{}", "worker_".repeat(60));
        let bounded = CodexMetadata::from_request(
            &[],
            Some(&serde_json::json!({
                "client_metadata": {"agent_name": long_agent_name}
            })),
        )
        .unwrap();
        assert_eq!(bounded.agent_name.as_deref().unwrap().len(), 256);
        assert!(bounded.truncated);
    }

    #[test]
    fn codex_context_fields_preserve_types_precedence_and_bounds() {
        let canonical = serde_json::json!({
            "window_number": 0,
            "context_window_id": "context-body",
            "forked_from_ordinal_exclusive": 42,
            "turn_trigger": "user_input",
            "history_ingest_requested": false
        });
        let headers = vec![(
            "x-codex-turn-metadata".into(),
            serde_json::json!({
                "window_number": 3, "context_window_id": "context-header",
                "forked_from_ordinal_exclusive": 9, "turn_trigger": "automation",
                "history_ingest_requested": true
            })
            .to_string(),
        )];
        let body = serde_json::json!({"client_metadata": {
            "x-codex-turn-metadata": canonical.to_string()
        }});
        let metadata = CodexMetadata::from_request(&headers, Some(&body)).unwrap();
        let wire = serde_json::to_value(&metadata).unwrap();
        assert_eq!(wire["windowNumber"], 0);
        assert_eq!(wire["contextWindowID"], "context-body");
        assert_eq!(wire["forkedFromOrdinalExclusive"], 42);
        assert_eq!(wire["turnTrigger"], "user_input");
        assert_eq!(wire["historyIngestRequested"], false);
        assert_eq!(metadata.conflicts.len(), 5);
        assert!(metadata.extras.is_empty());
        assert!(!metadata.malformed);
        assert_eq!(
            serde_json::from_value::<CodexMetadata>(wire).unwrap(),
            metadata
        );

        let invalid = serde_json::json!({"client_metadata": {
            "x-codex-turn-metadata": serde_json::json!({
                "window_number": -1, "forked_from_ordinal_exclusive": 1.5,
                "history_ingest_requested": "false", "context_window_id": "x".repeat(200)
            }).to_string()
        }});
        let metadata = CodexMetadata::from_request(&[], Some(&invalid)).unwrap();
        assert!(metadata.malformed && metadata.truncated);
        assert_eq!(metadata.window_number, None);
        assert_eq!(metadata.forked_from_ordinal_exclusive, None);
        assert_eq!(metadata.history_ingest_requested, None);
        assert_eq!(
            metadata.context_window_id.as_ref().unwrap().len(),
            CODEX_METADATA_MAX_ID_BYTES
        );
    }

    #[test]
    fn codex_guardian_header_is_internal_without_fabricating_project_or_thread_source() {
        let headers = vec![("x-openai-subagent".into(), "guardian".into())];
        let mut metadata = CodexMetadata::from_request(&headers, None).unwrap();
        assert!(!metadata.is_subagent);
        assert_eq!(metadata.thread_source, None);
        assert_eq!(
            codex_thread_class(Some(&metadata)),
            CodexThreadClass::GuardianReview
        );
        assert_eq!(
            codex_attribution_scope(Some(&metadata), None),
            CodexAttributionScope::InternalFeature
        );
        metadata
            .workspaces
            .insert(".../project".into(), CodexWorkspaceMetadata::default());
        assert_eq!(
            codex_attribution_scope(Some(&metadata), None),
            CodexAttributionScope::Project
        );
        metadata.thread_source = Some("user".into());
        assert_eq!(codex_thread_class(Some(&metadata)), CodexThreadClass::User);
        metadata.thread_source = None;
        metadata.subagent_header = Some("unknown_feature".into());
        assert_eq!(
            codex_thread_class(Some(&metadata)),
            CodexThreadClass::Unknown
        );
    }

    #[test]
    fn codex_thread_class_and_attribution_scope_are_independent() {
        let ambient = CodexMetadata {
            thread_source: Some("ambient_suggestion_safety".into()),
            ..Default::default()
        };
        assert_eq!(
            codex_thread_class(Some(&ambient)),
            CodexThreadClass::Ambient
        );
        assert_eq!(
            codex_attribution_scope(Some(&ambient), None),
            CodexAttributionScope::InternalFeature
        );

        let mut attached = ambient.clone();
        attached
            .workspaces
            .insert("/workspace/demo".into(), CodexWorkspaceMetadata::default());
        assert_eq!(
            codex_attribution_scope(Some(&attached), None),
            CodexAttributionScope::Project
        );
        assert_eq!(
            codex_thread_class(Some(&attached)),
            CodexThreadClass::Ambient
        );

        let feature = CodexMetadata {
            thread_source: Some("custom_feature".into()),
            ..Default::default()
        };
        assert_eq!(
            codex_thread_class(Some(&feature)),
            CodexThreadClass::Feature
        );
        assert_eq!(
            codex_attribution_scope(Some(&feature), None),
            CodexAttributionScope::Unknown
        );
        let title = CodexMetadata {
            thread_source: Some("thread_title".into()),
            ..Default::default()
        };
        assert_eq!(codex_thread_class(Some(&title)), CodexThreadClass::Title);
    }

    #[test]
    fn runtime_event_derives_client_variant_and_agent_role() {
        let event = RuntimeEvent {
            session_source: None,
            hook_event: None,
            cache_read: None,
            client_kind: Some(ClientKind::Codex),
            codex_metadata: Some(CodexMetadata {
                originator: Some("codex-tui".into()),
                subagent_kind: Some("thread_spawn".into()),
                ..Default::default()
            }),
            ..event("derived", KIND_CLIENT, 0.0)
        };
        assert_eq!(event.derived_client_variant(), "tui");
        assert_eq!(event.derived_agent_role(), "subagent");
    }

    #[test]
    fn runtime_event_derives_current_codex_originator_variants() {
        for (originator, expected) in [
            ("codex_work_desktop", "work_desktop"),
            ("codex_work_web", "work_web"),
            ("codex_work_mobile", "work_mobile"),
            ("codex_work_cca", "work_cca"),
            ("chatgpt_cca", "chatgpt_cca"),
            ("codex_desktop", "desktop"),
            ("codex_atlas", "chatgpt_atlas"),
            ("codex_chatgpt_desktop", "chatgpt_desktop"),
            ("codex_chatgpt_android_remote", "chatgpt_android_remote"),
            ("codex_chatgpt_ios_remote", "chatgpt_ios_remote"),
            ("codex_app_server_daemon", "app_server"),
            ("codex-app-server", "app_server"),
            ("codex-app-server-sdk", "app_server_sdk"),
            ("codex_mcp_server", "mcp_server"),
            ("codex_exec", "exec"),
            ("codex-cli", "cli"),
            ("codex_sdk_ts", "sdk"),
            ("codex_tui", "tui"),
            ("codex_cli", "cli"),
            ("codex-backend", "backend"),
            ("Codex Something Else", "cli"),
            ("codex_vscode", "vscode"),
            ("codex_cli_rs", "cli"),
            ("codex-tui", "tui"),
            ("Codex Desktop/1.2", "desktop"),
        ] {
            let event = RuntimeEvent {
                client_kind: Some(ClientKind::Codex),
                codex_metadata: Some(CodexMetadata {
                    originator: Some(originator.into()),
                    ..Default::default()
                }),
                ..event(originator, KIND_CLIENT, 0.0)
            };
            assert_eq!(
                event.derived_client_variant(),
                expected,
                "originator {originator}"
            );
        }
        let ambiguous = RuntimeEvent {
            client_kind: Some(ClientKind::Codex),
            codex_metadata: Some(CodexMetadata {
                originator: Some("codex_work_web_extra".into()),
                ..Default::default()
            }),
            ..event("ambiguous", KIND_CLIENT, 0.0)
        };
        assert_eq!(ambiguous.derived_client_variant(), "cli");
    }

    #[test]
    fn codex_fork_does_not_invent_parent_relationship() {
        let metadata = CodexMetadata::from_request(
            &[("x-openai-subagent".into(), "collab_spawn".into()), ("x-codex-window-id".into(), "thread-child:7".into())],
            Some(&serde_json::json!({"client_metadata":{"x-codex-turn-metadata":r#"{"forked_from_thread_id":"thread-parent"}"#}})),
        ).unwrap();
        assert!(metadata.parent_thread_id.is_none());
        assert_eq!(
            metadata.forked_from_thread_id.as_deref(),
            Some("thread-parent")
        );
        let legacy = RuntimeSnapshot::from_json(r#"{"recentEvents":[{"durationMS":1,"failover":false,"id":"old","kind":"client","statusCode":200,"timestamp":1.0}]}"#).unwrap();
        assert!(legacy.recent_events[0].codex_metadata.is_none());
        assert!(!legacy.to_json_pretty().unwrap().contains("codexMetadata"));
    }
}
