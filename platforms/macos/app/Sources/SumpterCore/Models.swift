import Foundation
import Network

public enum ProviderProtocol: String, Codable, Sendable, CaseIterable {
    case anthropic
    case openai
    /// OpenAI Responses API(/v1/responses)——2025 起的官方主力端点,codex 系列仅此可用。
    /// `openai` 保留为 chat/completions(vLLM/Ollama 等兼容生态的事实标准)。
    case openaiResponses = "openai-responses"
    case gemini
}

/// 入口在配置文件中声明的协议能力模式。`auto` 不是可发送给上游的真实协议，
/// 它会在每次路由时解析为当前请求的 SourceFormat（或分流规则显式指定的目标协议）。
public enum EndpointProtocolMode: String, Codable, Sendable, CaseIterable {
    case auto
    case anthropic
    case openai
    case openaiResponses = "openai-responses"
    case gemini

    public var fixedProtocol: ProviderProtocol? {
        switch self {
        case .auto:
            nil
        case .anthropic:
            .anthropic
        case .openai:
            .openai
        case .openaiResponses:
            .openaiResponses
        case .gemini:
            .gemini
        }
    }

    /// 把入口配置模式解析成一次请求实际使用的 TargetFormat。
    /// 分流规则指定目标协议时，固定协议入口必须与其完全一致；Auto 可解析为任意真实协议。
    public func resolve(sourceFormat: ProviderProtocol, targetOverride: ProviderProtocol? = nil) -> ProviderProtocol? {
        if let targetOverride {
            return self == .auto || fixedProtocol == targetOverride ? targetOverride : nil
        }
        return fixedProtocol ?? sourceFormat
    }

    public var displayName: String {
        switch self {
        case .auto:
            "自动（四协议）"
        case .anthropic:
            "Anthropic"
        case .openai:
            "OpenAI Chat"
        case .openaiResponses:
            "OpenAI Responses"
        case .gemini:
            "Gemini Developer API"
        }
    }
}

public enum UserAgentMode: String, Codable, Sendable, Hashable {
    case auto
    case forced = "override"
}

public struct UserAgentRule: Codable, Equatable, Sendable, Hashable {
    public var mode: UserAgentMode
    public var value: String
    public init(mode: UserAgentMode = .auto, value: String = "") {
        self.mode = mode
        self.value = value
    }

    enum CodingKeys: String, CodingKey { case mode, value }

    public init(from decoder: Decoder) throws {
        let keyed = try decoder.container(keyedBy: CodingKeys.self)
        mode = try keyed.decodeIfPresent(UserAgentMode.self, forKey: .mode) ?? .auto
        value = try keyed.decodeIfPresent(String.self, forKey: .value) ?? ""
        try validate()
    }

    public func encode(to encoder: Encoder) throws {
        try validate()
        var keyed = encoder.container(keyedBy: CodingKeys.self)
        try keyed.encode(mode, forKey: .mode)
        if !value.isEmpty { try keyed.encode(value, forKey: .value) }
    }

    public func validate() throws {
        guard value.utf8.count <= 512 else {
            throw UserAgentValidationError.invalid("UA 不能超过 512 字节")
        }
        guard !value.utf8.contains(where: { $0 < 32 || $0 == 127 }) else {
            throw UserAgentValidationError.invalid("UA 不能包含换行或控制字符")
        }
    }
}

public enum UserAgentValidationError: Error, LocalizedError {
    case invalid(String)
    public var errorDescription: String? {
        if case .invalid(let message) = self { return message }
        return nil
    }
}

public enum EndpointNetworkValidationError: Error, LocalizedError, Sendable {
    case invalidProxyURL(String)
    case invalidCustomHeaders(String)

    public var errorDescription: String? {
        switch self {
        case .invalidProxyURL(let message), .invalidCustomHeaders(let message):
            return message
        }
    }
}

public struct UserAgentSettings: Codable, Equatable, Sendable, Hashable {
    public var anthropic: UserAgentRule
    public var openai: UserAgentRule
    public var gemini: UserAgentRule

    public init(anthropic: UserAgentRule = UserAgentRule(), openai: UserAgentRule = UserAgentRule(), gemini: UserAgentRule = UserAgentRule()) {
        self.anthropic = anthropic
        self.openai = openai
        self.gemini = gemini
    }

    enum CodingKeys: String, CodingKey { case anthropic, openai, gemini }

    public init(from decoder: Decoder) throws {
        let keyed = try decoder.container(keyedBy: CodingKeys.self)
        anthropic = try keyed.decodeIfPresent(UserAgentRule.self, forKey: .anthropic) ?? UserAgentRule()
        openai = try keyed.decodeIfPresent(UserAgentRule.self, forKey: .openai) ?? UserAgentRule()
        gemini = try keyed.decodeIfPresent(UserAgentRule.self, forKey: .gemini) ?? UserAgentRule()
    }

    public func encode(to encoder: Encoder) throws {
        var keyed = encoder.container(keyedBy: CodingKeys.self)
        if anthropic != UserAgentRule() { try keyed.encode(anthropic, forKey: .anthropic) }
        if openai != UserAgentRule() { try keyed.encode(openai, forKey: .openai) }
        if gemini != UserAgentRule() { try keyed.encode(gemini, forKey: .gemini) }
    }

    public func validated() throws -> Self {
        for (name, rule) in [("Anthropic", anthropic), ("OpenAI", openai), ("Gemini", gemini)] {
            do { try rule.validate() }
            catch { throw UserAgentValidationError.invalid("\(name)：\(error.localizedDescription)") }
        }
        return Self(
            anthropic: UserAgentRule(mode: anthropic.mode, value: anthropic.value.trimmingCharacters(in: .whitespacesAndNewlines)),
            openai: UserAgentRule(mode: openai.mode, value: openai.value.trimmingCharacters(in: .whitespacesAndNewlines)),
            gemini: UserAgentRule(mode: gemini.mode, value: gemini.value.trimmingCharacters(in: .whitespacesAndNewlines))
        )
    }

    public var summary: String {
        [("Anthropic", anthropic), ("OpenAI", openai), ("Gemini", gemini)].map { name, rule in
            let state = rule.mode == .forced ? (rule.value.isEmpty ? "强覆盖（默认）" : "强覆盖") : (rule.value.isEmpty ? "默认" : "自动")
            return "\(name) \(state)"
        }.joined(separator: " · ")
    }

    public func probeUserAgents(protocolMode: EndpointProtocolMode) -> [String] {
        let protocols = protocolMode.fixedProtocol.map { [$0] } ?? ProviderProtocol.allCases
        var agents: [String] = []
        for proto in protocols {
            let rule: UserAgentRule
            switch proto {
            case .anthropic: rule = anthropic
            case .openai, .openaiResponses: rule = openai
            case .gemini: rule = gemini
            }
            let value = rule.value.trimmingCharacters(in: .whitespacesAndNewlines)
            let fallback: String
            switch proto {
            case .anthropic:
                fallback = "claude-cli/2.1.220 (external, cli)"
            case .openai, .openaiResponses:
                fallback = "codex_cli_rs/0.5.0"
            case .gemini:
                fallback = "google-genai-sdk/1.82.0 gl-go/go1.28-20261207-RC00 cl/1038649476 +747bcf6f41 X:fieldtrack,boringcrypto,nogolistexportnewformat,noruntimecgopurego"
            }
            let agent = value.isEmpty ? fallback : value
            if !agents.contains(agent) { agents.append(agent) }
        }
        return agents
    }
}

/// 仅用于读取 schema v3-v5 的 legacy migration；新配置不编码池角色。
@available(*, deprecated, message: "Provider 池已由扁平 endpoints 取代，仅兼容迁移读取")
public enum PoolRole: String, Codable, Sendable, CaseIterable {
    case primary
    case fallback
    case custom
}

public enum ThinkingMode: String, Codable, Sendable, CaseIterable {
    case disabled
    case passthrough
    case adaptive
}

/// CPA / CLIProxyAPI 兼容的 reasoning effort 档位(模型名后缀 `model(high)`)。
/// 对齐 Rust `ReasoningEffort`，包含 Codex 扩展档位。
public struct ReasoningEffort: RawRepresentable, Codable, Hashable, Sendable, CaseIterable {
    public let rawValue: String

    public init?(rawValue: String) {
        guard rawValue.utf8.count <= 32, rawValue.range(of: #"^[a-zA-Z0-9][a-zA-Z0-9_.-]*\z"#, options: .regularExpression) != nil else { return nil }
        self.rawValue = rawValue.lowercased()
    }

    public init(from decoder: Decoder) throws {
        let value = try decoder.singleValueContainer()
        guard let level = Self(rawValue: try value.decode(String.self)) else {
            throw DecodingError.dataCorruptedError(in: value, debugDescription: "无效的推理档位")
        }
        self = level
    }

    public func encode(to encoder: Encoder) throws {
        var value = encoder.singleValueContainer()
        try value.encode(rawValue)
    }

    public static let none = Self(rawValue: "none")!
    public static let auto = Self(rawValue: "auto")!
    public static let minimal = Self(rawValue: "minimal")!
    public static let low = Self(rawValue: "low")!
    public static let medium = Self(rawValue: "medium")!
    public static let high = Self(rawValue: "high")!
    public static let xhigh = Self(rawValue: "xhigh")!
    public static let max = Self(rawValue: "max")!
    public static let ultra = Self(rawValue: "ultra")!
    public static let persistent = Self(rawValue: "persistent")!

    public static let allCases: [Self] = [.none, .auto, .minimal, .low, .medium, .high, .xhigh, .max, .ultra, .persistent]
    public var displayName: String {
        ["none": "关闭推理", "auto": "自动", "minimal": "最低", "low": "低", "medium": "中", "high": "高",
         "xhigh": "很高", "max": "最高", "ultra": "极致", "persistent": "持续工作"][rawValue] ?? rawValue
    }
}

public enum ContextMode: String, Codable, Sendable, CaseIterable {
    case standard
    case oneMillion
    case strip

