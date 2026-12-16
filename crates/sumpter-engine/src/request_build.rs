//! 出站请求构造:header 过滤/强制注入、anthropic body 改写(model/thinking/effort)、
//! 桥接 body 与路径。纯函数,对齐 Swift `makeOutboundRequest`(docs/architecture.md §3-4)。

use bytes::Bytes;
use serde_json::{Value, json};
use sumpter_core::bridge;
use sumpter_core::bridge_gemini;
use sumpter_core::config::{
    ContextMode, EndpointProtocolMode, ProviderProtocol, ThinkingMode, UserAgentMode,
    UserAgentSettings,
};
use sumpter_core::model_name::{self, ReasoningEffort};
use sumpter_core::routing::{PlannedEndpoint, RequestPurpose, RoutingRequest};

use crate::outbound::OutboundRequest;

/// Claude Code 指纹 UA:入站 UA 透传优先,仅在客户端未带 UA 时作回落
/// (无 UA 探针打 DashScope 会 405,回落保住指纹放行面)。
pub const CLAUDE_CODE_USER_AGENT: &str = "claude-cli/2.1.220 (external, cli)";
/// Codex-compatible identity required by several Responses upstream gateways.
pub const CODEX_USER_AGENT: &str = "codex_cli_rs/0.5.0";
/// Antigravity CLI 1.5.29, Gemini API key 模式实际发送的 SDK UA。
pub const GEMINI_USER_AGENT: &str = "google-genai-sdk/1.82.0 gl-go/go1.28-20261207-RC00 cl/1038649476 +747bcf6f41 X:fieldtrack,boringcrypto,nogolistexportnewformat,noruntimecgopurego";
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Codex Desktop's private Live/Quicksilver bootstrap model.  It is distinct
/// from the ordinary text model selected by the same client session.
pub const DEFAULT_CODEX_LIVE_MODEL: &str = "gpt-live-1-codex";
/// Standard OpenAI Realtime's default stateful voice model.  Keep it separate
/// from Codex Live so a missing query/session model cannot inherit a text
/// mapping or the private quicksilver model.
pub const DEFAULT_REALTIME_MODEL: &str = "gpt-realtime";
const IDENTITY_ACCEPT_ENCODING: &str = "identity";

pub fn default_user_agent(protocol: ProviderProtocol) -> &'static str {
    match protocol {
        ProviderProtocol::Gemini => GEMINI_USER_AGENT,
        ProviderProtocol::OpenAI | ProviderProtocol::OpenAIResponses => CODEX_USER_AGENT,
        ProviderProtocol::Anthropic => CLAUDE_CODE_USER_AGENT,
    }
}

/// Fixed protocols probe with their own identity. Auto probes distinct
/// protocol identities at each path, under the caller's existing deadline.
pub fn probe_user_agents(
    protocol_mode: EndpointProtocolMode,
    settings: &UserAgentSettings,
) -> Vec<String> {
    let protocols = protocol_mode.fixed_protocol().map_or_else(
        || {
            vec![
                ProviderProtocol::Anthropic,
                ProviderProtocol::OpenAI,
                ProviderProtocol::OpenAIResponses,
                ProviderProtocol::Gemini,
            ]
        },
        |protocol| vec![protocol],
    );
    let mut agents = Vec::new();
    for protocol in protocols {
        let mut headers = Vec::new();
        apply_user_agent(&mut headers, settings, protocol, true);
        for (_, value) in headers {
            if !agents.contains(&value) {
                agents.push(value);
            }
        }
    }
    agents
}

/// 模型目录必须显式区分协议身份，否则 CPA 会把 Gemini ID 改写成 Claude 别名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCatalogProbe {
    pub protocol: ProviderProtocol,
    pub user_agent: String,
}

pub fn model_catalog_probes(
    mode: EndpointProtocolMode,
    settings: &UserAgentSettings,
) -> Vec<ModelCatalogProbe> {
    let protocols = match mode.fixed_protocol() {
        Some(ProviderProtocol::Anthropic) => {
            vec![ProviderProtocol::Anthropic, ProviderProtocol::OpenAI]
        }
        Some(protocol) => vec![protocol],
        None => vec![
            ProviderProtocol::OpenAI,
            ProviderProtocol::Anthropic,
            ProviderProtocol::Gemini,
        ],
    };
    protocols
        .into_iter()
        .map(|protocol| {
            let configured = settings.rule(protocol).value.trim();
            let user_agent = if !configured.is_empty() {
                configured.to_string()
            } else if protocol == ProviderProtocol::Anthropic {
                CLAUDE_CODE_USER_AGENT.to_string()
            } else if protocol == ProviderProtocol::Gemini {
                GEMINI_USER_AGENT.to_string()
            } else {
                CODEX_USER_AGENT.to_string()
            };
            ModelCatalogProbe {
                protocol,
                user_agent,
            }
        })
        .collect()
}

pub fn model_catalog_probe_headers(probe: &ModelCatalogProbe) -> Vec<(&'static str, String)> {
    let mut headers = provider_probe_headers_with_user_agent("", &probe.user_agent);
    if probe.protocol != ProviderProtocol::Anthropic {
        headers.retain(|(name, _)| *name != "anthropic-version");
    }
    headers
}

/// Authentication headers forced by the real data plane and reused by
/// daemon-originated Provider probes.
pub fn provider_auth_headers(api_key: &str) -> Vec<(&'static str, String)> {
    let key = api_key.trim();
    if key.is_empty() {
        Vec::new()
    } else if key.starts_with("ek_") {
        // Realtime client secrets are bearer credentials, not provider API
        // keys.  Sending the same short-lived token in both Authorization and
        // x-api-key can make upstream gateways treat the request as having
        // conflicting credentials.
        vec![("authorization", format!("Bearer {key}"))]
    } else {
        vec![
            ("authorization", format!("Bearer {key}")),
            ("x-api-key", key.into()),
        ]
    }
}

/// Common fingerprint/authentication headers for a daemon-originated
/// Provider probe.  The first attempt must match the data plane's forced
/// identity surface; compatibility retries can replace only the auth set.
pub fn provider_probe_headers_with_user_agent(
    api_key: &str,
    user_agent: &str,
) -> Vec<(&'static str, String)> {
    let mut headers = vec![
        ("accept", "application/json".into()),
        ("accept-encoding", IDENTITY_ACCEPT_ENCODING.into()),
        ("connection", "close".into()),
        ("anthropic-version", ANTHROPIC_VERSION.into()),
        ("user-agent", user_agent.to_string()),
    ];
    headers.extend(provider_auth_headers(api_key));
    headers
}

pub fn provider_probe_headers(api_key: &str) -> Vec<(&'static str, String)> {
    provider_probe_headers_with_user_agent(api_key, CLAUDE_CODE_USER_AGENT)
}

/// Anthropic capability headers. Client-declared beta tokens are merged on top.
const ANTHROPIC_BETA_BASE: &str = "claude-code-20250219,interleaved-thinking-2025-05-14,mid-conversation-system-2026-04-07,fallback-credit-2026-06-01";
const ANTHROPIC_BETA_EFFORT: &str = "effort-2025-11-24";
const ANTHROPIC_DANGEROUS_DIRECT_BROWSER_ACCESS: &str = "true";
const ANTHROPIC_APP: &str = "cli";
/// 入站 header 黑名单(不透传;其余如 anthropic-version 原样透传)。
///
/// `x-sumpter-*` 是客户端声明项目归因用的入站专用 header(见 `ClientDeclaredMetadata`):
/// 代理读完就必须剥掉,否则项目名与本机工作区路径会跟着请求外泄给上游中转站。
const HEADER_BLOCKLIST: [&str; 24] = [
    "host",
    "x-sumpter-client",
    "x-sumpter-attribution-encoding",
    "x-sumpter-project",
    "x-sumpter-workspace",
    "x-sumpter-git-remote",
    "x-sumpter-user",
    "x-sumpter-session-id",
    "x-sumpter-agent-role",
    "x-sumpter-agent-name",
    "authorization",
    "x-api-key",
    "x-goog-api-key",
    "content-length",
    "content-type",
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "accept-encoding",
];

/// 入站凭据与私有归因不能跨越 HTTP 或 WebSocket 的上游边界。
pub fn is_private_inbound_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with("x-sumpter-")
        || matches!(
            name.as_str(),
            "authorization" | "x-api-key" | "x-goog-api-key"
        )
}

pub struct OutboundBuild {
    pub request: OutboundRequest,
    /// 本次请求解析出的 effort 后缀(记账/调试用)。
    pub effort: Option<ReasoningEffort>,
}

/// Native OpenAI/ChatGPT requests that bypass the Anthropic bridge while still
/// using the common pool, sticky-session, failover and event pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassthroughKind {
    /// Arbitrary protocol/resource request.  The engine must not classify or
    /// reshape its payload; this marker only keeps runtime accounting useful.
    Raw,
    Chat,
    Completions,
    Responses,
    ResponsesCompact,
    ImagesGenerations,
    ImagesEdits,
    AlphaSearch,
    ClaudeCountTokens,
    /// OpenAI resource APIs (Files/Videos) and Realtime HTTP bootstrap. These
    /// keep the full inbound path because resource IDs are part of the URL.
    Files,
    Videos,
    Realtime,
    /// OpenAI model discovery. The response is owned by the upstream Provider;
    /// Sumpter only routes and relays it.
    Models,
    /// Gemini Developer API 辅助操作(countTokens / embedContent 等)。没有会话
    /// 语义,不参与协议转换。
    GeminiGenerate,
    /// Gemini project-scoped APIs (models/files/cache/batches/interactions).
    GeminiResource,
    /// Gemini Developer API 会话操作(generateContent / streamGenerateContent):
    /// 有转换面,可以落到别的协议入口。
    GeminiSession,
}

/// CPA's Codex Live handler authenticates the downstream request with the
/// configured API key and then selects a Codex OAuth account itself. Keep the
/// Live hop identical to a direct CPA call: a single Bearer credential is
/// sufficient and avoids presenting the same key through two auth schemes to
/// gateways that treat `x-api-key` as a separate credential.
///
/// 鉴权方式按**目标协议**决定,不按入站 kind:入站是 OpenAI 方言、目标是 Gemini
/// 入口时,必须发 Gemini 凭据(`x-goog-api-key`),否则上游只会回 401。
pub(crate) fn auth_headers_for_target(
    api_key: &str,
    protocol: ProviderProtocol,
    kind: Option<PassthroughKind>,
) -> Vec<(&'static str, String)> {
    if protocol == ProviderProtocol::Gemini {
        let key = api_key.trim();
        if key.is_empty() {
            Vec::new()
        } else if key
            .as_bytes()
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"bearer "))
        {
            let token = key[7..].trim();
            if token.is_empty() {
                Vec::new()
            } else {
                vec![("authorization", format!("Bearer {token}"))]
            }
        } else {
            vec![("x-goog-api-key", key.into())]
        }
    } else if kind == Some(PassthroughKind::Realtime)
        || matches!(
            protocol,
            ProviderProtocol::OpenAI | ProviderProtocol::OpenAIResponses
        )
    {
        let key = api_key.trim();
        if key.is_empty() {
            Vec::new()
        } else {
            vec![("authorization", format!("Bearer {key}"))]
        }
    } else {
        provider_auth_headers(api_key)
    }
}

impl PassthroughKind {
    /// 有标准 OpenAI 路径的操作；`None` 表示按入站路径原样转发的资源面。
    fn canonical_suffix(self) -> Option<&'static str> {
        match self {
            Self::Chat => Some("/chat/completions"),
            Self::Completions => Some("/completions"),
            Self::Responses => Some("/responses"),
            Self::ResponsesCompact => Some("/responses/compact"),
            Self::ImagesGenerations => Some("/images/generations"),
            Self::ImagesEdits => Some("/images/edits"),
            Self::AlphaSearch => Some("/alpha/search"),
            Self::ClaudeCountTokens => Some("/messages/count_tokens"),
            Self::Raw
            | Self::Files
            | Self::Videos
            | Self::Realtime
            | Self::Models
            | Self::GeminiGenerate
            | Self::GeminiResource
            | Self::GeminiSession => None,
        }
    }

    pub fn token(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Chat => "chat",
            Self::Completions => "completions",
            Self::Responses => "responses",
            Self::ResponsesCompact => "responses-compact",
            Self::ImagesGenerations => "images-generations",
            Self::ImagesEdits => "images-edits",
            Self::AlphaSearch => "alpha-search",
            Self::ClaudeCountTokens => "claude-count-tokens",
            Self::Files => "files",
            Self::Videos => "videos",
            Self::Realtime => "realtime",
            Self::Models => "models",
            Self::GeminiGenerate => "gemini-generate",
            Self::GeminiResource => "gemini-resource",
            Self::GeminiSession => "gemini-session",
        }
    }
}

#[derive(Clone)]
pub struct PassthroughRequest<'a> {
    pub kind: PassthroughKind,
    pub body: Bytes,
    pub content_type: Option<&'a str>,
    pub stream: bool,
}
/// 是否为本次请求启用上游服务端检索。
///
/// - WebSearch 分流在三种目标协议下都自动启用；
/// - Grok 家族的 WebFetch 仅在 Responses 目标协议下由路由规则放行；
/// - 普通主对话绝不因模型名前缀自动联网。
pub fn server_retrieval_enabled(
    endpoint: &PlannedEndpoint,
    request: &RoutingRequest,
    purpose: RequestPurpose,
) -> bool {
    let is_grok = model_name::is_grok(&endpoint.routed_model);
    match purpose {
        RequestPurpose::WebSearch => true,
        RequestPurpose::WebFetch => is_grok && request_contains_url(request),
        _ => false,
    }
}

fn request_contains_url(request: &RoutingRequest) -> bool {
    request.messages.iter().any(|message| {
        let text = message.content.to_string();
        text.contains("https://") || text.contains("http://")
    })
}