    public var displayName: String {
        switch self {
        case .standard:
            "透传"
        case .oneMillion:
            "1M 上下文"
        case .strip:
            "剥离 1M"
        }
    }
}

public let anthropicContext1MBeta = "context-1m-2025-08-07"

/// 客户端模型匹配规则:精确名或 `claude-opus-*` 这种前缀通配。配置里就是一个裸字符串。
public struct ModelPattern: Codable, Equatable, Hashable, Sendable, ExpressibleByStringLiteral {
    public var rawValue: String

    public init(_ rawValue: String) {
        self.rawValue = rawValue.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    public init(stringLiteral value: StringLiteralType) {
        self.init(value)
    }

    public init(from decoder: Decoder) throws {
        self.init(try decoder.singleValueContainer().decode(String.self))
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.singleValueContainer()
        try container.encode(rawValue)
    }

    public func matches(_ model: String) -> Bool {
        let cleanedModel = ModelName.clean(model)
        let pattern = ModelName.clean(rawValue)
        guard !pattern.isEmpty else {
            return false
        }
        if pattern.hasSuffix("*") {
            return cleanedModel.hasPrefix(String(pattern.dropLast()))
        }
        return cleanedModel == pattern
    }
}

public struct InboundTokenIdentity: Codable, Equatable, Sendable {
    public var id: String
    public var name: String
}

public struct InboundTokenConfig: Codable, Equatable, Sendable, Identifiable {
    public var id: String
    public var name: String
    public var enabled: Bool
    public var token: String

    public init(id: String = UUID().uuidString, name: String, enabled: Bool = true, token: String = "") {
        self.id = id; self.name = name; self.enabled = enabled; self.token = token
    }

    enum CodingKeys: String, CodingKey { case id, name, enabled, token }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        name = try c.decode(String.self, forKey: .name)
        enabled = try c.decodeIfPresent(Bool.self, forKey: .enabled) ?? true
        token = try c.decodeIfPresent(String.self, forKey: .token) ?? ""
    }
}

public struct ListenerTLSConfig: Codable, Equatable, Sendable {
    public var enabled: Bool
    public var port: Int
    public var certificatePath: String
    public var privateKeyPath: String

    public init(enabled: Bool = false, port: Int = 57_880, certificatePath: String = "", privateKeyPath: String = "") {
        self.enabled = enabled
        self.port = port
        self.certificatePath = certificatePath
        self.privateKeyPath = privateKeyPath
    }

    enum CodingKeys: String, CodingKey { case enabled, port, certificatePath, privateKeyPath }

    public init(from decoder: Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        enabled = try values.decodeIfPresent(Bool.self, forKey: .enabled) ?? false
        port = try values.decodeIfPresent(Int.self, forKey: .port) ?? 57_880
        certificatePath = try values.decodeIfPresent(String.self, forKey: .certificatePath) ?? ""
        privateKeyPath = try values.decodeIfPresent(String.self, forKey: .privateKeyPath) ?? ""
    }
}

public struct ListenerConfig: Codable, Equatable, Sendable {
    public var clientIdentity: ClientIdentitySettings?
    public var tls: ListenerTLSConfig?
    public var httpsPort: Int? { tls?.enabled == true ? tls?.port : nil }

    /// 监听绑定目标（host / port / tls）是否相同；仅鉴权 Token、CIDR 或客户端识别变更时无需重启 sidecar。
    public func hasSameBindTarget(as other: ListenerConfig) -> Bool {
        host == other.host && port == other.port && tls == other.tls
    }
    public var host: String
    public var port: Int
    public var allowedCIDRs: [String]
    /// 入站 Auth Token;空 = 不校验(仅环回可达时的默认状态)。
    public var authToken: String
    public var authTokenName: String
    public var authTokenEnabled: Bool
    public var authTokens: [InboundTokenConfig]
    /// 已知反向代理 IP / CIDR。只用于 `X-Forwarded-For` 链的跳过判断;事件源 IP
    /// 按 X-Real-IP、X-Forwarded-For、TCP 对端取第一个合法值,不以此为前置条件。
    /// 鉴权与 allowedCIDRs 仍看 TCP 对端。空 = 链取最左侧。
    public var trustedProxyCIDRs: [String]

    enum CodingKeys: String, CodingKey {
        case tls, clientIdentity
        case host
        case port
        case allowedCIDRs
        case authToken, authTokenName, authTokenEnabled, authTokens
        case trustedProxyCIDRs
    }

    public init(
        host: String = "127.0.0.1",
        port: Int = 57_878,
        allowedCIDRs: [String] = [],
        authToken: String = "",
        authTokenName: String = "默认 Token",
        authTokenEnabled: Bool = true,
        authTokens: [InboundTokenConfig] = [],
        trustedProxyCIDRs: [String] = [],
        tls: ListenerTLSConfig? = nil,
        clientIdentity: ClientIdentitySettings? = nil
    ) {
        self.host = host
        self.port = port
        self.allowedCIDRs = allowedCIDRs
        self.authToken = authToken
        self.authTokenName = authTokenName
        self.authTokenEnabled = authTokenEnabled
        self.authTokens = authTokens
        self.trustedProxyCIDRs = trustedProxyCIDRs
        self.tls = tls
        self.clientIdentity = clientIdentity
    }

    public init(from decoder: Decoder) throws {
        let keyed = try decoder.container(keyedBy: CodingKeys.self)
        host = try keyed.decodeIfPresent(String.self, forKey: .host) ?? "127.0.0.1"
        port = try keyed.decodeIfPresent(Int.self, forKey: .port) ?? 57_878
        allowedCIDRs = try keyed.decodeIfPresent([String].self, forKey: .allowedCIDRs) ?? []
        authToken = try keyed.decodeIfPresent(String.self, forKey: .authToken) ?? ""
        authTokenName = try keyed.decodeIfPresent(String.self, forKey: .authTokenName) ?? "默认 Token"
        authTokenEnabled = try keyed.decodeIfPresent(Bool.self, forKey: .authTokenEnabled) ?? true
        authTokens = try keyed.decodeIfPresent([InboundTokenConfig].self, forKey: .authTokens) ?? []
        trustedProxyCIDRs = try keyed.decodeIfPresent([String].self, forKey: .trustedProxyCIDRs) ?? []
        tls = try keyed.decodeIfPresent(ListenerTLSConfig.self, forKey: .tls)
        clientIdentity = try keyed.decodeIfPresent(ClientIdentitySettings.self, forKey: .clientIdentity)
    }

    public func validateTLS() throws {
        guard let tls, tls.enabled else { return }
        guard (1...65535).contains(tls.port), tls.port != port else {
            throw NSError(domain: "Sumpter.ListenerTLS", code: 1,
                          userInfo: [NSLocalizedDescriptionKey: "HTTPS 端口必须为 1...65535，且不能与 HTTP 端口相同"])
        }
        for (name, path) in [("证书链", tls.certificatePath), ("私钥", tls.privateKeyPath)] {
            guard (path as NSString).isAbsolutePath,
                  path == path.trimmingCharacters(in: .whitespacesAndNewlines),
                  path.utf8.count <= 4096,
                  !path.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else {
                throw NSError(domain: "Sumpter.ListenerTLS", code: 1,
                              userInfo: [NSLocalizedDescriptionKey: "HTTPS \(name)必须填写绝对文件路径"])
            }
        }
    }

    public func validateInboundTokens() throws {
        try clientIdentity?.validate()
        func validName(_ value: String) -> Bool {
            !value.isEmpty && value == value.trimmingCharacters(in: .whitespacesAndNewlines)
                && value.utf8.count <= 128 && !value.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains)
        }
        func invalid(_ message: String) -> NSError {
            NSError(domain: "Sumpter.InboundTokens", code: 1, userInfo: [NSLocalizedDescriptionKey: message])
        }
        guard validName(authTokenName) else { throw invalid("默认 Token 名称无效") }
        guard authTokens.count <= 128 else { throw invalid("入站 Token 最多 128 个") }
        var ids = Set<String>()
        var secrets = Set(authToken.isEmpty ? [] : [authToken])
        for entry in authTokens {
            guard !entry.id.isEmpty, entry.id.utf8.count <= 128,
                  entry.id.utf8.allSatisfy({ (48...57).contains($0) || (65...90).contains($0) || (97...122).contains($0) || $0 == 45 || $0 == 95 }),
                  !["legacy", "unrecorded"].contains(entry.id), ids.insert(entry.id).inserted else { throw invalid("入站 Token ID 无效或重复") }
            guard validName(entry.name) else { throw invalid("Token 名称不能为空、含控制字符或超过 128 字节") }
            guard (16...512).contains(entry.token.utf8.count), entry.token.utf8.allSatisfy({ (33...126).contains($0) }) else { throw invalid("Token 必须为 16–512 个可见 ASCII 字符，不能包含空格") }
            guard secrets.insert(entry.token).inserted else { throw invalid("Token 凭据不能重复") }
        }
    }

    /// Legacy identity stays stable when shown in the same editor as named tokens.
    public var editableInboundTokens: [InboundTokenConfig] {
        (authToken.isEmpty ? [] : [InboundTokenConfig(id: "legacy", name: authTokenName, enabled: authTokenEnabled, token: authToken)]) + authTokens
    }

    public mutating func setEditableInboundTokens(_ entries: [InboundTokenConfig]) throws {
        guard entries.filter({ $0.id == "legacy" }).count <= 1, entries.allSatisfy({ !$0.token.isEmpty }) else {
            throw NSError(domain: "Sumpter.InboundTokens", code: 1, userInfo: [NSLocalizedDescriptionKey: "Token 不能为空；要移除凭据，请使用删除"])
        }
        var draft = self
        let legacy = entries.first { $0.id == "legacy" }
        draft.authToken = legacy?.token ?? ""
        if let legacy {
            draft.authTokenName = legacy.name.trimmingCharacters(in: .whitespacesAndNewlines)
            draft.authTokenEnabled = legacy.enabled
        }
        draft.authTokens = entries.filter { $0.id != "legacy" }.map { entry in
            var entry = entry
            entry.name = entry.name.trimmingCharacters(in: .whitespacesAndNewlines)
            return entry
        }
        try draft.validateInboundTokens()
        self = draft
    }

    public var hasInboundAuth: Bool {
        !authToken.isEmpty || !authTokens.isEmpty
    }
}

/// 转发与重试参数,全局单份(旧版每个池各存一份但必须一致)。
public struct RetryPolicy: Codable, Equatable, Sendable {
    /// 单次上游等待响应头的截止秒数；nil 不设截止，超时仍按重试策略处理。
    public var responseTimeoutSeconds: Double?
    /// 流式响应两次吐字之间的最长间隔;nil = 允许无限空闲。
    public var streamIdleTimeoutSeconds: Double?
    /// HTTP 200 Responses SSE 输出前暂时性错误的入口内额外重试次数。
    public var maxStreamErrorRetries: Int
    /// 流错误重试耗尽后是否切换入口；默认关闭。
    public var failoverOnStreamError: Bool
    /// 单个入口收到 HTTP 500 后的额外重试次数;0 = 不在该入口重试。
    public var max500Retries: Int
    /// 当前入口 HTTP 500 重试耗尽后是否切换到下一个入口。
    public var failoverOn500: Bool
    /// 最终失败响应中可透传的 retry_delay 秒数;nil = 未配置。
    public var retryDelaySeconds: Double?
    /// 是否把 retry_delay 与 Retry-After 透传给客户端。
    public var passThroughRetryDelay: Bool
    /// 整轮失败全部为上游 429/503 时持续指数退避重试且不透传，忽略轮数、时长与总尝试上限。
    public var retryRateLimitUntilAvailable: Bool
    /// 所有可重试状态与首响应前网络故障的最大轮数;0 = 不限轮数。
    public var maxDeferredRounds: Int
    /// 所有可重试状态与首响应前网络故障的跨轮总上限秒数;0 = 不限。
    public var maxRetryDurationSeconds: Double
    /// 同一次请求中当前粘性调度组在非 500 可重试故障后的额外尝试次数;0 = 首次失败后立即切换。
    public var sessionStickyRetries: Int
    /// 下面两组状态码不可配,不进配置文件。
    public var retryableStatusCodes: Set<Int>
    public var deferredStatusCodes: Set<Int>

    enum CodingKeys: String, CodingKey {
        case responseTimeoutSeconds
        case streamIdleTimeoutSeconds
        case maxStreamErrorRetries
        case failoverOnStreamError
        case max500Retries
        case failoverOn500
        case retryDelaySeconds
        case passThroughRetryDelay
        case retryRateLimitUntilAvailable
        case maxDeferredRounds
        case maxRetryDurationSeconds
        case sessionStickyRetries
    }

    public init(
        responseTimeoutSeconds: Double? = nil,
        streamIdleTimeoutSeconds: Double? = nil,
        maxStreamErrorRetries: Int = 0,
        failoverOnStreamError: Bool = false,
        max500Retries: Int = 0,
        failoverOn500: Bool = true,
        retryDelaySeconds: Double? = nil,
        passThroughRetryDelay: Bool = true,
        retryRateLimitUntilAvailable: Bool = false,
        maxDeferredRounds: Int = 0,
        maxRetryDurationSeconds: Double = 0,
        sessionStickyRetries: Int = 2,
        retryableStatusCodes: Set<Int> = [401, 402, 403, 429, 502, 503, 504, 520, 521, 522, 523, 524, 525, 526, 527, 529, 530],
        deferredStatusCodes: Set<Int> = [401, 402, 403, 429, 502, 503, 504, 520, 521, 522, 523, 524, 525, 526, 527, 529, 530]
    ) {
        self.responseTimeoutSeconds = responseTimeoutSeconds
        self.streamIdleTimeoutSeconds = streamIdleTimeoutSeconds
        self.maxStreamErrorRetries = max(0, maxStreamErrorRetries)
        self.failoverOnStreamError = failoverOnStreamError
        self.max500Retries = max(0, max500Retries)
        self.failoverOn500 = failoverOn500
        self.retryDelaySeconds = retryDelaySeconds
        self.passThroughRetryDelay = passThroughRetryDelay
        self.retryRateLimitUntilAvailable = retryRateLimitUntilAvailable
        self.maxDeferredRounds = max(0, maxDeferredRounds)
        self.maxRetryDurationSeconds = max(0, maxRetryDurationSeconds)
        self.sessionStickyRetries = max(0, sessionStickyRetries)
        self.retryableStatusCodes = retryableStatusCodes
        self.deferredStatusCodes = deferredStatusCodes
    }

    public init(from decoder: Decoder) throws {
        let keyed = try decoder.container(keyedBy: CodingKeys.self)
        self.init(
            responseTimeoutSeconds: try keyed.decodeIfPresent(Double.self, forKey: .responseTimeoutSeconds),
            streamIdleTimeoutSeconds: try keyed.decodeIfPresent(Double.self, forKey: .streamIdleTimeoutSeconds),
            maxStreamErrorRetries: try keyed.decodeIfPresent(Int.self, forKey: .maxStreamErrorRetries) ?? 0,
            failoverOnStreamError: try keyed.decodeIfPresent(Bool.self, forKey: .failoverOnStreamError) ?? false,
            max500Retries: try keyed.decodeIfPresent(Int.self, forKey: .max500Retries) ?? 0,
            failoverOn500: try keyed.decodeIfPresent(Bool.self, forKey: .failoverOn500) ?? true,
            retryDelaySeconds: try keyed.decodeIfPresent(Double.self, forKey: .retryDelaySeconds),
            passThroughRetryDelay: try keyed.decodeIfPresent(Bool.self, forKey: .passThroughRetryDelay) ?? true,
            retryRateLimitUntilAvailable: try keyed.decodeIfPresent(Bool.self, forKey: .retryRateLimitUntilAvailable) ?? false,
            maxDeferredRounds: try keyed.decodeIfPresent(Int.self, forKey: .maxDeferredRounds) ?? 0,
            maxRetryDurationSeconds: try keyed.decodeIfPresent(Double.self, forKey: .maxRetryDurationSeconds) ?? 0,
            sessionStickyRetries: try keyed.decodeIfPresent(Int.self, forKey: .sessionStickyRetries) ?? 2
        )
    }

    public func encode(to encoder: Encoder) throws {
        var keyed = encoder.container(keyedBy: CodingKeys.self)
        // 显式写 null 而不是省略:让「不设截止」在配置文件里是可见的选择。
        try keyed.encode(responseTimeoutSeconds, forKey: .responseTimeoutSeconds)
        try keyed.encode(streamIdleTimeoutSeconds, forKey: .streamIdleTimeoutSeconds)
        try keyed.encode(maxStreamErrorRetries, forKey: .maxStreamErrorRetries)
        try keyed.encode(failoverOnStreamError, forKey: .failoverOnStreamError)
        try keyed.encode(max500Retries, forKey: .max500Retries)
        try keyed.encode(failoverOn500, forKey: .failoverOn500)
        try keyed.encode(retryDelaySeconds, forKey: .retryDelaySeconds)
        try keyed.encode(passThroughRetryDelay, forKey: .passThroughRetryDelay)
        try keyed.encode(retryRateLimitUntilAvailable, forKey: .retryRateLimitUntilAvailable)
        try keyed.encode(maxDeferredRounds, forKey: .maxDeferredRounds)
        try keyed.encode(maxRetryDurationSeconds, forKey: .maxRetryDurationSeconds)
        try keyed.encode(sessionStickyRetries, forKey: .sessionStickyRetries)
    }
}

/// 「获取模型」拉回来的目录及其状态,纯展示用,不参与路由。
public struct ModelCatalog: Codable, Equatable, Hashable, Sendable {
    public var models: [String]
    public var source: String
    public var status: String
    public var error: String
    public var attemptedAt: String
    public var updatedAt: String

    enum CodingKeys: String, CodingKey {
        case models
        case source
        case status
        case error
        case attemptedAt
        case updatedAt
    }

    public init(
        models: [String] = [],
        source: String = "",
        status: String = "",
        error: String = "",
        attemptedAt: String = "",
        updatedAt: String = ""
    ) {
        self.models = Self.deduplicatedModels(models)
        self.source = source
        self.status = status
        self.error = error
        self.attemptedAt = attemptedAt
        self.updatedAt = updatedAt
    }

    public init(from decoder: Decoder) throws {
        let keyed = try decoder.container(keyedBy: CodingKeys.self)
        models = Self.deduplicatedModels(
            try keyed.decodeIfPresent([String].self, forKey: .models) ?? []
        )
        source = try keyed.decodeIfPresent(String.self, forKey: .source) ?? ""
        status = try keyed.decodeIfPresent(String.self, forKey: .status) ?? ""
        error = try keyed.decodeIfPresent(String.self, forKey: .error) ?? ""
        attemptedAt = try keyed.decodeIfPresent(String.self, forKey: .attemptedAt) ?? ""
        updatedAt = try keyed.decodeIfPresent(String.self, forKey: .updatedAt) ?? ""
    }