/// 构造出站请求。`inbound_headers` 为原始入站 header(任意大小写),
/// `inbound_path_and_query` 为入站路径+query。
/// `purpose` + 路由后的逻辑模型共同决定服务端检索适配。WebSearch 的能力由
/// 严格用途指纹和最终 TargetFormat 决定，不再依赖 Provider 额外能力开关。
#[allow(clippy::too_many_arguments)]
pub fn build_outbound(
    endpoint: &PlannedEndpoint,
    request: &RoutingRequest,
    inbound_headers: &[(String, String)],
    inbound_method: &str,
    inbound_path_and_query: &str,
    api_key: &str,
    purpose: RequestPurpose,
    // Data-plane passthrough: keep the client's original bytes and path. The
    // active Raw mode only changes an existing model field when its mapping
    // names a different upstream model.
    passthrough: Option<PassthroughRequest<'_>>,
    // 本会话上一轮真实收到的 Gemini assistant parts(含签名);只在目标是 Gemini
    // 时用得上。
    gemini_replay: Option<&bridge_gemini::GeminiReplay>,
) -> Result<OutboundBuild, bridge::TranslationError> {
    build_outbound_with_json(
        endpoint,
        request,
        inbound_headers,
        inbound_method,
        inbound_path_and_query,
        api_key,
        purpose,
        passthrough,
        gemini_replay,
        None,
    )
}

/// The engine already parsed conversation JSON. Borrow it for model checks
/// and only clone/encode when an actual rewrite is required.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_outbound_with_json(
    endpoint: &PlannedEndpoint,
    request: &RoutingRequest,
    inbound_headers: &[(String, String)],
    inbound_method: &str,
    inbound_path_and_query: &str,
    api_key: &str,
    purpose: RequestPurpose,
    passthrough: Option<PassthroughRequest<'_>>,
    gemini_replay: Option<&bridge_gemini::GeminiReplay>,
    parsed_json: Option<&Value>,
) -> Result<OutboundBuild, bridge::TranslationError> {
    build_outbound_with_history_and_json(
        endpoint,
        request,
        inbound_headers,
        inbound_method,
        inbound_path_and_query,
        api_key,
        purpose,
        passthrough,
        gemini_replay.map(std::slice::from_ref).unwrap_or(&[]),
        false,
        parsed_json,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_outbound_with_history_and_json(
    endpoint: &PlannedEndpoint,
    request: &RoutingRequest,
    inbound_headers: &[(String, String)],
    inbound_method: &str,
    inbound_path_and_query: &str,
    api_key: &str,
    purpose: RequestPurpose,
    passthrough: Option<PassthroughRequest<'_>>,
    gemini_replay: &[bridge_gemini::GeminiReplay],
    legacy_gemini: bool,
    parsed_json: Option<&Value>,
) -> Result<OutboundBuild, bridge::TranslationError> {
    let true_raw_passthrough = passthrough
        .as_ref()
        .is_some_and(|request| request.kind == PassthroughKind::Raw);
    let raw_passthrough = passthrough.as_ref().is_some_and(|request| {
        matches!(
            request.kind,
            PassthroughKind::Raw
                | PassthroughKind::GeminiGenerate
                | PassthroughKind::GeminiSession
                | PassthroughKind::GeminiResource
        )
    });
    // 优先级:入口/规则注入的 effort → 模型名后缀。请求体的 `output_config.effort`
    // 刻意**不**并进这里:下面的 Anthropic 原生正文改写用同一个 `effort` 决定是否
    // 强制 `thinking: adaptive`,把客户端请求里的 effort 混进来会覆盖入口配置的
    // `thinking: passthrough/disabled`。翻译面(Chat/Responses)由
    // `bridge::make_*_body` 自己按 override → 后缀 → 请求体的顺序取 effort。
    let effort = endpoint
        .effort_override
        .or_else(|| model_name::reasoning_effort(&request.model));
    let server_retrieval = server_retrieval_enabled(endpoint, request, purpose);
    let protocol = endpoint.protocol;
    let safe_inbound_headers = crate::http_headers::without_admin_cookie(inbound_headers);
    let inbound_headers = safe_inbound_headers.as_slice();
    // 1. 构造出站 HTTP 头：Raw 路径直接从已清理 Cookie 的 header 对按原始顺序保留
    //    媒体协商头；非 Raw 路径去重并强制覆盖 accept-encoding/content-type。
    let connection_fields = crate::http_headers::connection_fields(inbound_headers);
    let mut headers: Vec<(String, String)> = Vec::new();
    let target_auth = auth_headers_for_target(
        api_key,
        protocol,
        passthrough.as_ref().map(|request| request.kind),
    );
    if raw_passthrough {
        for (name, value) in inbound_headers {
            let lower = name.to_ascii_lowercase();
            if connection_fields.contains(&lower)
                || is_private_inbound_header(&lower)
                || crate::http_headers::is_hop_by_hop(&lower)
                || crate::http_headers::is_proxy_or_browser_privacy_header(&lower)
                || (HEADER_BLOCKLIST.contains(&lower.as_str())
                    && !matches!(lower.as_str(), "content-type" | "accept-encoding"))
                || (!true_raw_passthrough
                    && crate::http_headers::is_foreign_protocol_header(&lower, protocol, false))
            {
                continue;
            }
            headers.push((lower, value.clone()));
        }
        for (name, value) in target_auth {
            headers.push((name.to_string(), value));
        }
    } else {
        let inbound_path_only = inbound_path_and_query
            .split_once('?')
            .map_or(inbound_path_and_query, |(path, _)| path);
        let is_bridged = passthrough.is_none()
            && (protocol != ProviderProtocol::Anthropic
                || !matches!(inbound_path_only, "/v1/messages" | "/messages"));
        for (name, value) in inbound_headers {
            let lower = name.to_ascii_lowercase();
            if connection_fields.contains(&lower)
                || is_private_inbound_header(&lower)
                || crate::http_headers::is_hop_by_hop(&lower)
                || crate::http_headers::is_proxy_or_browser_privacy_header(&lower)
                || HEADER_BLOCKLIST.contains(&lower.as_str())
                || crate::http_headers::is_foreign_protocol_header(&lower, protocol, is_bridged)
            {
                continue;
            }
            if lower == "anthropic-beta" {
                merge_comma_header(&mut headers, &lower, value);
            } else {
                set_header(&mut headers, &lower, value);
            }
        }

        // 2. 强制写入(先删同名再写,严防双份 —— DashScope 对重复 MIME 直接 500)。
        //    空 key = 无鉴权上游:不发任何鉴权头(入站的 authorization/x-api-key 已被黑名单剥除)。
        for (name, value) in target_auth {
            set_header(&mut headers, name, &value);
        }
        set_header(&mut headers, "accept-encoding", IDENTITY_ACCEPT_ENCODING);
        set_header(&mut headers, "content-type", "application/json");
    }

    apply_user_agent(
        &mut headers,
        &endpoint.user_agent,
        protocol,
        !true_raw_passthrough,
    );

    let base_path = base_path_of(&endpoint.base_url);

    // 透传:出站即客户端方言,零转换(工具/reasoning 原生保真)。
    if let Some(passthrough) = passthrough {
        let inbound_accept = headers
            .iter()
            .rev()
            .find(|(name, _)| name.eq_ignore_ascii_case("accept"))
            .map(|(_, value)| value.clone());
        let is_resource_content = matches!(
            passthrough.kind,
            PassthroughKind::Files | PassthroughKind::Videos
        ) && inbound_path_and_query
            .split_once('?')
            .map_or(inbound_path_and_query, |(path, _)| path)
            .to_ascii_lowercase()
            .ends_with("/content");
        if raw_passthrough {
            // A raw relay keeps negotiation headers exactly as supplied by
            // the caller.  Synthetic JSON/SSE defaults are protocol logic,
            // not proxy behavior.
        } else {
            set_header(
                &mut headers,
                "accept",
                if is_resource_content {
                    // Content downloads are binary (or provider-selected media).
                    // Do not advertise JSON merely because the request is a
                    // non-streaming passthrough; callers may provide a narrower
                    // Accept value and otherwise */* is the interoperable default.
                    inbound_accept.as_deref().unwrap_or("*/*")
                } else if passthrough.kind == PassthroughKind::Realtime
                    || passthrough.kind == PassthroughKind::Models
                {
                    // Realtime HTTP bootstrap may return SDP rather than JSON;
                    // preserve the caller's preference and otherwise negotiate
                    // either media or JSON with the provider.
                    inbound_accept.as_deref().unwrap_or("*/*")
                } else if passthrough.stream {
                    "text/event-stream"
                } else {
                    "application/json"
                },
            );
        }
        if passthrough.kind == PassthroughKind::ClaudeCountTokens {
            set_default_header(&mut headers, "anthropic-version", ANTHROPIC_VERSION);
            let client_beta = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("anthropic-beta"))
                .map(|(_, value)| value.clone());
            let beta = beta_header(client_beta.as_deref(), endpoint.context, effort);
            if beta.is_empty() {
                headers.retain(|(name, _)| !name.eq_ignore_ascii_case("anthropic-beta"));
            } else {
                set_header(&mut headers, "anthropic-beta", &beta);
            }
        }
        if matches!(
            passthrough.kind,
            PassthroughKind::GeminiGenerate | PassthroughKind::GeminiSession
        ) && (!passthrough.body.is_empty() || passthrough.content_type.is_some())
        {
            set_default_header(
                &mut headers,
                "content-type",
                passthrough.content_type.unwrap_or("application/json"),
            );
        } else if !raw_passthrough
            && (!passthrough.body.is_empty() || passthrough.content_type.is_some())
        {
            set_header(
                &mut headers,
                "content-type",
                passthrough.content_type.unwrap_or("application/json"),
            );
        } else if !raw_passthrough {
            headers.retain(|(name, _)| !name.eq_ignore_ascii_case("content-type"));
        }
        if passthrough.kind == PassthroughKind::AlphaSearch && !raw_passthrough {
            set_header(&mut headers, "originator", "codex_cli_rs");
        }
        let passthrough_body =
            if passthrough.kind == PassthroughKind::AlphaSearch && !raw_passthrough {
                sanitize_alpha_search_body(&passthrough.body)
            } else {
                passthrough.body.clone()
            };
        let interaction = passthrough.kind == PassthroughKind::GeminiSession
            && inbound_path_and_query
                .split('?')
                .next()
                .is_some_and(|p| p.ends_with("/interactions"));
        let path_and_query = if passthrough.kind == PassthroughKind::Realtime {
            rewrite_realtime_model_query(
                &realtime_resource_path(&base_path, inbound_path_and_query),
                &request.model,
                &endpoint.upstream_model,
            )
        } else if interaction || passthrough.kind == PassthroughKind::GeminiResource {
            gemini_resource_path(&base_path, inbound_path_and_query)
        } else if matches!(
            passthrough.kind,
            PassthroughKind::GeminiGenerate | PassthroughKind::GeminiSession
        ) {
            gemini_resource_path(
                &base_path,
                &rewrite_gemini_model_path(
                    inbound_path_and_query,
                    &request.model,
                    &endpoint.upstream_model,
                ),
            )
        } else if let Some(suffix) = passthrough.kind.canonical_suffix() {
            // 会话/资源别名（`/backend-api/codex/...`、无 `/v1` 前缀）规范化到
            // Provider 的标准路径，但入站 query（如 `api-version`）必须原样保留。
            let query = inbound_path_and_query
                .split_once('?')
                .map(|(_, query)| query)
                .filter(|query| !query.is_empty());
            let path = openai_suffix_path(&base_path, suffix);
            match query {
                Some(query) => format!("{path}?{query}"),
                None => path,
            }
        } else {
            openai_resource_path(&base_path, inbound_path_and_query)
        };
        apply_endpoint_custom_headers(&mut headers, &endpoint.custom_headers);
        return Ok(OutboundBuild {
            request: OutboundRequest {
                method: inbound_method.to_string(),
                base_url: endpoint.base_url.clone(),
                proxy_url: endpoint.proxy_url.clone(),
                resolve_ip: endpoint.resolve_ip.clone(),
                path_and_query,
                headers,
                // JSON bodies can safely follow feature-rule model rewrites. Multipart
                // uploads stay byte-for-byte intact so boundaries and binary images are
                // never reconstructed by the proxy.
                body: if interaction
                    || matches!(
                        passthrough.kind,
                        PassthroughKind::GeminiResource | PassthroughKind::GeminiGenerate
                    ) {
                    rewrite_gemini_body_models(
                        &passthrough_body,
                        &request.model,
                        &endpoint.upstream_model,
                    )
                } else {
                    rewrite_passthrough_model(
                        &passthrough_body,
                        &endpoint.upstream_model,
                        passthrough.content_type,
                        passthrough.kind,
                        endpoint.effort_override.or_else(|| {
                            parsed_json
                                .and_then(|body| body["model"].as_str())
                                .and_then(model_name::reasoning_effort)
                        }),
                        parsed_json.filter(|_| passthrough.kind != PassthroughKind::AlphaSearch),
                    )
                },
                keep_alive: endpoint.keep_alive,
            },
            effort,
        });
    }

    let tier = translation_controls(endpoint, request, parsed_json)?;
    let encode = |mut body: Value| -> Result<Bytes, bridge::TranslationError> {
        if let Some(tier) = tier {
            body["service_tier"] = json!(tier);
        }
        crate::ingress::to_vec(&body).map(Bytes::from).map_err(|_| {
            bridge::TranslationError::InvalidInput("cannot encode translated body".into())
        })
    };
    let (path, body) = match protocol {
        ProviderProtocol::Anthropic => {
            set_default_header(&mut headers, "anthropic-version", ANTHROPIC_VERSION);
            set_default_header(
                &mut headers,
                "anthropic-dangerous-direct-browser-access",
                ANTHROPIC_DANGEROUS_DIRECT_BROWSER_ACCESS,
            );
            set_default_header(&mut headers, "x-app", ANTHROPIC_APP);
            // 客户端自己声明的 beta:重建头时以它为基底(见 beta_header)。
            let client_beta = headers
                .iter()
                .find(|(name, _)| name == "anthropic-beta")
                .map(|(_, value)| value.clone());
            let beta = beta_header(client_beta.as_deref(), endpoint.context, effort);
            if beta.is_empty() {
                headers.retain(|(name, _)| !name.eq_ignore_ascii_case("anthropic-beta"));
            } else {
                set_header(&mut headers, "anthropic-beta", &beta);
            }
            let messages_path = anthropic_messages_path(inbound_path_and_query);
            let messages_path = messages_path.to_string();
            let body = rewrite_anthropic_body(
                request,
                &endpoint.upstream_model,
                AnthropicBodyOptions {
                    routed_model: &endpoint.routed_model,
                    thinking: endpoint.thinking,
                    effort,
                    purpose,
                    server_retrieval,
                },
            );
            (
                openai_resource_path(&base_path, &messages_path),
                Bytes::from(body),
            )
        }
        ProviderProtocol::OpenAI => {
            set_header(&mut headers, "accept", "text/event-stream");
            (
                openai_suffix_path(&base_path, "/chat/completions"),
                encode(bridge::make_openai_chat_body(
                    request,
                    &endpoint.upstream_model,
                    effort,
                    server_retrieval,
                ))?,
            )
        }
        ProviderProtocol::OpenAIResponses => {
            set_header(&mut headers, "accept", "text/event-stream");
            let body = bridge::make_responses_body(
                request,
                &endpoint.upstream_model,
                effort,
                server_retrieval,
            );
            (openai_suffix_path(&base_path, "/responses"), encode(body)?)
        }
        ProviderProtocol::Gemini => {
            // 仅转换面选择 API。原生请求在上面按客户端指定的路径转发。
            set_header(&mut headers, "accept", "text/event-stream");
            let model = endpoint
                .upstream_model
                .strip_prefix("models/")
                .unwrap_or(&endpoint.upstream_model);
            let level = effort.or_else(|| bridge::output_config_effort(request));
            let body =
                bridge_gemini::try_make_gemini_body_with_history(request, level, gemini_replay)?;
            let (path, body) = if !legacy_gemini
                && let Some(interaction) = bridge_gemini::make_interaction(&body, model, level)
            {
                (
                    gemini_resource_path(&base_path, "/v1beta/interactions"),
                    interaction,
                )
            } else {
                (
                    gemini_resource_path(
                        &base_path,
                        &format!("/v1beta/models/{model}:streamGenerateContent?alt=sse"),
                    ),
                    body,
                )
            };
            (path, encode(body)?)
        }
    };

    apply_endpoint_custom_headers(&mut headers, &endpoint.custom_headers);
    Ok(OutboundBuild {
        request: OutboundRequest {
            method: inbound_method.to_string(),
            base_url: endpoint.base_url.clone(),
            proxy_url: endpoint.proxy_url.clone(),
            resolve_ip: endpoint.resolve_ip.clone(),
            path_and_query: path,
            headers,
            body,
            keep_alive: endpoint.keep_alive,
        },
        effort,
    })
}

/// Only bridge controls with an equivalent wire meaning. Native requests are
/// opaque; an unknown service tier must never silently become standard speed.
pub(crate) fn translation_controls<'a>(
    endpoint: &PlannedEndpoint,
    request: &'a RoutingRequest,
    original: Option<&'a Value>,
) -> Result<Option<&'a str>, bridge::TranslationError> {
    use ProviderProtocol::{OpenAI, OpenAIResponses};
    if endpoint.source_format == endpoint.protocol {
        return Ok(None);
    }
    let raw = original.and_then(Value::as_object).unwrap_or(&request.raw);
    let level = endpoint
        .effort_override
        .or_else(|| model_name::reasoning_effort(&request.model))
        .or_else(|| bridge::output_config_effort(request));
    if matches!(
        level,
        Some(ReasoningEffort::Persistent | ReasoningEffort::Other(_))
    ) {
        return Err(bridge::TranslationError::UnsupportedField(
            "reasoning.effort".into(),
        ));
    }
    if let Some(value) = raw.get("service_tier").filter(|v| !v.is_null()) {
        if matches!(
            (endpoint.source_format, endpoint.protocol),
            (OpenAI, OpenAIResponses) | (OpenAIResponses, OpenAI)
        ) && let Some(tier @ ("priority" | "auto" | "default" | "flex")) = value.as_str()
        {
            return Ok(Some(tier));
        }
        return Err(bridge::TranslationError::UnsupportedField(
            "service_tier".into(),
        ));
    }
    Ok(None)
}