    /// 将后台目录同步写入的 Unix 秒字符串格式化为本地可读时间，已格式化的字符串原样返回。
    public static func formatTimestamp(_ raw: String) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              trimmed.utf8.allSatisfy({ ($0 >= 0x30 && $0 <= 0x39) || $0 == 0x2e }),
              let seconds = Double(trimmed),
              seconds.isFinite,
              seconds > 0 else {
            return trimmed
        }
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.dateFormat = "yyyy-MM-dd HH:mm:ss"
        return formatter.string(from: Date(timeIntervalSince1970: seconds))
    }

    /// 优先展示最近成功更新时间，尚未成功过时回退展示最近尝试时间。
    public var displayTimestamp: String {
        Self.formatTimestamp(updatedAt.isEmpty ? attemptedAt : updatedAt)
    }

    /// 供应商目录偶尔会重复返回同一个模型，或在模型名两侧带空格。
    /// 保留首次出现的顺序，避免表格计数和「从已知模型添加」出现重复项。
    public static func deduplicatedModels(_ models: [String]) -> [String] {
        var seen = Set<String>()
        return models.compactMap { raw in
            let model = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            let key = ModelName.clean(model)
            guard !key.isEmpty, seen.insert(key).inserted else { return nil }
            return model
        }
    }

    /// 已去空白且稳定去重后的展示目录。该属性也覆盖旧配置中尚未重新保存的重复值。
    public var uniqueModels: [String] {
        Self.deduplicatedModels(models)
    }

    public var isEmpty: Bool {
        models.isEmpty && source.isEmpty && status.isEmpty && error.isEmpty && attemptedAt.isEmpty && updatedAt.isEmpty
    }
}

/// 入口自带的模型映射:客户端模型 → 上游模型,附带 thinking / 1M / 首个超时。
public struct ModelParameters: Codable, Hashable, Sendable {
    public var force: Bool?
    public var contextWindow: Int?
    public var maxContextWindow: Int?
    public var maxOutputTokens: Int?
    public var reasoningLevels: [String]?
    public var defaultReasoningLevel: String?
    public var inputModalities: [String]?
    public var outputModalities: [String]?
    public init() {}
}

public struct ModelMapping: Codable, Equatable, Sendable, Identifiable {
    /// 列表选中用的稳定标识:**从内容派生**(清洗后的 clientPattern),不进配置文件。
    ///
    /// 旧版每次 decode 现生成 UUID:一旦「重新加载配置」或外部 `/__reload` 触发重读,
    /// 全部映射 id 换新 —— 表格选中丢失,若此时开着编辑 sheet,保存会报「模型映射不存在」。
    /// sidecar 架构下外部 reload 更频繁(SSE config_reloaded),必须稳定。
    /// 同一入口内 clientPattern 唯一(保存时校验),故足以标识。
    public var id: String { ModelName.clean(clientPattern.rawValue) }
    public var clientPattern: ModelPattern
    public var upstreamModel: String
    public var metadataModel: String?
    public var metadataOverrides: ModelParameters?
    public var thinking: ThinkingMode
    public var effort: ReasoningEffort?
    public var context: ContextMode
    /// 该映射的首个响应超时;nil = 不额外设截止。
    public var failoverTimeoutSeconds: Double?
    /// Mapping-level capabilities. Empty keeps the Rust-side name inference.
    /// This is persisted for forward compatibility; the current editor does
    /// not expose a capability picker yet.
    public var capabilities: [String]

    enum CodingKeys: String, CodingKey {
        case clientPattern
        case upstreamModel, metadataModel, metadataOverrides
        case thinking
        case effort
        case context
        case failoverTimeoutSeconds
        case capabilities
    }

    public init(
        clientPattern: ModelPattern,
        upstreamModel: String = "",
        metadataModel: String? = nil,
        metadataOverrides: ModelParameters? = nil,
        thinking: ThinkingMode = .disabled,
        context: ContextMode = .standard,
        failoverTimeoutSeconds: Double? = nil,
        capabilities: [String] = [],
        effort: ReasoningEffort? = nil
    ) {
        self.clientPattern = clientPattern
        self.upstreamModel = upstreamModel
        self.metadataModel = metadataModel
        self.metadataOverrides = metadataOverrides
        self.thinking = thinking
        self.context = context
        self.failoverTimeoutSeconds = failoverTimeoutSeconds
        self.capabilities = capabilities
        self.effort = effort
    }

    public init(from decoder: Decoder) throws {
        let keyed = try decoder.container(keyedBy: CodingKeys.self)
        clientPattern = try keyed.decode(ModelPattern.self, forKey: .clientPattern)
        metadataModel = try keyed.decodeIfPresent(String.self, forKey: .metadataModel)
        metadataOverrides = try keyed.decodeIfPresent(ModelParameters.self, forKey: .metadataOverrides)
        upstreamModel = ModelName.clean(try keyed.decodeIfPresent(String.self, forKey: .upstreamModel) ?? "")
        thinking = try keyed.decodeIfPresent(ThinkingMode.self, forKey: .thinking) ?? .disabled
        context = try keyed.decodeIfPresent(ContextMode.self, forKey: .context) ?? .standard
        failoverTimeoutSeconds = try keyed.decodeIfPresent(Double.self, forKey: .failoverTimeoutSeconds)
        effort = try keyed.decodeIfPresent(ReasoningEffort.self, forKey: .effort)
        capabilities = try keyed.decodeIfPresent([String].self, forKey: .capabilities) ?? []
    }

    public func encode(to encoder: Encoder) throws {
        var keyed = encoder.container(keyedBy: CodingKeys.self)
        try keyed.encode(clientPattern, forKey: .clientPattern)
        try keyed.encodeIfPresent(metadataModel, forKey: .metadataModel)
        try keyed.encodeIfPresent(metadataOverrides, forKey: .metadataOverrides)
        try keyed.encode(upstreamModel, forKey: .upstreamModel)
        try keyed.encode(thinking, forKey: .thinking)
        try keyed.encode(context, forKey: .context)
        try keyed.encodeIfPresent(effort, forKey: .effort)
        try keyed.encodeIfPresent(failoverTimeoutSeconds, forKey: .failoverTimeoutSeconds)
        if !capabilities.isEmpty {
            try keyed.encode(capabilities, forKey: .capabilities)
        }
    }

    /// 上游模型名:留空表示与客户端模型同名。
    public func upstreamModel(for clientModel: String) -> String {
        upstreamModel.isEmpty ? clientModel : upstreamModel
    }
}

/// 一个真实的上游入口:自带地址、Key、协议与模型映射。
public struct Endpoint: Codable, Equatable, Sendable, Identifiable {
    public var modelGroupID: String? = nil
    public var modelGroupRank: Int = 0
    public var modelGroupSchedulingStrategy: ModelGroupSchedulingStrategy = .priority
    public var id: String
    public var name: String
    public var baseURL: URL
    /// Optional fixed upstream address; URL hostname remains the Host/TLS SNI name.
    public var resolveIP: String
    /// Optional per-endpoint outbound proxy URL (`http`, `https`, `socks5`, `socks5h`).
    public var proxyURL: String
    /// Optional per-endpoint custom upstream HTTP request headers.
    public var customHeaders: [String: String]
    /// Provider-level native passthrough capabilities, independent of model mappings.
    public var capabilities: [String]
    public var protocolMode: EndpointProtocolMode
    public var userAgent: UserAgentSettings
    public var enabled: Bool
    /// 明文 API Key(配置文件权限 0600);空 = 未配置。
    public var apiKey: String
    /// Provider 调度优先级：数值越小越优先；同级保持配置顺序。
    public var priority: Int
    /// 粘性分组:同组入口共享会话粘性。nil = 使用入口 id 作为独立组。
    public var stickyGroup: String?
    public var catalog: ModelCatalog
    /// 自带映射:这个入口**只**承接映射里声明的客户端模型。
    public var mappings: [ModelMapping]
    /// 【实验】出站连接复用(sumpterd 侧生效);新入口编辑器默认 true。
    /// 入口编辑器可直接设置；旧配置缺省仍解码为 false，保存时保留省略策略。
    public var keepAlive: Bool
    enum CodingKeys: String, CodingKey {
        case id
        case name
        case baseURL
        case resolveIP
        case proxyURL
        case customHeaders
        case capabilities
        case protocolMode = "protocol"
        case userAgent
        case enabled
        case apiKey
        case priority
        case stickyGroup
        case catalog
        case mappings
        case keepAlive
    }

    public init(
        id: String,
        name: String,
        baseURL: URL,
        resolveIP: String = "",
        capabilities: [String] = [],
        protocolMode: EndpointProtocolMode = .auto,
        userAgent: UserAgentSettings = UserAgentSettings(),
        enabled: Bool = true,
        apiKey: String = "",
        priority: Int = 0,
        stickyGroup: String? = nil,
        catalog: ModelCatalog = ModelCatalog(),
        mappings: [ModelMapping] = [],
        keepAlive: Bool = true,
        proxyURL: String = "",
        customHeaders: [String: String] = [:]
    ) {
        self.id = id
        self.name = name
        self.baseURL = baseURL
        self.resolveIP = resolveIP.trimmingCharacters(in: .whitespacesAndNewlines)
        self.proxyURL = proxyURL.trimmingCharacters(in: .whitespacesAndNewlines)
        self.customHeaders = Self.sanitizedCustomHeaders(customHeaders)
        self.capabilities = capabilities
        self.protocolMode = protocolMode
        self.userAgent = userAgent
        self.enabled = enabled
        self.apiKey = apiKey
        self.priority = max(0, priority)
        self.stickyGroup = Endpoint.normalizedGroup(stickyGroup)
        self.catalog = catalog
        self.mappings = mappings
        self.keepAlive = keepAlive
    }