pub fn apply_user_agent(
    headers: &mut Vec<(String, String)>,
    settings: &UserAgentSettings,
    protocol: ProviderProtocol,
    fallback_when_missing: bool,
) {
    let rule = settings.rule(protocol);
    let value = rule.value.trim();
    let has_ua = headers
        .iter()
        .any(|(name, value)| name.eq_ignore_ascii_case("user-agent") && !value.trim().is_empty());
    // 所有协议统一默认透传入站 UA；仅显式 override 时强覆盖，客户端未带 UA 时按需回落。
    if rule.mode == UserAgentMode::Override {
        let fallback = default_user_agent(protocol);
        set_header(
            headers,
            "user-agent",
            if value.is_empty() { fallback } else { value },
        );
    } else if has_ua {
        // 折叠多行入站 User-Agent 为最后一条非空值，避免出站携带重复 UA 头。
        if let Some(last_ua) = headers
            .iter()
            .rev()
            .find(|(name, val)| name.eq_ignore_ascii_case("user-agent") && !val.trim().is_empty())
            .map(|(_, val)| val.clone())
        {
            set_header(headers, "user-agent", &last_ua);
        }
    } else {
        headers.retain(|(name, _)| !name.eq_ignore_ascii_case("user-agent"));
        if !value.is_empty() {
            set_header(headers, "user-agent", value);
        } else if fallback_when_missing {
            set_header(headers, "user-agent", default_user_agent(protocol));
        }
    }
}

/// Codex Alpha Search 的 prompt cache 字段属于 Responses 提交层，CPA 在转发
/// 独立搜索端点前会移除；保留其它未知字段，避免代理追着客户端版本枚举参数。
fn sanitize_alpha_search_body(raw: &Bytes) -> Bytes {
    let Ok(mut value) = serde_json::from_slice::<Value>(raw) else {
        return raw.clone();
    };
    let Some(object) = value.as_object_mut() else {
        return raw.clone();
    };
    let removed = object.remove("prompt_cache_key").is_some()
        | object.remove("prompt_cache_retention").is_some();
    if !removed {
        return raw.clone();
    }
    crate::ingress::to_vec(&value)
        .map(Bytes::from)
        .unwrap_or_else(|_| raw.clone())
}

/// 透传体只做必要的模型改写(其它字段——tools、reasoning、include、metadata
/// 等——一字不动)。Files 没有模型字段；Realtime client-secrets 把模型放在
/// `session.model`，两者都保持原有 JSON 结构。解析失败则原样发出，让上游自己
/// 拒绝，不在代理侧擅自造 body。
fn rewrite_passthrough_model(
    raw: &Bytes,
    upstream_model: &str,
    content_type: Option<&str>,
    kind: PassthroughKind,
    effort: Option<ReasoningEffort>,
    parsed_json: Option<&Value>,
) -> Bytes {
    let envelope_prefix = sumpter_core::thinking_compat::REASONING_ENVELOPE_PREFIX.as_bytes();
    let synthetic_prefix = sumpter_core::thinking_compat::SYNTHETIC_REASONING_ID_PREFIX.as_bytes();
    let may_sanitize_responses = matches!(
        kind,
        PassthroughKind::Responses | PassthroughKind::ResponsesCompact
    ) && match parsed_json {
        Some(value) => sumpter_core::thinking_compat::responses_input_needs_sanitization(value),
        None => {
            raw.windows(envelope_prefix.len())
                .any(|window| window == envelope_prefix)
                || raw
                    .windows(synthetic_prefix.len())
                    .any(|window| window == synthetic_prefix)
        }
    };
    if upstream_model.is_empty() && !may_sanitize_responses {
        return raw.clone();
    }
    // Without an explicit JSON media type the payload is opaque.  In
    // particular, a vendor may send JSON-looking bytes as a signed or
    // content-negotiated document; reparsing and reserializing it would break
    // the promised raw relay.  Callers that want model mapping must declare
    // application/json (parameters such as charset are accepted).
    let Some(content_type) = content_type else {
        return raw.clone();
    };
    if !content_type
        .trim()
        .to_ascii_lowercase()
        .starts_with("application/json")
    {
        return raw.clone();
    }
    if matches!(
        kind,
        PassthroughKind::Files
            | PassthroughKind::Videos
            | PassthroughKind::Models
            | PassthroughKind::GeminiGenerate
            | PassthroughKind::GeminiResource
            | PassthroughKind::GeminiSession
    ) {
        return raw.clone();
    }
    let original = match parsed_json {
        Some(value) => std::borrow::Cow::Borrowed(value),
        None => {
            let Ok(value) = serde_json::from_slice::<Value>(raw) else {
                return raw.clone();
            };
            std::borrow::Cow::Owned(value)
        }
    };
    let model = original.get("model").and_then(Value::as_str).or_else(|| {
        matches!(kind, PassthroughKind::Raw | PassthroughKind::Realtime)
            .then(|| original.pointer("/session/model").and_then(Value::as_str))
            .flatten()
    });
    let effort =
        effort.filter(|_| matches!(kind, PassthroughKind::Responses | PassthroughKind::Chat));
    if effort.is_none() && !may_sanitize_responses && model == Some(upstream_model) {
        return raw.clone();
    }
    let mut value = original.into_owned();
    let sanitized = if may_sanitize_responses {
        sumpter_core::thinking_compat::sanitize_responses_input_for_native_upstream(&mut value)
    } else {
        false
    };
    let Some(object) = value.as_object_mut() else {
        return raw.clone();
    };
    match kind {
        // Files requests have no model field; routing uses a configured
        // fallback but must not mutate the multipart/JSON resource payload.
        PassthroughKind::Raw => {
            if let Some(model) = object.get("model").and_then(Value::as_str) {
                if model != upstream_model {
                    object.insert("model".into(), json!(upstream_model));
                } else {
                    return raw.clone();
                }
            } else if let Some(session) = object.get_mut("session").and_then(Value::as_object_mut)
                && let Some(model) = session.get("model").and_then(Value::as_str)
            {
                if model != upstream_model {
                    session.insert("model".into(), json!(upstream_model));
                } else {
                    return raw.clone();
                }
            } else {
                return raw.clone();
            }
        }
        PassthroughKind::Files | PassthroughKind::Videos | PassthroughKind::Models => {
            return raw.clone();
        }
        // Gemini 的模型在 URL 上,正文里没有可改写字段 —— 原样转发。
        PassthroughKind::GeminiGenerate
        | PassthroughKind::GeminiSession
        | PassthroughKind::GeminiResource => return raw.clone(),
        PassthroughKind::Realtime => {
            let mut changed = false;
            if object.get("model").is_some_and(Value::is_string) {
                changed = object
                    .get("model")
                    .and_then(Value::as_str)
                    .is_none_or(|model| model != upstream_model);
                if changed {
                    object.insert("model".into(), json!(upstream_model));
                }
            } else if let Some(session) = object.get_mut("session").and_then(Value::as_object_mut)
                && session.get("model").is_some_and(Value::is_string)
            {
                changed = session
                    .get("model")
                    .and_then(Value::as_str)
                    .is_none_or(|model| model != upstream_model);
                if changed {
                    session.insert("model".into(), json!(upstream_model));
                }
            }
            if !changed {
                return raw.clone();
            }
        }
        _ => {
            let model_unchanged = upstream_model.is_empty()
                || object
                    .get("model")
                    .and_then(Value::as_str)
                    .is_some_and(|model| model == upstream_model);
            if let Some(level) = effort {
                if kind == PassthroughKind::Chat {
                    object.insert("reasoning_effort".into(), json!(level.as_str()));
                } else {
                    let reasoning = object.entry("reasoning").or_insert_with(|| json!({}));
                    if reasoning.is_null() {
                        *reasoning = json!({});
                    }
                    if let Some(reasoning) = reasoning.as_object_mut() {
                        reasoning.insert("effort".into(), json!(level.as_str()));
                    }
                }
            }
            if model_unchanged && !sanitized && effort.is_none() {
                return raw.clone();
            }
            if !upstream_model.is_empty() {
                object.insert("model".into(), json!(upstream_model));
            }
        }
    }
    crate::ingress::to_vec(&value)
        .map(Bytes::from)
        .unwrap_or_else(|_| raw.clone())
}

fn set_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    headers.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
    headers.push((name.to_string(), value.to_string()));
}

fn merge_comma_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Some((_, existing)) = headers
        .iter_mut()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
    {
        if existing.trim().is_empty() {
            *existing = trimmed.to_string();
        } else {
            existing.push(',');
            existing.push_str(trimmed);
        }
    } else {
        headers.push((name.to_string(), trimmed.to_string()));
    }
}

fn apply_endpoint_custom_headers(
    headers: &mut Vec<(String, String)>,
    custom_headers: &std::collections::BTreeMap<String, String>,
) {
    for (name, value) in custom_headers {
        let key = name.trim();
        let val = value.trim();
        if key.is_empty()
            || !sumpter_core::config::is_valid_http_header_name(key)
            || !sumpter_core::config::is_valid_http_header_value(val)
            || sumpter_core::config::is_forbidden_custom_header(key)
        {
            continue;
        }
        set_header(headers, key, val);
    }
}

fn set_default_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    if !headers
        .iter()
        .any(|(n, v)| n.eq_ignore_ascii_case(name) && !v.trim().is_empty())
    {
        set_header(headers, name, value);
    }
}

fn base_path_of(base_url: &str) -> String {
    reqwest::Url::parse(base_url)
        .map(|u| u.path().to_string())
        .unwrap_or_else(|_| String::new())
}

/// openai 系路径:base 以 `/v1` 结尾则不再重复补 v1。
fn openai_suffix_path(base_path: &str, suffix: &str) -> String {
    let trimmed = base_path.trim_end_matches('/');
    if trimmed.ends_with("/v1") || trimmed == "v1" {
        format!("{trimmed}{suffix}")
    } else {
        format!("{trimmed}/v1{suffix}")
    }
}

/// Preserve the inbound resource path and query when joining it to the
/// configured Provider base path. The only normalization is removing a
/// duplicated base suffix such as base `/v1` + inbound `/v1/files`; aliases
/// like `/files` or `/openai/v1/files` are never rewritten to another path.
pub fn openai_resource_path(base_path: &str, inbound_path_and_query: &str) -> String {
    let (raw_path, query) = inbound_path_and_query
        .split_once('?')
        .map_or((inbound_path_and_query, None), |(path, query)| {
            (path, Some(query))
        });
    let path = if raw_path.starts_with('/') {
        raw_path.to_string()
    } else {
        format!("/{raw_path}")
    };
    let trimmed_base = base_path.trim_end_matches('/');
    let output = if trimmed_base.ends_with("/v1") && (path == "/v1" || path.starts_with("/v1/")) {
        format!("{trimmed_base}{}", &path[3..])
    } else {
        format!("{trimmed_base}{path}")
    };
    match query {
        Some(query) if !query.is_empty() => format!("{output}?{query}"),
        _ => output,
    }
}

/// Codex Desktop creates client-owned calls through the ChatGPT `wham`
/// surface. Provider gateways expose the equivalent call API under `/v1`.
/// Normalize only this call family; preserve its query and every other path.
pub(crate) fn realtime_resource_path(base_path: &str, target: &str) -> String {
    let (path, query) = target
        .split_once('?')
        .map_or((target, None), |(path, query)| (path, Some(query)));
    for prefix in ["/wham/realtime/calls", "/backend-api/wham/realtime/calls"] {
        if let Some(suffix) = path.strip_prefix(prefix)
            && (suffix.is_empty() || suffix.starts_with('/'))
        {
            let mut canonical = format!("/v1/realtime/calls{suffix}");
            if let Some(query) = query {
                canonical.push('?');
                canonical.push_str(query);
            }
            return openai_resource_path(base_path, &canonical);
        }
    }
    openai_resource_path(base_path, target)
}

/// Anthropic 上游的目标路径。
///
/// 原生 Messages 入站保留客户端原始路径与查询(`/v1/messages?beta=true` 这类客户端
/// 参数要跟着走);其余来源是转换面 —— 中间格式恒为 Messages,而入站路径可能是
/// `/v1/responses`、`/v1beta/models/...:generateContent` 等,直接拼上去会把一个
/// 非 Messages 的路径发给 Anthropic 上游。
fn anthropic_messages_path(inbound_path_and_query: &str) -> std::borrow::Cow<'_, str> {
    let (path, query) = inbound_path_and_query
        .split_once('?')
        .map_or((inbound_path_and_query, None), |(p, q)| (p, Some(q)));
    match path {
        "/v1/messages" => std::borrow::Cow::Borrowed(inbound_path_and_query),
        "/messages" => match query {
            Some(q) if !q.is_empty() => std::borrow::Cow::Owned(format!("/v1/messages?{q}")),
            _ => std::borrow::Cow::Borrowed("/v1/messages"),
        },
        _ => std::borrow::Cow::Borrowed("/v1/messages"),
    }
}

/// Preserve Gemini's native `/v1beta/models/...:generateContent` target while
/// avoiding a duplicate `/v1beta` when the configured base URL already ends
/// with that version prefix.
pub fn gemini_resource_path(base_path: &str, inbound_path_and_query: &str) -> String {
    let (raw_path, query) = inbound_path_and_query
        .split_once('?')
        .map_or((inbound_path_and_query, None), |(path, query)| {
            (path, Some(query))
        });
    let path = if raw_path.starts_with('/') {
        raw_path.to_string()
    } else {
        format!("/{raw_path}")
    };
    let trimmed_base = base_path.trim_end_matches('/');
    let versions = ["/v1beta", "/v1alpha", "/v1"];
    let base_version = versions
        .iter()
        .find(|version| trimmed_base.ends_with(**version));
    let output = if let Some(version) = base_version {
        let prefix = &trimmed_base[..trimmed_base.len() - version.len()];
        if let Some(upload) = path
            .strip_prefix("/upload/")
            .or_else(|| path.strip_prefix("/download/"))
        {
            let transport = if path.starts_with("/upload/") {
                "upload"
            } else {
                "download"
            };
            let suffix = upload
                .split_once('/')
                .map(|(_, rest)| rest)
                .unwrap_or(upload);
            format!("{prefix}/{transport}{version}/{suffix}")
        } else if path.starts_with("/ws/") {
            format!("{prefix}{path}")
        } else if let Some(inbound_version) = versions
            .iter()
            .find(|v| path == **v || path.starts_with(&format!("{v}/")))
        {
            format!("{trimmed_base}{}", &path[inbound_version.len()..])
        } else {
            format!("{trimmed_base}{path}")
        }
    } else {
        format!("{trimmed_base}{path}")
    };
    match query {
        Some(query) if !query.is_empty() => format!("{output}?{query}"),
        _ => output,
    }
}

/// Resumable upload URLs must return through this proxy so the client never
/// sends the listener token to Google. Only rewrite the selected upstream's
/// own upload tree; preserve the opaque upload session query exactly.
pub(crate) fn gemini_upload_handoff_url(
    origin: &str,
    base_url: &str,
    value: &str,
) -> Option<String> {
    let base = reqwest::Url::parse(base_url).ok()?;
    let upload = reqwest::Url::parse(value).ok()?;
    if upload.origin() != base.origin()
        || !upload.username().is_empty()
        || upload.password().is_some()
    {
        return None;
    }
    let base_path = base.path().trim_end_matches('/');
    let prefix = ["/v1beta", "/v1alpha", "/v1"]
        .iter()
        .find_map(|version| base_path.strip_suffix(version))
        .unwrap_or(base_path);
    let path = upload.path().strip_prefix(prefix)?;
    if !path.starts_with("/upload/") {
        return None;
    }
    let query = upload
        .query()
        .map(|query| format!("?{query}"))
        .unwrap_or_default();
    Some(format!("{origin}{path}{query}"))
}

/// Accept gateway namespaces without letting any segment escape `models/`.
/// A leading `models/` is the optional Google resource prefix, not a namespace.
pub fn valid_gemini_model(model: &str) -> bool {
    let model = model.strip_prefix("models/").unwrap_or(model);
    !model.is_empty()
        && model.len() <= 256
        && !model.starts_with("models/")
        && model.split('/').all(|segment| {
            !segment.is_empty()
                && segment != "."
                && !segment.contains("..")
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        })
}

/// Only model fields defined by the native auxiliary/resource schemas may
/// follow an explicit mapping. User text, tool args and file URIs stay opaque.
fn rewrite_gemini_body_models(raw: &Bytes, client_model: &str, upstream_model: &str) -> Bytes {
    let bare = |model: &str| model.strip_prefix("models/").unwrap_or(model).to_string();
    if bare(client_model) == bare(upstream_model) || !valid_gemini_model(upstream_model) {
        return raw.clone();
    }
    let Ok(mut value) = serde_json::from_slice::<Value>(raw) else {
        return raw.clone();
    };
    fn replace(object: &mut Value, client: &str, upstream: &str) -> bool {
        let Some(model) = object.get("model").and_then(Value::as_str) else {
            return false;
        };
        if model.strip_prefix("models/").unwrap_or(model) != client {
            return false;
        }
        let replacement = if model.starts_with("models/") {
            format!("models/{upstream}")
        } else {
            upstream.to_string()
        };
        object["model"] = Value::String(replacement);
        true
    }
    let client = bare(client_model);
    let upstream = bare(upstream_model);
    let mut changed = replace(&mut value, &client, &upstream);
    // countTokens.generateContentRequest and batchEmbedContents.requests.
    if let Some(request) = value.get_mut("generateContentRequest") {
        changed |= replace(request, &client, &upstream);
    }
    if let Some(requests) = value.get_mut("requests").and_then(Value::as_array_mut) {
        for request in requests {
            changed |= replace(request, &client, &upstream);
        }
    }
    if changed {
        Bytes::from(crate::ingress::to_vec(&value).unwrap_or_default())
    } else {
        raw.clone()
    }
}

fn rewrite_gemini_model_path(
    path_and_query: &str,
    _client_model: &str,
    upstream_model: &str,
) -> String {
    if !valid_gemini_model(upstream_model) {
        return path_and_query.to_string();
    }
    let (path, query) = path_and_query
        .split_once('?')
        .map_or((path_and_query, None), |(path, query)| (path, Some(query)));
    let Some((prefix, rest)) = path.split_once("/models/") else {
        return path_and_query.into();
    };
    let Some((_, operation)) = rest.split_once(':') else {
        return path_and_query.into();
    };
    let replacement = upstream_model
        .strip_prefix("models/")
        .unwrap_or(upstream_model);
    let output = format!("{prefix}/models/{replacement}:{operation}");
    query.map_or(output.clone(), |query| format!("{output}?{query}"))
}

/// Rewrite an explicit Realtime `model` query parameter when a configured
/// mapping uses a different upstream model. Query order and all unrelated
/// parameters stay byte-for-byte unchanged; a missing model is not invented.
pub(crate) fn rewrite_realtime_model_query(
    path_and_query: &str,
    client_model: &str,
    upstream_model: &str,
) -> String {
    let replacement = if upstream_model.is_empty() {
        client_model
    } else {
        upstream_model
    };
    if replacement.is_empty() {
        return path_and_query.to_string();
    }
    let Some((path, query)) = path_and_query.split_once('?') else {
        return path_and_query.to_string();
    };
    let mut changed = false;
    let query = query
        .split('&')
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            if query_name_is_model(name) && value != replacement {
                changed = true;
                format!("{name}={replacement}")
            } else {
                pair.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("&");
    if changed {
        format!("{path}?{query}")
    } else {
        path_and_query.to_string()
    }
}

/// Match a query key without normalizing or re-encoding the query string.
/// Percent escapes are decoded strictly; malformed escapes do not match and
/// are preserved verbatim.  The original key spelling (including casing and
/// escapes) is retained when its value is replaced.
fn query_name_is_model(raw_name: &str) -> bool {
    let bytes = raw_name.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                if index + 2 >= bytes.len() {
                    return false;
                }
                let Some(high) = hex_digit(bytes[index + 1]) else {
                    return false;
                };
                let Some(low) = hex_digit(bytes[index + 2]) else {
                    return false;
                };
                decoded.push((high << 4) | low);
                index += 3;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    std::str::from_utf8(&decoded)
        .ok()
        .is_some_and(|name| name.eq_ignore_ascii_case("model"))
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Drop `intent` / `architecture` so a Codex Desktop GET `/v1/realtime`
/// handshake cannot leak Quicksilver WebRTC markers onto standard Realtime WS.
pub(crate) fn strip_codex_live_query(path_and_query: &str) -> String {
    let Some((path, query)) = path_and_query.split_once('?') else {
        return path_and_query.to_string();
    };
    let pairs = query
        .split('&')
        .filter(|pair| {
            if pair.is_empty() {
                return false;
            }
            let name = pair.split_once('=').map_or(*pair, |(name, _)| name);
            !name.eq_ignore_ascii_case("intent") && !name.eq_ignore_ascii_case("architecture")
        })
        .collect::<Vec<_>>();
    if pairs.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{}", pairs.join("&"))
    }
}

/// `anthropic-beta` 组装：以客户端原值为基底，再补齐代理需要的能力。
/// `oneMillion` 强制补 `context-1m`;`standard` 保留客户端原值;
/// `strip` 只移除 `context-1m-*`,让上游自行决定上下文能力。
fn beta_header(
    client_beta: Option<&str>,
    context: ContextMode,
    effort: Option<ReasoningEffort>,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    for token in client_beta.unwrap_or_default().split(',') {
        if is_oauth_beta(token) {
            continue;
        }
        if context != ContextMode::Strip || !is_context_1m_beta(token) {
            push_beta(&mut parts, token);
        }
    }
    for token in ANTHROPIC_BETA_BASE.split(',') {
        push_beta(&mut parts, token);
    }
    if context == ContextMode::OneMillion {
        push_beta(&mut parts, sumpter_core::config::ANTHROPIC_CONTEXT_1M_BETA);
    }
    if effort.is_some() {
        push_beta(&mut parts, ANTHROPIC_BETA_EFFORT);
    }
    parts.join(",")
}

fn is_oauth_beta(token: &str) -> bool {
    token.trim().to_ascii_lowercase().starts_with("oauth-")
}

fn is_context_1m_beta(token: &str) -> bool {
    let token = token.trim().to_ascii_lowercase();
    token == "context-1m" || token.starts_with("context-1m-")
}

/// trim 后追加一个 beta token;空值跳过,已存在(忽略大小写)不重复 —— 重复 beta 会被
/// 部分上游判为非法请求。
fn push_beta(parts: &mut Vec<String>, token: &str) {
    let token = token.trim();
    if token.is_empty() || parts.iter().any(|part| part.eq_ignore_ascii_case(token)) {
        return;
    }
    parts.push(token.to_string());
}

/// WebFetch 分流时合成的服务端搜索工具类型。
///
/// 这里只能是固定值:WebFetch 请求本身不带 tools(那正是它的指纹之一),没有客户端
/// 声明可继承。WebSearch 分流不同 —— 那类请求自带 tools,`server_retrieval` 不改写
/// 它们,客户端声明的版本(含 CC 后续版本的新类型)会原样透传。
///
/// 目标上游是 ccc / Grok 的 Anthropic 兼容层,它们按工具名而非类型版本派发,所以
/// 这个值滞后于 Anthropic 官方新版(如 `web_search_20260209`)不影响检索执行。若将来
/// 要对接严格校验类型版本的上游,应改成按入口配置而不是继续加硬编码分支。
const SERVER_WEB_SEARCH_TOOL_TYPE: &str = "web_search_20250305";

struct AnthropicBodyOptions<'a> {
    routed_model: &'a str,
    thinking: ThinkingMode,
    effort: Option<ReasoningEffort>,
    purpose: RequestPurpose,
    server_retrieval: bool,
}

/// anthropic 直连的 body 改写:
/// - `model` 换成上游模型;
/// - 客户端模型带合法 `(effort)` 后缀时优先注入:
///   none = 删 thinking + output_config.effort;auto = thinking adaptive;
///   其余档位 = thinking adaptive + output_config.effort;
/// - 否则按入口 thinking:disabled 删 / adaptive 写 `{"type":"adaptive"}` / passthrough 不动。
fn rewrite_anthropic_body(
    request: &RoutingRequest,
    upstream_model: &str,
    options: AnthropicBodyOptions<'_>,
) -> Vec<u8> {
    let mut body = request.raw.clone();
    body.insert("model".into(), json!(upstream_model));
    if options.server_retrieval {
        if options.purpose == RequestPurpose::WebFetch {
            body.insert(
                "tools".into(),
                json!([{
                    "name": "web_search",
                    "type": SERVER_WEB_SEARCH_TOOL_TYPE,
                    "max_uses": 8
                }]),
            );
        }
        if model_name::is_grok(options.routed_model) {
            body.insert("tool_choice".into(), json!({"type": "any"}));
        }
    }
    match options.effort {
        Some(ReasoningEffort::None) => {
            body.remove("thinking");
            remove_output_config_effort(&mut body);
        }
        Some(ReasoningEffort::Auto) => {
            body.insert("thinking".into(), json!({"type": "adaptive"}));
            remove_output_config_effort(&mut body);
        }
        Some(level) => {
            body.insert("thinking".into(), json!({"type": "adaptive"}));
            let config = body
                .entry("output_config".to_string())
                .or_insert_with(|| Value::Object(Default::default()));
            if let Some(map) = config.as_object_mut() {
                map.insert("effort".into(), json!(level.as_str()));
            }
        }
        None => match options.thinking {
            ThinkingMode::Disabled => {
                body.remove("thinking");
            }
            ThinkingMode::Adaptive => {
                body.insert("thinking".into(), json!({"type": "adaptive"}));
            }
            ThinkingMode::Passthrough => {}
        },
    }
    let thinking_disabled = options.effort == Some(ReasoningEffort::None)
        || (options.effort.is_none() && options.thinking == ThinkingMode::Disabled)
        || body
            .get("thinking")
            .and_then(|v| v.get("type"))
            .and_then(Value::as_str)
            == Some("disabled");
    sumpter_core::thinking_compat::sanitize_anthropic_messages_for_upstream(
        &mut body,
        thinking_disabled,
    );
    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools {
            if let Some(obj) = tool.as_object_mut()
                && let Some(schema) = obj.get("input_schema").filter(|v| v.is_object())
            {
                let normalized = sumpter_core::schema_normalize::normalize_schema(
                    schema,
                    sumpter_core::schema_normalize::SchemaTarget::Standard,
                );
                obj.insert("input_schema".into(), normalized);
            }
        }
    }
    body.remove("_sumpter_reasoning_summary");
    body.remove("_sumpter_prompt_cache_key");
    if let Some(output_config) = body.get_mut("output_config").and_then(Value::as_object_mut) {
        output_config.remove("verbosity");
        if output_config.is_empty() {
            body.remove("output_config");
        }
    }
    crate::ingress::to_vec(&Value::Object(body)).unwrap_or_default()
}