    public init(from decoder: Decoder) throws {
        let keyed = try decoder.container(keyedBy: CodingKeys.self)
        id = try keyed.decode(String.self, forKey: .id)
        name = try keyed.decodeIfPresent(String.self, forKey: .name) ?? id
        baseURL = try keyed.decode(URL.self, forKey: .baseURL)
        resolveIP = (try keyed.decodeIfPresent(String.self, forKey: .resolveIP) ?? "")
            .trimmingCharacters(in: .whitespacesAndNewlines)
        guard resolveIP.isEmpty || IPv4Address(resolveIP) != nil || IPv6Address(resolveIP) != nil else {
            throw DecodingError.dataCorruptedError(
                forKey: .resolveIP,
                in: keyed,
                debugDescription: "resolveIP must be a valid IPv4 or IPv6 address"
            )
        }
        proxyURL = (try keyed.decodeIfPresent(String.self, forKey: .proxyURL) ?? "")
            .trimmingCharacters(in: .whitespacesAndNewlines)
        if let message = Self.proxyURLValidationError(proxyURL) {
            throw DecodingError.dataCorruptedError(
                forKey: .proxyURL,
                in: keyed,
                debugDescription: message
            )
        }
        let rawCustomHeaders = try keyed.decodeIfPresent([String: String].self, forKey: .customHeaders) ?? [:]
        do {
            customHeaders = try Self.validatedCustomHeaders(rawCustomHeaders)
        } catch {
            throw DecodingError.dataCorruptedError(
                forKey: .customHeaders,
                in: keyed,
                debugDescription: error.localizedDescription
            )
        }
        capabilities = try keyed.decodeIfPresent([String].self, forKey: .capabilities) ?? []
        protocolMode = try keyed.decodeIfPresent(EndpointProtocolMode.self, forKey: .protocolMode) ?? .auto
        userAgent = try keyed.decodeIfPresent(UserAgentSettings.self, forKey: .userAgent) ?? UserAgentSettings()
        enabled = try keyed.decodeIfPresent(Bool.self, forKey: .enabled) ?? true
        apiKey = try keyed.decodeIfPresent(String.self, forKey: .apiKey) ?? ""
        priority = max(0, try keyed.decodeIfPresent(Int.self, forKey: .priority) ?? 0)
        stickyGroup = Endpoint.normalizedGroup(try keyed.decodeIfPresent(String.self, forKey: .stickyGroup))
        catalog = try keyed.decodeIfPresent(ModelCatalog.self, forKey: .catalog) ?? ModelCatalog()
        mappings = try keyed.decodeIfPresent([ModelMapping].self, forKey: .mappings) ?? []
        keepAlive = try keyed.decodeIfPresent(Bool.self, forKey: .keepAlive) ?? false
    }

    public func encode(to encoder: Encoder) throws {
        guard resolveIP.isEmpty || IPv4Address(resolveIP) != nil || IPv6Address(resolveIP) != nil else {
            throw EncodingError.invalidValue(
                resolveIP,
                EncodingError.Context(
                    codingPath: encoder.codingPath,
                    debugDescription: "resolveIP must be a valid IPv4 or IPv6 address"
                )
            )
        }
        let cleanProxyURL = proxyURL.trimmingCharacters(in: .whitespacesAndNewlines)
        if let message = Self.proxyURLValidationError(cleanProxyURL) {
            throw EncodingError.invalidValue(
                proxyURL,
                EncodingError.Context(
                    codingPath: encoder.codingPath,
                    debugDescription: message
                )
            )
        }
        let validatedHeaders: [String: String]
        do {
            validatedHeaders = try Self.validatedCustomHeaders(customHeaders)
        } catch {
            throw EncodingError.invalidValue(
                customHeaders,
                EncodingError.Context(
                    codingPath: encoder.codingPath,
                    debugDescription: error.localizedDescription
                )
            )
        }
        var keyed = encoder.container(keyedBy: CodingKeys.self)
        try keyed.encode(id, forKey: .id)
        try keyed.encode(name, forKey: .name)
        try keyed.encode(baseURL, forKey: .baseURL)
        if !resolveIP.isEmpty {
            try keyed.encode(resolveIP, forKey: .resolveIP)
        }
        if !cleanProxyURL.isEmpty {
            try keyed.encode(cleanProxyURL, forKey: .proxyURL)
        }
        if !validatedHeaders.isEmpty {
            try keyed.encode(validatedHeaders, forKey: .customHeaders)
        }
        if !capabilities.isEmpty {
            try keyed.encode(capabilities, forKey: .capabilities)
        }
        try keyed.encode(protocolMode, forKey: .protocolMode)
        if userAgent != UserAgentSettings() {
            try keyed.encode(userAgent, forKey: .userAgent)
        }
        try keyed.encode(enabled, forKey: .enabled)
        try keyed.encode(apiKey, forKey: .apiKey)
        if priority > 0 {
            try keyed.encode(priority, forKey: .priority)
        }
        try keyed.encodeIfPresent(stickyGroup, forKey: .stickyGroup)
        if !catalog.isEmpty {
            try keyed.encode(catalog, forKey: .catalog)
        }
        try keyed.encode(mappings, forKey: .mappings)
        // 与 sumpterd 的省略策略一致:false 不落盘。
        if keepAlive {
            try keyed.encode(keepAlive, forKey: .keepAlive)
        }
    }

    public func mapping(for clientModel: String, exactOnly: Bool = false) -> ModelMapping? {
        let cleaned = ModelName.clean(clientModel)
        return mappings.first { mapping in
            if exactOnly {
                return ModelName.clean(mapping.clientPattern.rawValue) == cleaned
            }
            return mapping.clientPattern.matches(clientModel)
        }
    }

    /// 与共享引擎一致：精确映射优先，其次最长前缀；同级保持配置顺序。
    public func preferredMapping(for clientModel: String) -> ModelMapping? {
        var best: ModelMapping?
        var bestRank = (0, 0)
        for mapping in mappings where mapping.clientPattern.matches(clientModel) {
            let pattern = ModelName.clean(mapping.clientPattern.rawValue)
            let rank = (pattern.hasSuffix("*") ? 1 : 2, pattern.utf8.count)
            if rank > bestRank { best = mapping; bestRank = rank }
        }
        return best
    }

    public func hasMapping(clientPattern: String, excluding mappingID: String? = nil) -> Bool {
        let cleaned = ModelName.clean(clientPattern)
        guard !cleaned.isEmpty else {
            return false
        }
        return mappings.contains { mapping in
            if let excludingMappingID = mappingID, mapping.id == excludingMappingID {
                return false
            }
            return ModelName.clean(mapping.clientPattern.rawValue) == cleaned
        }
    }

    private static func normalizedGroup(_ raw: String?) -> String? {
        guard let trimmed = raw?.trimmingCharacters(in: .whitespacesAndNewlines), !trimmed.isEmpty else {
            return nil
        }
        return trimmed
    }

    private static let forbiddenCustomHeaderNames: Set<String> = [
        "host",
        "content-length",
        "transfer-encoding",
        "connection",
        "keep-alive",
        "te",
        "trailer",
        "upgrade",
        "proxy-connection",
        "proxy-authenticate",
        "proxy-authorization",
        "authorization",
        "x-api-key",
        "x-goog-api-key",
        "content-type",
        "accept-encoding",
        "expect",
        "x-forwarded-for",
        "x-forwarded-host",
        "x-forwarded-proto"
    ]

    public static func isForbiddenCustomHeader(_ name: String) -> Bool {
        let normalized = name.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return normalized.hasPrefix("sec-websocket-")
            || normalized.hasPrefix("x-sumpter-")
            || forbiddenCustomHeaderNames.contains(normalized)
    }

    public static func isValidHeaderName(_ name: String) -> Bool {
        let bytes = Array(name.utf8)
        guard !bytes.isEmpty, bytes.count <= 128 else { return false }
        return bytes.allSatisfy { byte in
            (byte >= 0x30 && byte <= 0x39) ||
            (byte >= 0x41 && byte <= 0x5A) ||
            (byte >= 0x61 && byte <= 0x7A) ||
            byte == 0x21 || byte == 0x23 || byte == 0x24 || byte == 0x25 || byte == 0x26 ||
            byte == 0x27 || byte == 0x2A || byte == 0x2B || byte == 0x2D || byte == 0x2E ||
            byte == 0x5E || byte == 0x5F || byte == 0x60 || byte == 0x7C || byte == 0x7E
        }
    }