fn remove_output_config_effort(body: &mut serde_json::Map<String, Value>) {
    let mut drop_config = false;
    if let Some(Value::Object(config)) = body.get_mut("output_config") {
        config.remove("effort");
        drop_config = config.is_empty();
    }
    if drop_config {
        body.remove("output_config");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn gemini_rewrite_capacity_failure_is_returned_before_dispatch() {
        let original = bytes::Bytes::from_static(br#"{"model":"client"}"#);
        let result = crate::ingress::build_bytes(
            crate::ingress::Quota::new(8),
            || super::rewrite_gemini_body_models(&original, "client", "upstream-model"),
            |body| Some(body),
        );
        assert_eq!(result, Err(crate::ingress::BUSY));
    }

    #[test]
    fn gemini_versioned_paths_and_upload_handoffs() {
        for (base, inbound, expected) in [
            (
                "",
                "/v1beta/models/m:countTokens",
                "/v1beta/models/m:countTokens",
            ),
            (
                "/v1",
                "/v1beta/models/m:countTokens?trace=a%2Fb",
                "/v1/models/m:countTokens?trace=a%2Fb",
            ),
            (
                "/proxy/v1beta",
                "/upload/v1beta/files?upload_id=a%2Fb",
                "/proxy/upload/v1beta/files?upload_id=a%2Fb",
            ),
            (
                "/v1alpha",
                "/download/v1beta/files/id:download",
                "/download/v1alpha/files/id:download",
            ),
            (
                "/v1beta",
                "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent",
                "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent",
            ),
        ] {
            assert_eq!(super::gemini_resource_path(base, inbound), expected);
        }
        assert_eq!(
            super::gemini_upload_handoff_url(
                "https://proxy.invalid",
                "https://google.invalid/proxy/v1beta",
                "https://google.invalid/proxy/upload/v1beta/files?upload_id=a%2Fb"
            ),
            Some("https://proxy.invalid/upload/v1beta/files?upload_id=a%2Fb".into())
        );
        assert!(
            super::gemini_upload_handoff_url(
                "https://proxy.invalid",
                "https://google.invalid",
                "https://foreign.invalid/upload/v1beta/files"
            )
            .is_none()
        );
    }
    use super::*;
    use serde_json::json;
    use sumpter_core::config::{EndpointProtocolMode, UserAgentMode, UserAgentRule};
    use sumpter_core::routing::{RouteMode, RoutePlanner};

    fn endpoint(
        protocol: ProviderProtocol,
        context: ContextMode,
        thinking: ThinkingMode,
    ) -> PlannedEndpoint {
        PlannedEndpoint {
            endpoint_id: "e".into(),
            endpoint_name: "e".into(),
            model_group_id: None,
            model_group_name: None,
            model_group_rank: 0,
            scheduling_strategy: sumpter_core::ModelGroupSchedulingStrategy::Priority,
            base_url: "https://up.example.com".into(),
            proxy_url: String::new(),
            custom_headers: Default::default(),
            resolve_ip: String::new(),
            configured_protocol: match protocol {
                ProviderProtocol::Anthropic => EndpointProtocolMode::Anthropic,
                ProviderProtocol::OpenAI => EndpointProtocolMode::OpenAI,
                ProviderProtocol::OpenAIResponses => EndpointProtocolMode::OpenAIResponses,
                ProviderProtocol::Gemini => EndpointProtocolMode::Gemini,
            },
            source_format: ProviderProtocol::Anthropic,
            protocol,
            user_agent: Default::default(),
            route_mode: if protocol == ProviderProtocol::Anthropic {
                RouteMode::Native
            } else {
                RouteMode::Translated
            },
            routed_model: "m".into(),
            upstream_model: "up-model".into(),
            priority: 0,
            sticky_group: None,
            thinking,
            context,
            effort_override: None,
            failover_timeout_seconds: None,
            keep_alive: false,
        }
    }

    fn request(model: &str) -> RoutingRequest {
        RoutingRequest::from_value(&json!({
            "model": model,
            "system": "s",
            "messages": [{"role": "user", "content": "hi"}],
            "thinking": {"type": "enabled", "budget_tokens": 1000},
        }))
        .unwrap()
    }

    fn websearch_request() -> RoutingRequest {
        RoutingRequest::from_value(&json!({
            "model": "claude-opus-5",
            "system": "You are an assistant for performing a web search tool use",
            "messages": [{"role": "user", "content": "Perform a web search for the query: x post"}],
            "tools": [{"name": "web_search", "type": "web_search_20250305"}],
            "tool_choice": {"type": "tool", "name": "web_search"},
        }))
        .unwrap()
    }

    fn webfetch_request() -> RoutingRequest {
        RoutingRequest::from_value(&json!({
            "model": "claude-opus-5",
            "system": "You are Claude Code, Anthropic's official CLI for Claude.",
            "messages": [{
                "role": "user",
                "content": "Web page content:\n---\nSource URL: https://x.com/example/status/1\nThe fetch was restricted.\n---\nProvide a concise response based on the content above. Include relevant details, code examples, and documentation excerpts as needed."
            }],
        }))
        .unwrap()
    }

    fn header<'a>(build: &'a OutboundBuild, name: &str) -> Vec<&'a str> {
        build
            .request
            .headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect()
    }

    #[test]
    fn user_agent_auto_uses_client_value_and_fills_missing_value() {
        let mut endpoint = endpoint(
            ProviderProtocol::Anthropic,
            ContextMode::Standard,
            ThinkingMode::Adaptive,
        );
        endpoint.user_agent.anthropic = UserAgentRule {
            mode: UserAgentMode::Auto,
            value: "custom-anthropic/1".into(),
        };
        let req = request("claude-opus-5");
        let with_client = build_outbound(
            &endpoint,
            &req,
            &[("user-agent".into(), "client/1".into())],
            "POST",
            "/v1/messages",
            "",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        assert_eq!(header(&with_client, "user-agent"), vec!["client/1"]);
        let without_client = build_outbound(
            &endpoint,
            &req,
            &[],
            "POST",
            "/v1/messages",
            "",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            header(&without_client, "user-agent"),
            vec!["custom-anthropic/1"]
        );
    }

    #[test]
    fn user_agent_override_replaces_client_value() {
        let mut endpoint = endpoint(
            ProviderProtocol::OpenAIResponses,
            ContextMode::Standard,
            ThinkingMode::Adaptive,
        );
        endpoint.user_agent.openai = UserAgentRule {
            mode: UserAgentMode::Override,
            value: "gateway/2".into(),
        };
        let build = build_outbound(
            &endpoint,
            &request("gpt-5"),
            &[("User-Agent".into(), "client/1".into())],
            "POST",
            "/v1/responses",
            "",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        assert_eq!(header(&build, "user-agent"), vec!["gateway/2"]);
    }

    #[test]
    fn probe_user_agents_follow_fixed_and_auto_protocols() {
        let mut settings = UserAgentSettings::default();
        settings.anthropic.value = "anthropic-probe".into();
        settings.openai.value = "openai-probe".into();
        assert_eq!(
            probe_user_agents(EndpointProtocolMode::Anthropic, &settings),
            vec!["anthropic-probe"]
        );
        assert_eq!(
            probe_user_agents(EndpointProtocolMode::Auto, &settings),
            vec!["anthropic-probe", "openai-probe", GEMINI_USER_AGENT]
        );
    }

    #[test]
    fn catalog_probe_identity_does_not_cloak_openai_or_gemini_models() {
        for mode in [
            EndpointProtocolMode::OpenAI,
            EndpointProtocolMode::OpenAIResponses,
            EndpointProtocolMode::Gemini,
        ] {
            let probes = model_catalog_probes(mode, &UserAgentSettings::default());
            assert_eq!(probes.len(), 1);
            let headers = model_catalog_probe_headers(&probes[0]);
            assert!(!headers.iter().any(|(name, _)| *name == "anthropic-version"));
            assert!(!probes[0].user_agent.starts_with("claude-cli"));
        }
        let probes = model_catalog_probes(
            EndpointProtocolMode::Anthropic,
            &UserAgentSettings::default(),
        );
        assert_eq!(probes.len(), 2);
        assert!(
            model_catalog_probe_headers(&probes[0])
                .iter()
                .any(|(name, _)| *name == "anthropic-version")
        );
        assert!(
            !model_catalog_probe_headers(&probes[1])
                .iter()
                .any(|(name, _)| *name == "anthropic-version")
        );
        let mut settings = UserAgentSettings::default();
        settings.openai.value = "custom-gateway/1".into();
        assert_eq!(
            model_catalog_probes(EndpointProtocolMode::OpenAI, &settings)[0].user_agent,
            "custom-gateway/1"
        );
    }

    #[test]
    fn native_conversation_paths_preserve_alias_query_and_method() {
        for (kind, path, expected) in [
            (
                PassthroughKind::Chat,
                "/chat/completions?api-version=2025-04-01-preview",
                "/v1/chat/completions?api-version=2025-04-01-preview",
            ),
            (
                PassthroughKind::Responses,
                "/backend-api/codex/responses?trace=keep",
                "/v1/responses?trace=keep",
            ),
            (
                PassthroughKind::ResponsesCompact,
                "/responses/compact?trace=keep",
                "/v1/responses/compact?trace=keep",
            ),
        ] {
            let ep = endpoint(
                ProviderProtocol::OpenAI,
                ContextMode::Standard,
                ThinkingMode::Disabled,
            );
            let build = build_outbound(
                &ep,
                &request("gpt-test"),
                &[],
                "PUT",
                path,
                "synthetic",
                RequestPurpose::Standard,
                Some(PassthroughRequest {
                    kind,
                    body: Bytes::from_static(b"{}"),
                    content_type: Some("application/json"),
                    stream: false,
                }),
                None,
            )
            .unwrap();
            assert_eq!(build.request.method, "PUT");
            assert_eq!(
                build.request.path_and_query,
                format!(
                    "{}{expected}",
                    base_path_of(&ep.base_url)
                        .trim_end_matches("/v1")
                        .trim_end_matches('/')
                )
            );
        }
    }

    #[test]
    fn provider_probe_headers_share_the_data_plane_fingerprint() {
        let headers = provider_probe_headers("sk-test");
        assert!(headers.contains(&("authorization", "Bearer sk-test".into())));
        assert!(headers.contains(&("x-api-key", "sk-test".into())));
        assert!(headers.contains(&("user-agent", CLAUDE_CODE_USER_AGENT.into())));
        assert!(headers.contains(&("anthropic-version", ANTHROPIC_VERSION.into())));
        assert!(headers.contains(&("accept-encoding", "identity".into())));
        let anonymous = provider_probe_headers(" ");
        assert!(
            !anonymous
                .iter()
                .any(|(name, _)| matches!(*name, "authorization" | "x-api-key"))
        );
        let ephemeral = provider_auth_headers("ek_short_lived");
        assert_eq!(
            ephemeral,
            vec![("authorization", "Bearer ek_short_lived".into())]
        );
    }

    #[test]
    fn realtime_passthrough_uses_direct_cpa_bearer_auth() {
        let ep = endpoint(
            ProviderProtocol::OpenAI,
            ContextMode::Standard,
            ThinkingMode::Disabled,
        );
        let build = build_outbound(
            &ep,
            &request("gpt-live-1-codex"),
            &[],
            "POST",
            "/v1/live",
            "cpa-key",
            RequestPurpose::Standard,
            Some(PassthroughRequest {
                kind: PassthroughKind::Realtime,
                body: Bytes::from_static(b"v=0\r\n"),
                content_type: Some("application/sdp"),
                stream: false,
            }),
            None,
        )
        .unwrap();
        assert_eq!(header(&build, "authorization"), vec!["Bearer cpa-key"]);
        assert!(header(&build, "x-api-key").is_empty());
    }

    #[test]
    fn client_declared_project_headers_never_reach_the_upstream() {
        // 这些 header 是入站专用的项目和任务归因通道(ClientDeclaredMetadata)。它们带着项目名和
        // 本机工作区路径,一旦跟着转发出去就等于把这些信息泄给上游中转站 —— 出站黑名单是
        // 唯一的拦截点,所以在这里钉死。
        let inbound = vec![
            (
                "X-Sumpter-Project".to_string(),
                "automode-proxy".to_string(),
            ),
            (
                "x-sumpter-workspace".to_string(),
                "/Users/kkl/.claude/automode-proxy".to_string(),
            ),
            (
                "X-Sumpter-Git-Remote".to_string(),
                "https://github.com/domoxiaojun/sumpter.git".to_string(),
            ),
            ("X-Sumpter-User".to_string(), "kkl".to_string()),
            ("X-Sumpter-Agent-Role".to_string(), "memory".to_string()),
            (
                "X-Sumpter-Agent-Name".to_string(),
                "observational-memory/observer".to_string(),
            ),
            ("anthropic-version".to_string(), "2023-06-01".to_string()),
        ];
        let build = build_outbound(
            &endpoint(
                ProviderProtocol::Anthropic,
                ContextMode::Standard,
                ThinkingMode::Passthrough,
            ),
            &request("claude-opus-5"),
            &inbound,
            "POST",
            "/v1/messages",
            "sk-key",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        // 直接钉死黑名单常量:从名单里摘掉任一项都会立刻红,等价于负向验证。
        for name in [
            "x-sumpter-project",
            "x-sumpter-agent-role",
            "x-sumpter-agent-name",
            "x-sumpter-workspace",
            "x-sumpter-git-remote",
            "x-sumpter-user",
        ] {
            assert!(
                HEADER_BLOCKLIST.contains(&name),
                "{name} 必须留在出站黑名单里"
            );
            assert!(header(&build, name).is_empty());
        }
        // 出站里不应残留任何 sumpter 私有前缀,也不应有本机路径片段。
        for (name, value) in &build.request.headers {
            assert!(
                !name.starts_with("x-sumpter-"),
                "出站残留私有 header: {name}"
            );
            assert!(
                !value.contains("/Users/"),
                "出站残留本机路径: {name}={value}"
            );
        }
        // 无关 header 仍照常透传。
        assert_eq!(header(&build, "anthropic-version"), vec!["2023-06-01"]);
    }

    #[test]
    fn private_header_prefix_is_removed_from_both_http_paths() {
        let ep = endpoint(
            ProviderProtocol::OpenAI,
            ContextMode::Standard,
            ThinkingMode::Disabled,
        );
        let inbound = vec![
            (
                "X-Sumpter-Future-Private".into(),
                "synthetic-private".into(),
            ),
            ("X-Goog-Api-Key".into(), "synthetic-listener".into()),
            ("x-public-test".into(), "keep".into()),
        ];
        for kind in [PassthroughKind::Chat, PassthroughKind::Raw] {
            let build = build_outbound(
                &ep,
                &request("synthetic"),
                &inbound,
                "POST",
                "/v1/chat/completions",
                "synthetic-provider",
                RequestPurpose::Standard,
                Some(PassthroughRequest {
                    kind,
                    body: Bytes::from_static(b"{}"),
                    content_type: Some("application/json"),
                    stream: false,
                }),
                None,
            )
            .unwrap();
            assert!(header(&build, "x-sumpter-future-private").is_empty());
            assert!(header(&build, "x-goog-api-key").is_empty());
            assert_eq!(header(&build, "x-public-test"), vec!["keep"]);
        }
    }

    #[test]
    fn forces_fingerprint_headers_exactly_once() {
        let inbound = vec![
            (
                "User-Agent".to_string(),
                "some-other-client/1.0".to_string(),
            ),
            ("Content-Type".to_string(), "application/json".to_string()),
            ("content-type".to_string(), "application/json".to_string()),
            ("anthropic-version".to_string(), "2023-06-01".to_string()),
            ("Accept-Encoding".to_string(), "gzip".to_string()),
        ];
        let build = build_outbound(
            &endpoint(
                ProviderProtocol::Anthropic,
                ContextMode::Standard,
                ThinkingMode::Passthrough,
            ),
            &request("claude-opus-5"),
            &inbound,
            "POST",
            "/v1/messages",
            "sk-key",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        assert_eq!(header(&build, "user-agent"), vec!["some-other-client/1.0"]); // 透传
        assert_eq!(header(&build, "content-type"), vec!["application/json"]); // 恰一份
        assert_eq!(header(&build, "authorization"), vec!["Bearer sk-key"]);
        assert_eq!(header(&build, "x-api-key"), vec!["sk-key"]); // 双发
        assert_eq!(header(&build, "accept-encoding"), vec!["identity"]);
        assert_eq!(header(&build, "anthropic-version"), vec!["2023-06-01"]); // 透传
        assert!(header(&build, "host").is_empty());
    }

    #[test]
    fn anthropic_protocol_completes_claude_compatibility_headers() {
        let build = build_outbound(
            &endpoint(
                ProviderProtocol::Anthropic,
                ContextMode::Standard,
                ThinkingMode::Passthrough,
            ),
            &request("claude-opus-5"),
            &[],
            "POST",
            "/v1/messages",
            "sk-key",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        assert_eq!(header(&build, "anthropic-version"), vec!["2023-06-01"]);
        assert_eq!(
            header(&build, "anthropic-dangerous-direct-browser-access"),
            vec!["true"]
        );
        assert_eq!(header(&build, "x-app"), vec!["cli"]);
        assert_eq!(
            header(&build, "anthropic-beta"),
            vec![
                "claude-code-20250219,interleaved-thinking-2025-05-14,mid-conversation-system-2026-04-07,fallback-credit-2026-06-01"
            ]
        );
    }

    #[test]
    fn anthropic_compatibility_defaults_preserve_client_values() {
        let inbound = vec![
            ("anthropic-version".into(), "2023-06-01".into()),
            (
                "anthropic-dangerous-direct-browser-access".into(),
                "false".into(),
            ),
            ("x-app".into(), "custom-client".into()),
        ];
        let build = build_outbound(
            &endpoint(
                ProviderProtocol::Anthropic,
                ContextMode::Standard,
                ThinkingMode::Passthrough,
            ),
            &request("claude-opus-5"),
            &inbound,
            "POST",
            "/v1/messages",
            "sk-key",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        assert_eq!(header(&build, "anthropic-version"), vec!["2023-06-01"]);
        assert_eq!(
            header(&build, "anthropic-dangerous-direct-browser-access"),
            vec!["false"]
        );
        assert_eq!(header(&build, "x-app"), vec!["custom-client"]);
    }

    #[test]
    fn pi_anthropic_request_keeps_runtime_headers_and_completes_claude_headers() {
        let mut endpoint = endpoint(
            ProviderProtocol::Anthropic,
            ContextMode::OneMillion,
            ThinkingMode::Passthrough,
        );
        endpoint.user_agent.anthropic = UserAgentRule {
            mode: UserAgentMode::Override,
            value: "claude-cli/2.1.280 (external, cli)".into(),
        };
        let inbound = vec![
            ("user-agent".into(), "pi (darwin; arm64)".into()),
            ("anthropic-version".into(), "2023-06-01".into()),
            (
                "anthropic-dangerous-direct-browser-access".into(),
                "true".into(),
            ),
            ("x-stainless-runtime".into(), "node".into()),
            ("x-sumpter-client".into(), "pi".into()),
        ];
        let build = build_outbound(
            &endpoint,
            &request("claude-opus-5"),
            &inbound,
            "POST",
            "/v1/messages",
            "test-key",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            header(&build, "user-agent"),
            vec!["claude-cli/2.1.280 (external, cli)"]
        );
        assert_eq!(header(&build, "anthropic-version"), vec!["2023-06-01"]);
        assert_eq!(
            header(&build, "anthropic-dangerous-direct-browser-access"),
            vec!["true"]
        );
        assert_eq!(header(&build, "x-stainless-runtime"), vec!["node"]);
        assert_eq!(header(&build, "x-app"), vec!["cli"]);
        assert!(header(&build, "x-sumpter-client").is_empty());
        let beta = header(&build, "anthropic-beta");
        assert_eq!(beta.len(), 1);
        for token in [
            "claude-code-20250219",
            "context-1m-2025-08-07",
            "mid-conversation-system-2026-04-07",
            "fallback-credit-2026-06-01",
        ] {
            assert!(beta[0].split(',').any(|part| part == token));
        }
    }

    #[test]
    fn beta_header_composition() {
        let build = build_outbound(
            &endpoint(
                ProviderProtocol::Anthropic,
                ContextMode::OneMillion,
                ThinkingMode::Adaptive,
            ),
            &request("claude-opus-5(high)"),
            &[],
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            header(&build, "anthropic-beta"),
            vec![
                "claude-code-20250219,interleaved-thinking-2025-05-14,mid-conversation-system-2026-04-07,fallback-credit-2026-06-01,context-1m-2025-08-07,effort-2025-11-24"
            ]
        );
        let build = build_outbound(
            &endpoint(
                ProviderProtocol::Anthropic,
                ContextMode::Standard,
                ThinkingMode::Disabled,
            ),
            &request("claude-opus-5"),
            &[],
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            header(&build, "anthropic-beta"),
            vec![
                "claude-code-20250219,interleaved-thinking-2025-05-14,mid-conversation-system-2026-04-07,fallback-credit-2026-06-01"
            ]
        );
    }

    #[test]
    fn standard_context_passes_client_beta_through_without_stripping_1m() {
        // standard + 客户端自带 context-1m → 保留(旧行为是整头重建剥掉它)。
        let client = vec![(
            "anthropic-beta".to_string(),
            "claude-code-20250219,context-1m-2025-08-07,fine-grained-tool-streaming-2025-05-14"
                .to_string(),
        )];
        let build = build_outbound(
            &endpoint(
                ProviderProtocol::Anthropic,
                ContextMode::Standard,
                ThinkingMode::Disabled,
            ),
            &request("claude-opus-5"),
            &client,
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        let sent = header(&build, "anthropic-beta");
        assert_eq!(sent.len(), 1, "只发一份 anthropic-beta");
        let tokens: Vec<&str> = sent[0].split(',').collect();
        assert!(
            tokens.contains(&"context-1m-2025-08-07"),
            "客户端的 1M 不被剥掉"
        );
        assert!(
            tokens.contains(&"fine-grained-tool-streaming-2025-05-14"),
            "客户端其它 beta 一并透传"
        );
        for base in ANTHROPIC_BETA_BASE.split(',') {
            assert_eq!(
                tokens.iter().filter(|t| **t == base).count(),
                1,
                "{base} 恰一份"
            );
        }
        assert!(
            !tokens.contains(&ANTHROPIC_BETA_EFFORT),
            "无 effort 后缀不加档位"
        );
    }

    #[test]
    fn one_million_context_forces_1m_even_when_client_omits_it() {
        let client = vec![(
            "anthropic-beta".to_string(),
            "claude-code-20250219".to_string(),
        )];
        let build = build_outbound(
            &endpoint(
                ProviderProtocol::Anthropic,
                ContextMode::OneMillion,
                ThinkingMode::Disabled,
            ),
            &request("claude-opus-5"),
            &client,
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        let tokens: Vec<&str> = header(&build, "anthropic-beta")[0].split(',').collect();
        assert!(tokens.contains(&"context-1m-2025-08-07"));
        assert_eq!(
            tokens
                .iter()
                .filter(|t| **t == "context-1m-2025-08-07")
                .count(),
            1,
            "强制添加时恰一份"
        );
    }

    #[test]
    fn strip_context_removes_only_client_1m_betas() {
        let client = vec![(
            "anthropic-beta".to_string(),
            "claude-code-20250219,context-1m-2025-08-07,CONTEXT-1M-EXPERIMENTAL,fine-grained-tool-streaming-2025-05-14"
                .to_string(),
        )];
        let build = build_outbound(
            &endpoint(
                ProviderProtocol::Anthropic,
                ContextMode::Strip,
                ThinkingMode::Disabled,
            ),
            &request("claude-opus-5"),
            &client,
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        let tokens: Vec<&str> = header(&build, "anthropic-beta")[0].split(',').collect();
        assert!(
            tokens
                .iter()
                .all(|token| !token.to_ascii_lowercase().starts_with("context-1m")),
            "客户端声明的所有 1M beta 都被剥离"
        );
        assert!(tokens.contains(&"fine-grained-tool-streaming-2025-05-14"));
        assert!(tokens.contains(&"claude-code-20250219"));
        for base in ANTHROPIC_BETA_BASE.split(',') {
            assert_eq!(tokens.iter().filter(|token| **token == base).count(), 1);
        }
    }

    #[test]
    fn anthropic_body_rewrites_model_and_thinking() {
        // passthrough:thinking 原样保留。
        let build = build_outbound(
            &endpoint(
                ProviderProtocol::Anthropic,
                ContextMode::Standard,
                ThinkingMode::Passthrough,
            ),
            &request("claude-opus-5"),
            &[],
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        let body: Value = serde_json::from_slice(&build.request.body).unwrap();
        assert_eq!(body["model"], "up-model");
        assert_eq!(body["thinking"]["type"], "enabled");

        // disabled:删 thinking。
        let build = build_outbound(
            &endpoint(
                ProviderProtocol::Anthropic,
                ContextMode::Standard,
                ThinkingMode::Disabled,
            ),
            &request("claude-opus-5"),
            &[],
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        let body: Value = serde_json::from_slice(&build.request.body).unwrap();
        assert!(body.get("thinking").is_none());

        // adaptive:改写为 adaptive。
        let build = build_outbound(
            &endpoint(
                ProviderProtocol::Anthropic,
                ContextMode::Standard,
                ThinkingMode::Adaptive,
            ),
            &request("claude-opus-5"),
            &[],
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        let body: Value = serde_json::from_slice(&build.request.body).unwrap();
        assert_eq!(body["thinking"], json!({"type": "adaptive"}));
    }

    #[test]
    fn grok_websearch_rewrites_named_tool_choice_only_for_that_family_and_purpose() {
        let mut ep = endpoint(
            ProviderProtocol::Anthropic,
            ContextMode::Standard,
            ThinkingMode::Passthrough,
        );
        ep.routed_model = "grok-4.5".into();
        ep.upstream_model = "opaque-upstream-alias".into();
        let request = websearch_request();
        let build = build_outbound(
            &ep,
            &request,
            &[],
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::WebSearch,
            None,
            None,
        )
        .unwrap();
        let body: Value = serde_json::from_slice(&build.request.body).unwrap();
        assert_eq!(body["model"], "opaque-upstream-alias");
        assert_eq!(body["tool_choice"], json!({"type": "any"}));

        ep.routed_model = "claude-opus-5".into();
        let build = build_outbound(
            &ep,
            &request,
            &[],
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::WebSearch,
            None,
            None,
        )
        .unwrap();
        let body: Value = serde_json::from_slice(&build.request.body).unwrap();
        assert_eq!(
            body["tool_choice"],
            json!({"type": "tool", "name": "web_search"})
        );

        ep.routed_model = "grok-4.5".into();
        let build = build_outbound(
            &ep,
            &request,
            &[],
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        let body: Value = serde_json::from_slice(&build.request.body).unwrap();
        assert_eq!(
            body["tool_choice"],
            json!({"type": "tool", "name": "web_search"})
        );
    }

    #[test]
    fn grok_webfetch_and_websearch_enable_server_retrieval_across_all_protocols() {
        for protocol in [
            ProviderProtocol::Anthropic,
            ProviderProtocol::OpenAI,
            ProviderProtocol::OpenAIResponses,
        ] {
            let mut ep = endpoint(protocol, ContextMode::Standard, ThinkingMode::Passthrough);
            ep.routed_model = "GROK-4.5[1m]".into();
            ep.upstream_model = "opaque-upstream-alias".into();

            for (request, purpose) in [
                (websearch_request(), RequestPurpose::WebSearch),
                (webfetch_request(), RequestPurpose::WebFetch),
            ] {
                assert!(server_retrieval_enabled(&ep, &request, purpose));
                let build = build_outbound(
                    &ep,
                    &request,
                    &[],
                    "POST",
                    "/v1/messages",
                    "k",
                    purpose,
                    None,
                    None,
                )
                .unwrap();
                let body: Value = serde_json::from_slice(&build.request.body).unwrap();
                match protocol {
                    ProviderProtocol::Anthropic => {
                        assert_eq!(body["tool_choice"], json!({"type": "any"}));
                        assert_eq!(body["tools"][0]["name"], "web_search");
                    }
                    ProviderProtocol::OpenAI => {
                        assert_eq!(build.request.path_and_query, "/v1/chat/completions");
                        assert_eq!(body["web_search_options"], json!({}));
                    }
                    ProviderProtocol::OpenAIResponses => {
                        assert_eq!(build.request.path_and_query, "/v1/responses");
                        assert_eq!(body["tools"], json!([{"type": "web_search"}]));
                    }
                    ProviderProtocol::Gemini => {
                        assert_eq!(build.request.path_and_query, "/v1/messages");
                    }
                }
            }
        }

        let mut non_grok = endpoint(
            ProviderProtocol::Anthropic,
            ContextMode::Standard,
            ThinkingMode::Passthrough,
        );
        non_grok.routed_model = "claude-opus-5".into();
        assert!(server_retrieval_enabled(
            &non_grok,
            &websearch_request(),
            RequestPurpose::WebSearch
        ));
        assert!(!server_retrieval_enabled(
            &non_grok,
            &webfetch_request(),
            RequestPurpose::WebFetch
        ));
        let build = build_outbound(
            &non_grok,
            &webfetch_request(),
            &[],
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::WebFetch,
            None,
            None,
        )
        .unwrap();
        let body: Value = serde_json::from_slice(&build.request.body).unwrap();
        assert!(body.get("tools").is_none());
        assert!(body.get("tool_choice").is_none());

        non_grok.routed_model = "grok-4.5".into();
        assert!(!server_retrieval_enabled(
            &non_grok,
            &request("grok-4.5"),
            RequestPurpose::Standard
        ));

        let no_url = RoutingRequest::from_value(&json!({
            "model": "claude-opus-5",
            "system": "You are Claude Code, Anthropic's official CLI for Claude.",
            "messages": [{"role": "user", "content": "Web page content:\n---\nfull body only\n---\nProvide a concise response based on the content above. Include relevant details, code examples, and documentation excerpts as needed."}],
        }))
        .unwrap();
        assert!(!server_retrieval_enabled(
            &non_grok,
            &no_url,
            RequestPurpose::WebFetch
        ));
    }

    #[test]
    fn effort_suffix_overrides_endpoint_thinking() {
        // (high):adaptive + output_config.effort。
        let build = build_outbound(
            &endpoint(
                ProviderProtocol::Anthropic,
                ContextMode::Standard,
                ThinkingMode::Disabled,
            ),
            &request("claude-opus-5(high)"),
            &[],
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        let body: Value = serde_json::from_slice(&build.request.body).unwrap();
        assert_eq!(body["thinking"], json!({"type": "adaptive"}));
        assert_eq!(body["output_config"]["effort"], "high");

        // (none):删 thinking 与 output_config.effort。
        let mut raw = json!({
            "model": "m(none)",
            "messages": [{"role": "user", "content": "x"}],
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": "high"},
        });
        let req = RoutingRequest::from_value(&raw).unwrap();
        let build = build_outbound(
            &endpoint(
                ProviderProtocol::Anthropic,
                ContextMode::Standard,
                ThinkingMode::Adaptive,
            ),
            &req,
            &[],
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        let body: Value = serde_json::from_slice(&build.request.body).unwrap();
        assert!(body.get("thinking").is_none());
        assert!(body.get("output_config").is_none());

        // (auto):thinking adaptive、不写 effort。
        raw["model"] = json!("m(auto)");
        let req = RoutingRequest::from_value(&raw).unwrap();
        let build = build_outbound(
            &endpoint(
                ProviderProtocol::Anthropic,
                ContextMode::Standard,
                ThinkingMode::Disabled,
            ),
            &req,
            &[],
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        let body: Value = serde_json::from_slice(&build.request.body).unwrap();
        assert_eq!(body["thinking"], json!({"type": "adaptive"}));
        assert!(body.get("output_config").is_none());
    }

    #[test]
    fn feature_route_effort_override_wins_client_suffix_for_all_protocols() {
        let request = request("claude-opus-5(low)");

        for protocol in [
            ProviderProtocol::Anthropic,
            ProviderProtocol::OpenAI,
            ProviderProtocol::OpenAIResponses,
        ] {
            let mut target = endpoint(protocol, ContextMode::Standard, ThinkingMode::Disabled);
            target.effort_override = Some(ReasoningEffort::High);
            let build = build_outbound(
                &target,
                &request,
                &[],
                "POST",
                "/v1/messages",
                "k",
                RequestPurpose::Classifier,
                None,
                None,
            )
            .unwrap();
            assert_eq!(build.effort, Some(ReasoningEffort::High));
            let body: Value = serde_json::from_slice(&build.request.body).unwrap();
            match protocol {
                ProviderProtocol::Anthropic => {
                    assert_eq!(body["output_config"]["effort"], "high");
                }
                ProviderProtocol::OpenAI => {
                    assert_eq!(body["reasoning_effort"], "high");
                }
                ProviderProtocol::OpenAIResponses => {
                    assert_eq!(body["reasoning"]["effort"], "high");
                }
                ProviderProtocol::Gemini => {
                    assert_eq!(body["model"], "up-model");
                }
            }
        }
    }

    #[test]
    fn openai_paths_and_bodies() {
        let mut ep = endpoint(
            ProviderProtocol::OpenAI,
            ContextMode::Standard,
            ThinkingMode::Disabled,
        );
        let build = build_outbound(
            &ep,
            &request("m"),
            &[],
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        assert_eq!(build.request.path_and_query, "/v1/chat/completions");
        assert_eq!(header(&build, "accept"), vec!["text/event-stream"]);
        let body: Value = serde_json::from_slice(&build.request.body).unwrap();
        assert_eq!(body["model"], "up-model");
        assert!(body.get("messages").is_some());

        // base 已以 /v1 结尾则不重复补。
        ep.base_url = "https://up.example.com/v1".into();
        let build = build_outbound(
            &ep,
            &request("m"),
            &[],
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        assert_eq!(build.request.path_and_query, "/v1/chat/completions");

        ep.protocol = ProviderProtocol::OpenAIResponses;
        ep.base_url = "https://up.example.com".into();
        let build = build_outbound(
            &ep,
            &request("m"),
            &[],
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        assert_eq!(build.request.path_and_query, "/v1/responses");
        let body: Value = serde_json::from_slice(&build.request.body).unwrap();
        assert!(body.get("input").is_some());
        assert!(body.get("messages").is_none());
    }

    #[test]
    fn gateway_models_accept_safe_segments_and_reject_path_injection() {
        for model in [
            "gemini-4-argon",
            "google-vertex-al-ultra/gemini-4-argon",
            "models/gateway/models/gemini-4-argon",
        ] {
            assert!(valid_gemini_model(model), "{model}");
        }
        for model in [
            "",
            ".",
            "..",
            "/gemini",
            "provider/",
            "provider//gemini",
            "provider/./gemini",
            "provider/../gemini",
            "provider/%2e%2e/gemini",
            "provider/gemini?key=x",
            "provider/gemini#fragment",
            "provider\\gemini",
            "https://host/model",
            "models/models/gemini",
        ] {
            assert!(!valid_gemini_model(model), "{model}");
        }
        assert!(!valid_gemini_model(&"g".repeat(257)));
        assert_eq!(
            rewrite_gemini_model_path(
                "/v1beta/models/gateway/models/alias:countTokens?trace=a%2Fb",
                "gateway/models/alias",
                "models/provider/gemini-4-argon"
            ),
            "/v1beta/models/provider/gemini-4-argon:countTokens?trace=a%2Fb"
        );
    }

    #[test]
    fn namespaced_grok_retrieval_preserves_upstream_alias_and_tool_choice() {
        for protocol in [
            ProviderProtocol::Anthropic,
            ProviderProtocol::OpenAI,
            ProviderProtocol::OpenAIResponses,
        ] {
            let mut ep = endpoint(protocol, ContextMode::Standard, ThinkingMode::Passthrough);
            ep.routed_model = "gateway/xai/GROK-4.7[1m]".into();
            ep.upstream_model = "provider/opaque-model".into();
            for (req, purpose) in [
                (websearch_request(), RequestPurpose::WebSearch),
                (webfetch_request(), RequestPurpose::WebFetch),
            ] {
                assert!(server_retrieval_enabled(&ep, &req, purpose));
                let built = build_outbound(
                    &ep,
                    &req,
                    &[],
                    "POST",
                    "/v1/messages",
                    "k",
                    purpose,
                    None,
                    None,
                )
                .unwrap();
                let body: Value = serde_json::from_slice(&built.request.body).unwrap();
                assert_eq!(body["model"], "provider/opaque-model");
                match protocol {
                    ProviderProtocol::Anthropic => {
                        assert_eq!(body["tool_choice"], json!({"type":"any"}))
                    }
                    ProviderProtocol::OpenAI => assert_eq!(body["web_search_options"], json!({})),
                    ProviderProtocol::OpenAIResponses => {
                        assert_eq!(body["tools"], json!([{"type":"web_search"}]))
                    }
                    ProviderProtocol::Gemini => unreachable!(),
                }
            }
            assert!(!server_retrieval_enabled(
                &ep,
                &webfetch_request(),
                RequestPurpose::Standard
            ));
        }
    }

    #[test]
    fn gemini_native_path_and_auth_preserve_body() {
        let mut target = endpoint(
            ProviderProtocol::Gemini,
            ContextMode::Standard,
            ThinkingMode::Disabled,
        );
        target.base_url = "https://generativelanguage.googleapis.com/v1beta".into();
        target.routed_model = "gemini-2.5-pro".into();
        target.upstream_model = "gemini-2.5-flash".into();
        let body = br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}],"tools":[{"functionDeclarations":[]}]}"#;
        let request =
            RoutingRequest::from_value(&json!({"model":"gemini-2.5-pro","messages":[]})).unwrap();
        let built = build_outbound(
            &target,
            &request,
            &[
                ("user-agent".into(), "GeminiCLI/0.1".into()),
                ("x-goog-api-key".into(), "client-secret".into()),
            ],
            "POST",
            "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            "provider-secret",
            RequestPurpose::Standard,
            Some(PassthroughRequest {
                kind: PassthroughKind::GeminiGenerate,
                body: Bytes::copy_from_slice(body),
                content_type: Some("application/json"),
                stream: true,
            }),
            None,
        )
        .unwrap();
        assert_eq!(
            built.request.path_and_query,
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );
        assert_eq!(built.request.body.as_ref(), body);
        assert_eq!(header(&built, "user-agent"), vec!["GeminiCLI/0.1"]);
        assert!(
            built
                .request
                .headers
                .iter()
                .any(|(name, value)| name == "x-goog-api-key" && value == "provider-secret")
        );
        assert!(
            !built
                .request
                .headers
                .iter()
                .any(|(name, value)| name == "x-goog-api-key" && value == "client-secret")
        );
    }

    #[test]
    fn resource_content_passthrough_preserves_accept_and_omits_empty_content_type() {
        let ep = endpoint(
            ProviderProtocol::OpenAI,
            ContextMode::Standard,
            ThinkingMode::Disabled,
        );
        let build = build_outbound(
            &ep,
            &request("m"),
            &[("accept".into(), "video/mp4".into())],
            "GET",
            "/v1/videos/video_123/content?variant=video",
            "k",
            RequestPurpose::Standard,
            Some(PassthroughRequest {
                kind: PassthroughKind::Videos,
                body: Bytes::from_static(&[]),
                content_type: None,
                stream: false,
            }),
            None,
        )
        .unwrap();
        assert_eq!(
            build.request.path_and_query,
            "/v1/videos/video_123/content?variant=video"
        );
        assert_eq!(header(&build, "accept"), vec!["video/mp4"]);
        assert!(header(&build, "content-type").is_empty());
        assert_eq!(build.request.body.as_ref(), Vec::<u8>::new());
    }

    #[test]
    fn realtime_http_passthrough_preserves_sdp_accept_and_media_type() {
        let ep = endpoint(
            ProviderProtocol::OpenAI,
            ContextMode::Standard,
            ThinkingMode::Disabled,
        );
        let build = build_outbound(
            &ep,
            &request("gpt-realtime"),
            &[
                ("accept".into(), "application/sdp".into()),
                ("content-type".into(), "application/sdp".into()),
            ],
            "POST",
            "/v1/realtime/calls?model=gpt-realtime",
            "k",
            RequestPurpose::Standard,
            Some(PassthroughRequest {
                kind: PassthroughKind::Realtime,
                body: Bytes::from_static(b"v=0\r\n"),
                content_type: Some("application/sdp"),
                stream: false,
            }),
            None,
        )
        .unwrap();
        assert_eq!(header(&build, "accept"), vec!["application/sdp"]);
        assert_eq!(header(&build, "content-type"), vec!["application/sdp"]);
        assert_eq!(build.request.body.as_ref(), b"v=0\r\n");
    }

    #[test]
    fn realtime_query_model_follows_explicit_upstream_mapping() {
        let ep = endpoint(
            ProviderProtocol::OpenAI,
            ContextMode::Standard,
            ThinkingMode::Disabled,
        );
        let build = build_outbound(
            &ep,
            &request("gpt-realtime"),
            &[],
            "POST",
            "/v1/realtime/calls?model=gpt-realtime&voice=alloy",
            "k",
            RequestPurpose::Standard,
            Some(PassthroughRequest {
                kind: PassthroughKind::Realtime,
                body: Bytes::from_static(br#"{"session":{"model":"gpt-realtime"}}"#),
                content_type: Some("application/json"),
                stream: false,
            }),
            None,
        )
        .unwrap();
        assert_eq!(
            build.request.path_and_query,
            "/v1/realtime/calls?model=up-model&voice=alloy"
        );
        let leaked = build_outbound(
            &ep,
            &request("gpt-live-1-codex"),
            &[],
            "POST",
            "/v1/realtime?model=claude-fable-5",
            "k",
            RequestPurpose::Standard,
            Some(PassthroughRequest {
                kind: PassthroughKind::Realtime,
                body: Bytes::from_static(b"v=0\r\n"),
                content_type: Some("application/sdp"),
                stream: false,
            }),
            None,
        )
        .unwrap();
        assert_eq!(leaked.request.path_and_query, "/v1/realtime?model=up-model");
        let body: Value = serde_json::from_slice(&build.request.body).unwrap();
        assert_eq!(body["session"]["model"], "up-model");
    }

    #[test]
    fn realtime_query_rewrite_handles_encoded_duplicate_and_malformed_keys() {
        assert_eq!(
            rewrite_realtime_model_query(
                "/v1/realtime?MODEL=old&voice=alloy&m%6fdel=old2",
                "client",
                "upstream",
            ),
            "/v1/realtime?MODEL=upstream&voice=alloy&m%6fdel=upstream"
        );
        // A malformed escape is not a model key and must remain byte-for-byte
        // unchanged along with all unrelated query parameters.
        assert_eq!(
            rewrite_realtime_model_query("/v1/realtime?m%6odel=old&trace=1", "client", "upstream",),
            "/v1/realtime?m%6odel=old&trace=1"
        );
        assert_eq!(
            rewrite_realtime_model_query(
                "/v1/realtime?model=upstream&model=old",
                "client",
                "upstream",
            ),
            "/v1/realtime?model=upstream&model=upstream"
        );
    }

    #[test]
    fn codex_wham_call_paths_normalize_only_the_call_family() {
        for prefix in ["/wham/realtime/calls", "/backend-api/wham/realtime/calls"] {
            assert_eq!(
                realtime_resource_path(
                    "/proxy/v1",
                    &format!("{prefix}?intent=quicksilver&architecture=avas&trace=a%2Bb")
                ),
                "/proxy/v1/realtime/calls?intent=quicksilver&architecture=avas&trace=a%2Bb"
            );
            assert_eq!(
                realtime_resource_path("", &format!("{prefix}/rtc_1/hangup")),
                "/v1/realtime/calls/rtc_1/hangup"
            );
            assert_eq!(
                realtime_resource_path("", &format!("{prefix}-other")),
                format!("{prefix}-other")
            );
        }
        assert_eq!(
            realtime_resource_path("", "/wham/realtime/sessions"),
            "/wham/realtime/sessions"
        );
        assert_eq!(
            realtime_resource_path("/v1", "/v1/live/rtc_1"),
            "/v1/live/rtc_1"
        );
    }

    #[test]
    fn websocket_sideband_query_strips_http_only_quicksilver_markers() {
        assert_eq!(
            strip_codex_live_query(
                "/v1/realtime?model=gpt-live-1-codex&intent=quicksilver&architecture=avas&trace=1",
            ),
            "/v1/realtime?model=gpt-live-1-codex&trace=1"
        );
        assert_eq!(
            strip_codex_live_query("/v1/realtime?architecture=avas"),
            "/v1/realtime"
        );
    }

    #[test]
    fn raw_passthrough_does_not_guess_json_without_content_type() {
        let ep = endpoint(
            ProviderProtocol::OpenAI,
            ContextMode::Standard,
            ThinkingMode::Disabled,
        );
        let raw = br#"{"model":"m","signed":"  keep spacing  "}"#;
        let build = build_outbound(
            &ep,
            &request("m"),
            &[],
            "POST",
            "/vendor/request",
            "k",
            RequestPurpose::Standard,
            Some(PassthroughRequest {
                kind: PassthroughKind::Raw,
                body: Bytes::copy_from_slice(raw),
                content_type: None,
                stream: false,
            }),
            None,
        )
        .unwrap();
        assert_eq!(build.request.body.as_ref(), raw);
        assert!(header(&build, "content-type").is_empty());
    }

    #[test]
    fn raw_passthrough_preserves_duplicate_forwardable_headers() {
        let ep = endpoint(
            ProviderProtocol::OpenAI,
            ContextMode::Standard,
            ThinkingMode::Disabled,
        );
        let build = build_outbound(
            &ep,
            &request("m"),
            &[
                ("Connection".into(), "X-Hop-Secret, x-other".into()),
                ("x-hop-secret".into(), "synthetic-hop-only".into()),
                ("X-Other".into(), "synthetic-other".into()),
                ("Accept".into(), "application/vnd.one".into()),
                ("accept".into(), "application/vnd.two".into()),
                ("X-Vendor-Signature".into(), "sig-a".into()),
                ("x-vendor-signature".into(), "sig-b".into()),
                ("Host".into(), "client.invalid".into()),
            ],
            "POST",
            "/vendor/request",
            "k",
            RequestPurpose::Standard,
            Some(PassthroughRequest {
                kind: PassthroughKind::Raw,
                body: Bytes::from_static(b"payload"),
                content_type: None,
                stream: false,
            }),
            None,
        )
        .unwrap();
        assert_eq!(
            header(&build, "accept"),
            vec!["application/vnd.one", "application/vnd.two"]
        );
        assert_eq!(header(&build, "x-vendor-signature"), vec!["sig-a", "sig-b"]);
        assert!(header(&build, "host").is_empty());
        assert!(
            !build.request.headers.iter().any(|(name, _)| [
                "x-hop-secret",
                "x-other",
                "connection"
            ]
            .contains(&name.as_str()))
        );
    }

    #[test]
    fn anthropic_path_joins_base_path() {
        let mut ep = endpoint(
            ProviderProtocol::Anthropic,
            ContextMode::Standard,
            ThinkingMode::Disabled,
        );
        ep.base_url = "https://coding.dashscope.aliyuncs.com/apps/anthropic".into();
        let build = build_outbound(
            &ep,
            &request("m"),
            &[],
            "POST",
            "/v1/messages?beta=true",
            "k",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            build.request.path_and_query,
            "/apps/anthropic/v1/messages?beta=true"
        );
    }

    // 保证 RoutePlanner 类型在本 crate 可见(联动编译检查)。
    #[allow(dead_code)]
    fn _planner_visible(_: RoutePlanner) {}

    #[test]
    fn native_responses_passthrough_strips_sumpter_reasoning_envelopes() {
        let ep = endpoint(
            ProviderProtocol::OpenAIResponses,
            ContextMode::Standard,
            ThinkingMode::Passthrough,
        );
        let raw_payload = json!({
            "model": "gpt-5",
            "input": [
                {
                    "type": "reasoning",
                    "id": "rs_1",
                    "summary": [],
                    "encrypted_content": "sumpter.v1.{\"thinking\":\"secret\",\"signature\":\"sig\"}"
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "continue"}]
                }
            ]
        });
        let raw_bytes = Bytes::from(serde_json::to_vec(&raw_payload).unwrap());
        let build = build_outbound(
            &ep,
            &request("gpt-5"),
            &[],
            "POST",
            "/v1/responses",
            "k",
            RequestPurpose::Standard,
            Some(PassthroughRequest {
                kind: PassthroughKind::Responses,
                body: raw_bytes,
                content_type: Some("application/json"),
                stream: false,
            }),
            None,
        )
        .unwrap();
        let forwarded: Value = serde_json::from_slice(&build.request.body).unwrap();
        let input = forwarded["input"].as_array().unwrap();
        assert_eq!(input.len(), 1);
        assert_eq!(input[0]["type"], "message");
    }

    #[test]
    fn anthropic_thinking_disabled_sanitizes_history_blocks() {
        let ep = endpoint(
            ProviderProtocol::Anthropic,
            ContextMode::Standard,
            ThinkingMode::Disabled,
        );
        let req = RoutingRequest::from_value(&json!({
            "model": "claude-sonnet-4-6",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "inner", "signature": "sig-valid"},
                    {"type": "redacted_thinking", "data": "cipher"},
                    {"type": "text", "text": "hello"}
                ]}
            ]
        }))
        .unwrap();
        let build = build_outbound(
            &ep,
            &req,
            &[],
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        let forwarded: Value = serde_json::from_slice(&build.request.body).unwrap();
        assert_eq!(
            forwarded["messages"][1]["content"],
            json!([{"type": "text", "text": "hello"}])
        );
    }

    #[test]
    fn anthropic_body_strips_internal_reasoning_summary_and_verbosity() {
        let ep = endpoint(
            ProviderProtocol::Anthropic,
            ContextMode::Standard,
            ThinkingMode::Passthrough,
        );
        let req = RoutingRequest::from_value(&json!({
            "model": "claude-sonnet-4-6",
            "messages": [{"role": "user", "content": "hi"}],
            "_sumpter_reasoning_summary": "detailed",
            "output_config": {"effort": "high", "verbosity": "low"}
        }))
        .unwrap();
        let build = build_outbound(
            &ep,
            &req,
            &[],
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        let forwarded: Value = serde_json::from_slice(&build.request.body).unwrap();
        assert!(forwarded.get("_sumpter_reasoning_summary").is_none());
        assert_eq!(forwarded["output_config"], json!({"effort": "high"}));

        let verbosity_only = RoutingRequest::from_value(&json!({
            "model": "claude-sonnet-4-6",
            "messages": [{"role": "user", "content": "hi"}],
            "output_config": {"verbosity": "low"}
        }))
        .unwrap();
        let build_only = build_outbound(
            &ep,
            &verbosity_only,
            &[],
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        let forwarded_only: Value = serde_json::from_slice(&build_only.request.body).unwrap();
        assert!(forwarded_only.get("output_config").is_none());
    }

    #[test]
    fn endpoint_proxy_url_and_custom_headers_propagate_safely() {
        let mut ep = endpoint(
            ProviderProtocol::Anthropic,
            ContextMode::Standard,
            ThinkingMode::Passthrough,
        );
        ep.proxy_url = "socks5h://127.0.0.1:1080".into();
        ep.custom_headers
            .insert("X-Org-Id".into(), "team-42".into());
        ep.custom_headers
            .insert("Host".into(), "hijack.invalid".into());
        ep.custom_headers
            .insert("X-Bad".into(), "line\nbreak".into());

        let build = build_outbound(
            &ep,
            &request("claude-sonnet-4-6"),
            &[("x-org-id".into(), "stale".into())],
            "POST",
            "/v1/messages",
            "k",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        assert_eq!(build.request.proxy_url, "socks5h://127.0.0.1:1080");
        let org_headers: Vec<&str> = build
            .request
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("x-org-id"))
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(org_headers, vec!["team-42"]);
        assert!(
            !build
                .request
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("host"))
        );
        assert!(
            !build
                .request
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("x-bad"))
        );
    }

    #[test]
    fn proxy_privacy_and_foreign_protocol_headers_are_isolated() {
        let ep = endpoint(
            ProviderProtocol::OpenAIResponses,
            ContextMode::Standard,
            ThinkingMode::Passthrough,
        );
        let request = RoutingRequest::from_value(
            &json!({"model": "claude-sonnet-4-6", "messages": [{"role": "user", "content": "hi"}]}),
        )
        .unwrap();
        let built = build_outbound(
            &ep,
            &request,
            &[
                ("user-agent".into(), "claude-cli/2.1".into()),
                ("anthropic-version".into(), "2023-06-01".into()),
                ("anthropic-beta".into(), "oauth-2025-04-20,foo".into()),
                ("x-stainless-lang".into(), "js".into()),
                ("x-forwarded-for".into(), "1.2.3.4".into()),
                ("cf-connecting-ip".into(), "1.2.3.4".into()),
                ("origin".into(), "https://evil.invalid".into()),
                ("cookie".into(), "biz=1".into()),
            ],
            "POST",
            "/v1/messages",
            "sk-provider",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        for forbidden in [
            "anthropic-version",
            "anthropic-beta",
            "x-stainless-lang",
            "x-forwarded-for",
            "cf-connecting-ip",
            "origin",
            "cookie",
        ] {
            assert!(
                header(&built, forbidden).is_empty(),
                "header {forbidden} should be stripped on bridged OpenAIResponses request"
            );
        }
        assert_eq!(header(&built, "user-agent"), vec!["claude-cli/2.1"]);
    }

    #[test]
    fn anthropic_beta_strips_oauth_and_merges_duplicate_headers() {
        let ep = endpoint(
            ProviderProtocol::Anthropic,
            ContextMode::Standard,
            ThinkingMode::Passthrough,
        );
        let request = RoutingRequest::from_value(
            &json!({"model": "claude-sonnet-4-6", "messages": [{"role": "user", "content": "hi"}]}),
        )
        .unwrap();
        let built = build_outbound(
            &ep,
            &request,
            &[
                ("anthropic-beta".into(), "oauth-2025-04-20,beta-one".into()),
                ("anthropic-beta".into(), "beta-two".into()),
            ],
            "POST",
            "/v1/messages",
            "sk-provider",
            RequestPurpose::Standard,
            None,
            None,
        )
        .unwrap();
        let beta = header(&built, "anthropic-beta").join(",");
        assert!(!beta.contains("oauth-2025-04-20"));
        assert!(beta.contains("beta-one"));
        assert!(beta.contains("beta-two"));
    }

    #[test]
    fn native_responses_passthrough_strips_synthetic_rs_resp_items() {
        let ep = endpoint(
            ProviderProtocol::OpenAIResponses,
            ContextMode::Standard,
            ThinkingMode::Passthrough,
        );
        let raw = serde_json::to_vec(&json!({
            "model": "gpt-5",
            "input": [
                {"type": "reasoning", "id": "rs_resp_only_summary", "summary": [{"type": "summary_text", "text": "s"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
            ]
        }))
        .unwrap();
        let request =
            RoutingRequest::from_value(&json!({"model": "gpt-5", "messages": []})).unwrap();
        let built = build_outbound(
            &ep,
            &request,
            &[],
            "POST",
            "/v1/responses",
            "sk-provider",
            RequestPurpose::Standard,
            Some(PassthroughRequest {
                kind: PassthroughKind::Responses,
                body: Bytes::from(raw),
                content_type: Some("application/json"),
                stream: true,
            }),
            None,
        )
        .unwrap();
        let out: Value = serde_json::from_slice(&built.request.body).unwrap();
        let input = out["input"].as_array().unwrap();
        assert_eq!(input.len(), 1);
        assert_eq!(input[0]["type"], "message");
    }
}