    public static func proxyURLValidationError(_ raw: String) -> String? {
        let value = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !value.isEmpty else { return nil }
        guard value.utf8.count <= 2048 else {
            return "出站代理 URL 长度不能超过 2048 字节"
        }
        guard !value.unicodeScalars.contains(where: {
            $0.value < 0x20 || $0.value == 0x7f || CharacterSet.whitespacesAndNewlines.contains($0)
        }) else {
            return "出站代理 URL 不能包含空白或控制字符"
        }
        guard let schemeRange = value.range(of: "://") else {
            return "出站代理 URL 必须包含协议头（http、https、socks5 或 socks5h）"
        }
        let scheme = value[..<schemeRange.lowerBound].lowercased()
        guard ["http", "https", "socks5", "socks5h"].contains(scheme) else {
            return "出站代理协议仅支持 http、https、socks5 或 socks5h"
        }
        let afterScheme = value[schemeRange.upperBound...]
        if afterScheme.contains("?") || afterScheme.contains("#") {
            return "出站代理 URL 不允许包含查询参数或片段"
        }
        let authorityEnd = afterScheme.firstIndex(of: "/") ?? afterScheme.endIndex
        let authority = afterScheme[..<authorityEnd]
        guard !authority.isEmpty else {
            return "出站代理 URL 必须包含有效主机名"
        }
        if authority.filter({ $0 == "@" }).count > 1 {
            return "出站代理 URL 凭据部分包含未转义的 @（请使用 %40 编码）"
        }
        let hostPort: Substring
        if let atIndex = authority.lastIndex(of: "@") {
            hostPort = authority[authority.index(after: atIndex)...]
        } else {
            hostPort = authority
        }
        guard !hostPort.isEmpty else {
            return "出站代理 URL 必须包含有效主机名"
        }
        if hostPort.hasPrefix("[") {
            guard let closeBracket = hostPort.firstIndex(of: "]") else {
                return "出站代理 IPv6 主机缺少右括号"
            }
            let ipv6Text = String(hostPort[hostPort.index(after: hostPort.startIndex)..<closeBracket])
            guard !ipv6Text.isEmpty, IPv6Address(ipv6Text) != nil else {
                return "出站代理 IPv6 主机无效"
            }
            let rest = hostPort[hostPort.index(after: closeBracket)...]
            if !rest.isEmpty {
                guard rest.hasPrefix(":"),
                      let port = parseValidPort(String(rest.dropFirst())) else {
                    return "出站代理端口必须是 1 到 65535 的整数"
                }
                _ = port
            }
        } else if let colonIndex = hostPort.firstIndex(of: ":") {
            let host = hostPort[..<colonIndex]
            let portPart = hostPort[hostPort.index(after: colonIndex)...]
            guard !host.isEmpty else {
                return "出站代理 URL 必须包含有效主机名"
            }
            guard !portPart.contains(":"),
                  let port = parseValidPort(String(portPart)) else {
                return "出站代理端口必须是 1 到 65535 的整数"
            }
            _ = port
        }
        guard URLComponents(string: value) != nil else {
            return "出站代理 URL 格式无效"
        }
        return nil
    }

    public static func isValidProxyURL(_ raw: String) -> Bool {
        proxyURLValidationError(raw) == nil
    }

    public static func maskedProxyURL(_ raw: String) -> String {
        let value = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !value.isEmpty,
              let schemeRange = value.range(of: "://") else {
            return value
        }
        let afterScheme = value[schemeRange.upperBound...]
        let authorityEnd = afterScheme.firstIndex(where: { $0 == "/" || $0 == "?" || $0 == "#" }) ?? afterScheme.endIndex
        let authority = afterScheme[..<authorityEnd]
        guard let atIndex = authority.lastIndex(of: "@") else {
            return value
        }
        let hostAndRest = value[atIndex...]
        return String(value[..<schemeRange.upperBound]) + "***" + String(hostAndRest)
    }

    public static func sanitizedCustomHeaders(_ headers: [String: String]) -> [String: String] {
        var result: [String: String] = [:]
        for (rawKey, rawValue) in headers {
            let key = rawKey.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !key.isEmpty else { continue }
            let value = rawValue.trimmingCharacters(in: .whitespacesAndNewlines)
            result[key] = value
        }
        return result
    }

    public static func validatedCustomHeaders(_ headers: [String: String]) throws -> [String: String] {
        var cleaned: [String: String] = [:]
        var seenLowerKeys: Set<String> = []
        for (rawKey, rawValue) in headers {
            let key = rawKey.trimmingCharacters(in: .whitespacesAndNewlines)
            let value = rawValue.trimmingCharacters(in: .whitespacesAndNewlines)
            guard isValidHeaderName(key) else {
                throw EndpointNetworkValidationError.invalidCustomHeaders("自定义请求头名称无效: \(key)")
            }
            guard !isForbiddenCustomHeader(key) else {
                throw EndpointNetworkValidationError.invalidCustomHeaders("禁止覆写系统保留请求头: \(key)")
            }
            let lower = key.lowercased()
            guard seenLowerKeys.insert(lower).inserted else {
                throw EndpointNetworkValidationError.invalidCustomHeaders("自定义请求头名称重复: \(key)")
            }
            guard value.utf8.count <= 8192 else {
                throw EndpointNetworkValidationError.invalidCustomHeaders("自定义请求头 \(key) 的值长度不能超过 8192 字节")
            }
            guard value.utf8.allSatisfy({ $0 == 0x09 || ($0 >= 0x20 && $0 <= 0x7e) }) else {
                throw EndpointNetworkValidationError.invalidCustomHeaders("自定义请求头 \(key) 的值不能包含控制字符或非 ASCII 字符")
            }
            cleaned[key] = value
        }
        guard cleaned.count <= 64 else {
            throw EndpointNetworkValidationError.invalidCustomHeaders("自定义请求头数量不能超过 64 项")
        }
        return cleaned
    }

    public static func parseCustomHeadersText(_ raw: String) throws -> [String: String] {
        var headers: [String: String] = [:]
        var seenLowerKeys: Set<String> = []
        let lines = raw.components(separatedBy: .newlines)
        for (index, line) in lines.enumerated() {
            let trimmed = line.trimmingCharacters(in: .whitespacesAndNewlines)
            if trimmed.isEmpty { continue }
            guard let colonIndex = trimmed.firstIndex(of: ":") else {
                throw EndpointNetworkValidationError.invalidCustomHeaders(
                    "自定义请求头第 \(index + 1) 行格式无效，请使用“Header-Name: value”"
                )
            }
            let key = trimmed[..<colonIndex].trimmingCharacters(in: .whitespacesAndNewlines)
            let value = trimmed[trimmed.index(after: colonIndex)...].trimmingCharacters(in: .whitespacesAndNewlines)
            guard !key.isEmpty else {
                throw EndpointNetworkValidationError.invalidCustomHeaders(
                    "自定义请求头第 \(index + 1) 行名称不能为空"
                )
            }
            guard seenLowerKeys.insert(key.lowercased()).inserted else {
                throw EndpointNetworkValidationError.invalidCustomHeaders(
                    "自定义请求头名称重复: \(key)"
                )
            }
            headers[key] = value
        }
        return try validatedCustomHeaders(headers)
    }

    public static func formatCustomHeadersText(_ headers: [String: String]) -> String {
        headers
            .sorted { $0.key.localizedCaseInsensitiveCompare($1.key) == .orderedAscending }
            .map { "\($0.key): \($0.value)" }
            .joined(separator: "\n")
    }

    private static func parseValidPort(_ text: String) -> Int? {
        guard !text.isEmpty, text.unicodeScalars.allSatisfy({ $0.value >= 0x30 && $0.value <= 0x39 }) else {
            return nil
        }
        guard let port = Int(text), (1...65535).contains(port) else {
            return nil
        }
        return port
    }
}

/// 旧池形状的兼容读取模型。AppConfig 的正式 wire 永远只写 endpoints。
@available(*, deprecated, message: "Provider 池已由扁平 endpoints 取代，仅兼容迁移读取")
public struct Pool: Codable, Equatable, Sendable, Identifiable {
    public var id: String
    public var name: String
    public var role: PoolRole
    /// Provider 按会话粘性分流、同组线路按配置顺序故障转移。
    public var endpoints: [Endpoint]

    enum CodingKeys: String, CodingKey {
        case id
        case name
        case role
        case endpoints
    }

    public init(
        id: String,
        name: String,
        role: PoolRole,
        endpoints: [Endpoint] = []
    ) {
        self.id = id
        self.name = name
        self.role = role
        self.endpoints = endpoints
    }

    public init(from decoder: Decoder) throws {
        let keyed = try decoder.container(keyedBy: CodingKeys.self)
        id = try keyed.decode(String.self, forKey: .id)
        name = try keyed.decodeIfPresent(String.self, forKey: .name) ?? id
        role = try keyed.decodeIfPresent(PoolRole.self, forKey: .role) ?? .custom
        endpoints = try keyed.decodeIfPresent([Endpoint].self, forKey: .endpoints) ?? []
    }

    /// 这个池承接哪些客户端模型 = 各入口自带映射。
    /// 派生值,不进配置文件 —— 不存在「忘了同步」的可能。
    public var acceptedModels: [String] {
        var seen: Set<String> = []
        var output: [String] = []
        for raw in endpoints.flatMap({ $0.mappings.map(\.clientPattern.rawValue) }) {
            let cleaned = ModelName.clean(raw)
            guard !cleaned.isEmpty, !seen.contains(cleaned) else {
                continue
            }
            seen.insert(cleaned)
            output.append(raw)
        }
        return output
    }

    public func matches(model: String) -> Bool {
        endpoints.contains { endpoint in
            endpoint.mappings.contains { $0.clientPattern.matches(model) }
        }
    }

    public func endpoint(id endpointID: String) -> Endpoint? {
        endpoints.first { $0.id == endpointID }
    }
}

/// 内建特征路由所识别的 Claude Code 请求类型。
///
/// 详细 wire 指纹集中在 `sumpter-core` Rust 路由引擎维护；配置只存稳定的语义名，
/// 避免把「任意历史消息含某子串」这类宽泛条件当成内建规则。
public enum FeatureRequestKind: String, Codable, Equatable, Sendable, CaseIterable {
    case websearch
    case webfetch
    case classifier

    public var displayName: String {
        switch self {
        case .websearch: "WebSearch"
        case .webfetch: "WebFetch"
        case .classifier: "自动模式分类器"
        }
    }
}

public struct FeatureMatch: Codable, Equatable, Sendable {
    /// 保留给内建规则的严格请求类型；其他字段仍是自定义规则的通用 AND 条件。
    public var requestKind: FeatureRequestKind?
    public var toolTypePrefix: String?
    public var systemContains: String?
    public var messagesContain: String?
    public var modelEquals: String?

    public init(
        requestKind: FeatureRequestKind? = nil,
        toolTypePrefix: String? = nil,
        systemContains: String? = nil,
        messagesContain: String? = nil,
        modelEquals: String? = nil
    ) {
        self.requestKind = requestKind
        self.toolTypePrefix = toolTypePrefix
        self.systemContains = systemContains
        self.messagesContain = messagesContain
        self.modelEquals = modelEquals
    }
}

public struct RouteTarget: Codable, Equatable, Sendable {
    /// 非 nil = 命中后只走这个 Provider；nil = 按候选序列故障转移。
    public var endpointID: String?
    /// nil = 跟随客户端原请求；非 nil = 命中分流规则后强制覆盖。
    public var effortOverride: ReasoningEffort?
    public var model: String
    /// nil = 继承入口自身协议。
    public var protocolOverride: ProviderProtocol?

    enum CodingKeys: String, CodingKey {
        case endpointID
        case effortOverride = "effort"
        case model
        case protocolOverride = "protocol"
    }

    public init(
        model: String,
        protocolOverride: ProviderProtocol? = nil,
        endpointID: String? = nil,
        effortOverride: ReasoningEffort? = nil
    ) {
        self.model = ModelName.clean(model)
        self.protocolOverride = protocolOverride
        self.effortOverride = effortOverride
        self.endpointID = endpointID.flatMap { id in
            let trimmed = id.trimmingCharacters(in: .whitespacesAndNewlines)
            return trimmed.isEmpty ? nil : trimmed
        }
    }

    /// Legacy source compatibility. The pool selector is deliberately ignored
    /// and never encoded; endpointID is the only fixed route target.
    @available(*, deprecated, message: "使用 RouteTarget(model: endpointID:)")
    public init(
        poolID _: String,
        model: String,
        protocolOverride: ProviderProtocol? = nil,
        endpointID: String? = nil,
        effortOverride: ReasoningEffort? = nil
    ) {
        self.init(model: model, protocolOverride: protocolOverride, endpointID: endpointID, effortOverride: effortOverride)
    }

    public init(from decoder: Decoder) throws {
        let keyed = try decoder.container(keyedBy: CodingKeys.self)
        self.init(
            model: ModelName.clean(try keyed.decodeIfPresent(String.self, forKey: .model) ?? ""),
            protocolOverride: try keyed.decodeIfPresent(ProviderProtocol.self, forKey: .protocolOverride),
            endpointID: try keyed.decodeIfPresent(String.self, forKey: .endpointID),
            effortOverride: try keyed.decodeIfPresent(ReasoningEffort.self, forKey: .effortOverride)
        )
    }

    /// Legacy UI/source shim only. It is not a stored property and is never
    /// present in Codable output, so the pool concept cannot leak back to the
    /// v7 configuration contract.
    @available(*, deprecated, message: "Provider 池已移除；请使用 endpointID")
    public var poolID: String {
        get { "providers" }
        set { /* ignored for legacy callers */ }
    }

    public func encode(to encoder: Encoder) throws {
        var keyed = encoder.container(keyedBy: CodingKeys.self)
        try keyed.encodeIfPresent(endpointID, forKey: .endpointID)
        try keyed.encodeIfPresent(effortOverride, forKey: .effortOverride)
        try keyed.encode(model, forKey: .model)
        try keyed.encodeIfPresent(protocolOverride, forKey: .protocolOverride)
    }
}

public struct FeatureRule: Codable, Equatable, Sendable, Identifiable {
    public var id: String
    public var name: String
    public var enabled: Bool
    public var match: FeatureMatch
    public var target: RouteTarget

    enum CodingKeys: String, CodingKey {
        case id
        case name
        case enabled
        case match
        case target
    }

    public init(
        id: String,
        name: String,
        enabled: Bool = false,
        match: FeatureMatch,
        target: RouteTarget
    ) {
        self.id = id
        self.name = name
        self.enabled = enabled
        self.match = match
        self.target = target
    }

    public init(from decoder: Decoder) throws {
        let keyed = try decoder.container(keyedBy: CodingKeys.self)
        id = try keyed.decode(String.self, forKey: .id)
        name = try keyed.decodeIfPresent(String.self, forKey: .name) ?? id
        enabled = try keyed.decodeIfPresent(Bool.self, forKey: .enabled) ?? false
        match = try keyed.decodeIfPresent(FeatureMatch.self, forKey: .match) ?? FeatureMatch()
        target = try keyed.decode(RouteTarget.self, forKey: .target)
    }
}

public enum BuiltInFeatureRules {
    public static let rules: [FeatureRule] = [
        FeatureRule(
            id: "websearch",
            name: "WebSearch",
            match: FeatureMatch(requestKind: .websearch),
            target: RouteTarget(model: "claude-haiku-4-5-20251001")
        ),
        FeatureRule(
            id: "webfetch",
            name: "WebFetch",
            match: FeatureMatch(requestKind: .webfetch),
            target: RouteTarget(model: "claude-haiku-4-5-20251001")
        ),
        FeatureRule(
            id: "classifier",
            name: "安全分类器",
            match: FeatureMatch(requestKind: .classifier),
            target: RouteTarget(model: "claude-haiku-4-5-20251001")
        )
    ]

    public static let ids = Set(rules.map(\.id))

    public static func isBuiltIn(_ id: String) -> Bool {
        ids.contains(id)
    }

    public static func canonicalRule(id: String) -> FeatureRule? {
        rules.first { $0.id == id }
    }

    /// 内建规则的名称与匹配条件由本类型维护:配置里被改坏也会被纠回来,
    /// 只保留用户可编辑的 enabled 与 target。自定义规则原样保留。
    public static func normalized(_ input: [FeatureRule]) -> [FeatureRule] {
        let customRules = input.filter { !isBuiltIn($0.id) }
        let normalizedBuiltIns = rules.map { canonical in
            guard let existing = input.first(where: { $0.id == canonical.id }) else {
                return canonical
            }
            return FeatureRule(
                id: canonical.id,
                name: canonical.name,
                enabled: existing.enabled,
                match: canonical.match,
                target: existing.target
            )
        }
        return normalizedBuiltIns + customRules
    }
}

public struct ModelCatalogSettings: Codable, Equatable, Sendable {
    public var autoRefresh: Bool
    public var refreshOnStartup: Bool
    public var refreshIntervalMinutes: Int
    public var remoteMetadataEnabled: Bool

    public init(
        autoRefresh: Bool = true,
        refreshOnStartup: Bool = true,
        refreshIntervalMinutes: Int = 180,
        remoteMetadataEnabled: Bool = true
    ) {
        self.autoRefresh = autoRefresh
        self.refreshOnStartup = refreshOnStartup
        self.refreshIntervalMinutes = min(1440, max(15, refreshIntervalMinutes))
        self.remoteMetadataEnabled = remoteMetadataEnabled
    }

    enum CodingKeys: String, CodingKey {
        case autoRefresh
        case refreshOnStartup
        case refreshIntervalMinutes
        case remoteMetadataEnabled
    }

    public init(from decoder: Decoder) throws {
        let keyed = try decoder.container(keyedBy: CodingKeys.self)
        self.init(
            autoRefresh: try keyed.decodeIfPresent(Bool.self, forKey: .autoRefresh) ?? true,
            refreshOnStartup: try keyed.decodeIfPresent(Bool.self, forKey: .refreshOnStartup) ?? true,
            refreshIntervalMinutes: try keyed.decodeIfPresent(Int.self, forKey: .refreshIntervalMinutes) ?? 180,
            remoteMetadataEnabled: try keyed.decodeIfPresent(Bool.self, forKey: .remoteMetadataEnabled) ?? true
        )
    }
}

public struct AppConfig: Codable, Equatable, Sendable {
    public var requestPolicy = RequestPolicy()
    public static let currentSchemaVersion = 7
    /// 会话粘性归属的默认存活时长(小时)。72h;`<= 0` 表示永不过期。
    public static let defaultSessionStickyTTLHours: Double = 72

    public var schemaVersion: Int
    public var listener: ListenerConfig
    /// 转发与重试参数,全局共享。
    public var retry: RetryPolicy
    public var modelCatalog: ModelCatalogSettings
    /// 会话粘性归属的存活时长(小时)。`<= 0` 表示永不过期(仍受条目数上限约束)。
    /// 与 Rust `AppConfig::session_sticky_ttl_hours` 是同一契约。
    public var sessionStickyTtlHours: Double
    /// 正式配置模型：Provider 候选按用户配置顺序扁平保存。
    public var endpoints: [Endpoint]
    public var featureRules: [FeatureRule]
    public var modelGroups: [ModelGroup]?

    enum CodingKeys: String, CodingKey {
        case schemaVersion
        case requestPolicy
        case listener
        case retry
        case modelCatalog
        case sessionStickyTtlHours
        case endpoints
        case featureRules
        case modelGroups
    }

    public init(
        schemaVersion: Int = AppConfig.currentSchemaVersion,
        listener: ListenerConfig = ListenerConfig(),
        retry: RetryPolicy = RetryPolicy(),
        modelCatalog: ModelCatalogSettings = ModelCatalogSettings(),
        sessionStickyTtlHours: Double = AppConfig.defaultSessionStickyTTLHours,
        endpoints: [Endpoint] = [],
        featureRules: [FeatureRule] = [],
        modelGroups: [ModelGroup]? = nil
    ) {
        self.schemaVersion = schemaVersion
        self.listener = listener
        self.retry = retry
        self.modelCatalog = modelCatalog
        self.sessionStickyTtlHours = sessionStickyTtlHours
        self.endpoints = endpoints
        self.featureRules = featureRules
        self.modelGroups = modelGroups
    }

    /// Legacy initializer retained for source compatibility with older App
    /// extensions and tests. It flattens pools in their existing order and is
    /// never reflected in the encoded v7 document.
    @available(*, deprecated, message: "Provider 池已移除；请使用 endpoints")
    public init(
        schemaVersion: Int = AppConfig.currentSchemaVersion,
        listener: ListenerConfig = ListenerConfig(),
        retry: RetryPolicy = RetryPolicy(),
        pools: [Pool],
        featureRules: [FeatureRule] = []
    ) {
        self.init(schemaVersion: schemaVersion, listener: listener, retry: retry,
                  endpoints: pools.flatMap(\.endpoints), featureRules: featureRules)
    }

    public init(from decoder: Decoder) throws {
        let keyed = try decoder.container(keyedBy: CodingKeys.self)
        schemaVersion = try keyed.decodeIfPresent(Int.self, forKey: .schemaVersion) ?? AppConfig.currentSchemaVersion
        requestPolicy = try keyed.decodeIfPresent(RequestPolicy.self, forKey: .requestPolicy) ?? RequestPolicy()
        listener = try keyed.decodeIfPresent(ListenerConfig.self, forKey: .listener) ?? ListenerConfig()
        retry = try keyed.decodeIfPresent(RetryPolicy.self, forKey: .retry) ?? RetryPolicy()
        modelCatalog = try keyed.decodeIfPresent(ModelCatalogSettings.self, forKey: .modelCatalog) ?? ModelCatalogSettings()
        let ttl = try keyed.decodeIfPresent(Double.self, forKey: .sessionStickyTtlHours) ?? AppConfig.defaultSessionStickyTTLHours
        sessionStickyTtlHours = ttl.isFinite ? max(0, ttl) : 0
        endpoints = try keyed.decodeIfPresent([Endpoint].self, forKey: .endpoints) ?? []
        modelGroups = try keyed.decodeIfPresent([ModelGroup].self, forKey: .modelGroups)
        featureRules = BuiltInFeatureRules.normalized(
            try keyed.decodeIfPresent([FeatureRule].self, forKey: .featureRules) ?? []
        )
    }

    public func encode(to encoder: Encoder) throws {
        var keyed = encoder.container(keyedBy: CodingKeys.self)
        // New writes are always the current flat schema. ConfigStore performs
        // the version/validation gate before this method is called.
        try keyed.encode(AppConfig.currentSchemaVersion, forKey: .schemaVersion)
        if requestPolicy != RequestPolicy() { try keyed.encode(requestPolicy, forKey: .requestPolicy) }
        try keyed.encode(listener, forKey: .listener)
        try keyed.encode(retry, forKey: .retry)
        try keyed.encode(modelCatalog, forKey: .modelCatalog)
        // 契约对齐 Rust:显式序列化(含 0),让两端配置视图一致。
        try keyed.encode(sessionStickyTtlHours.isFinite ? max(0, sessionStickyTtlHours) : 0, forKey: .sessionStickyTtlHours)
        try keyed.encode(endpoints, forKey: .endpoints)
        try keyed.encode(featureRules, forKey: .featureRules)
        try keyed.encodeIfPresent(modelGroups, forKey: .modelGroups)
    }

    /// 全新安装的空壳：没有 Provider 候选，内建分流规则全部停用。
    public static let bootstrap = AppConfig(
        endpoints: [],
        featureRules: BuiltInFeatureRules.rules
    )

    public func normalizedBuiltInFeatureRules() -> AppConfig {
        var copy = self
        if var groups = copy.modelGroups {
            for index in groups.indices {
                let trimmedName = groups[index].name.trimmingCharacters(in: .whitespacesAndNewlines)
                groups[index].name = trimmedName.isEmpty ? groups[index].id : trimmedName
                groups[index].priority = max(0, groups[index].priority)
                groups[index].models = groups[index].models.map(ModelName.clean)
                for bindingIndex in groups[index].bindings.indices {
                    groups[index].bindings[bindingIndex].priority = max(0, groups[index].bindings[bindingIndex].priority)
                    if let selected = groups[index].bindings[bindingIndex].models {
                        groups[index].bindings[bindingIndex].models = selected.map(ModelName.clean)
                    }
                    groups[index].bindings[bindingIndex].overrides = groups[index].bindings[bindingIndex].overrides.map {
                        var item = $0
                        item.model = ModelName.clean(item.model)
                        item.upstreamModel = item.upstreamModel.map(ModelName.clean)
                        return item
                    }
                }
            }
            copy.modelGroups = groups
        }
        copy.featureRules = BuiltInFeatureRules.normalized(copy.featureRules)
        return copy
    }

    public mutating func normalizeBuiltInFeatureRules() {
        self = normalizedBuiltInFeatureRules()
    }

    public func endpoint(id endpointID: String) -> Endpoint? {
        endpoints.first { $0.id == endpointID }
    }

    /// Compatibility view for old panes. It is a computed virtual grouping,
    /// not a persisted concept; new UI should iterate `endpoints` directly.
    @available(*, deprecated, message: "Provider 池已移除；请直接使用 endpoints")
    public var pools: [Pool] {
        get { [Pool(id: "providers", name: "Providers", role: .primary, endpoints: endpoints)] }
        set { endpoints = newValue.flatMap(\.endpoints) }
    }

    @available(*, deprecated, message: "Provider 池已移除；请直接使用 endpoints")
    public var primaryPool: Pool? { pools.first }

    @available(*, deprecated, message: "Provider 池已移除；请直接使用 endpoints")
    public func pool(id poolID: String) -> Pool? {
        (poolID == "primary" || poolID == "providers") ? pools.first : nil
    }

    @available(*, deprecated, message: "Provider 池已移除；请直接使用 endpoints")
    public func pool(containingEndpoint endpointID: String) -> Pool? {
        endpoints.contains { $0.id == endpointID } ? pools.first : nil
    }
}

public enum ModelName {
    /// 清洗后的模型名 + 可选 CPA 风格 effort 后缀。
    public struct Parsed: Equatable, Sendable {
        public var baseName: String
        public var effort: ReasoningEffort?

        public init(baseName: String, effort: ReasoningEffort? = nil) {
            self.baseName = baseName
            self.effort = effort
        }
    }

    /// 解析模型名:去掉尾部 `[1m]` 与合法 `(effort)` 后缀。
    ///
    /// 格式与 CPA 对齐:`gpt-5.6-luna(high)` / `claude-opus-4-8(max)`。
    /// 仅当括号内是已知 effort 档位时才剥离,未知括号原样保留,避免误伤真实模型 id。
    /// 允许 `name (high)` 尾空格(会 trim),推荐无空格写法。
    public static func parse(_ model: String) -> Parsed {
        var cleaned = model.trimmingCharacters(in: .whitespacesAndNewlines)
        if let range = cleaned.range(of: #"\[[^\]]*\]\s*$"#, options: .regularExpression) {
            cleaned.removeSubrange(range)
            cleaned = cleaned.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        if let open = cleaned.lastIndex(of: "("), cleaned.hasSuffix(")") {
            let rawStart = cleaned.index(after: open)
            let rawEnd = cleaned.index(before: cleaned.endIndex)
            let raw = String(cleaned[rawStart..<rawEnd])
                .trimmingCharacters(in: .whitespacesAndNewlines)
                .lowercased()
            if let effort = ReasoningEffort(rawValue: raw), ReasoningEffort.allCases.contains(effort) {
                let base = String(cleaned[..<open])
                    .trimmingCharacters(in: .whitespacesAndNewlines)
                return Parsed(baseName: base, effort: effort)
            }
        }
        return Parsed(baseName: cleaned, effort: nil)
    }

    public static func clean(_ model: String) -> String {
        parse(model).baseName
    }

    /// 「从已知模型添加」的默认上下文:opus/fable 系默认开 1M,其余不开。
    public static func defaultContext(for model: String) -> ContextMode {
        let lower = model.lowercased()
        return lower.contains("opus") || lower.contains("fable") ? .oneMillion : .standard
    }

    public static func reasoningEffort(from model: String) -> ReasoningEffort? {
        parse(model).effort
    }

}

public enum RouteMode: String, Codable, Equatable, Sendable {
    case native
    case translated
}

/// `standard` 表示没有命中已知的 Claude Code 独立子请求形状；不能仅凭模型别名
/// （例如用户把 Haiku/Sonnet 都映射到 gpt-5.6-luna）推断用途。
public enum RequestPurpose: String, Codable, CaseIterable, Equatable, Sendable {
    case standard
    case sessionTitle = "session_title"
    case webSearch = "websearch"
    case webFetch = "webfetch"
    case classifier
    case compact
    case imageGeneration = "image_generation"
    case imageEdit = "image_edit"
    case alphaSearch = "alpha_search"
    case tokenCount = "token_count"

    public var displayName: String {
        switch self {
        case .standard:
            return "主请求"
        case .sessionTitle:
            return "会话标题（Claude Code 内部）"
        case .webSearch:
            return "WebSearch"
        case .webFetch:
            return "WebFetch"
        case .classifier:
            return "自动模式分类器"
        case .compact:
            return "上下文压缩"
        case .imageGeneration:
            return "图片生成"
        case .imageEdit:
            return "图片编辑"
        case .alphaSearch:
            return "Codex 独立搜索"
        case .tokenCount:
            return "Token 计数"
        }
    }
}
