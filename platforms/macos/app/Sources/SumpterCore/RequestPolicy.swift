import Foundation

public struct RequestLimits: Codable, Equatable, Sendable {
    public var maxConcurrent = 0
    public var maxQueued = 128
    public var queueTimeoutSeconds = 30
    public var requestsPerMinute = 0
    public init() {}
    enum CodingKeys: String, CodingKey { case maxConcurrent, maxQueued, queueTimeoutSeconds, requestsPerMinute }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        maxConcurrent = try c.decodeIfPresent(Int.self, forKey: .maxConcurrent) ?? 0
        maxQueued = try c.decodeIfPresent(Int.self, forKey: .maxQueued) ?? 128
        queueTimeoutSeconds = try c.decodeIfPresent(Int.self, forKey: .queueTimeoutSeconds) ?? 30
        requestsPerMinute = try c.decodeIfPresent(Int.self, forKey: .requestsPerMinute) ?? 0
    }
}

public struct CompatibilityProfile: Codable, Equatable, Sendable {
    public var strictTools: Bool?
    public var grammarTools: Bool?
    public var developerRole: Bool?
    public var structuredOutput: Bool?
    public init() {}
    public var isEmpty: Bool {
        strictTools == nil && grammarTools == nil && developerRole == nil && structuredOutput == nil
    }
}

public struct ToolLoopPolicy: Codable, Equatable, Sendable {
    public var maxConsecutiveIdenticalCalls = 0
    public var maxConsecutiveSameTool = 0
    public init() {}
    public var isDefault: Bool {
        maxConsecutiveIdenticalCalls == 0 && maxConsecutiveSameTool == 0
    }
    enum CodingKeys: String, CodingKey {
        case maxConsecutiveIdenticalCalls, maxConsecutiveSameTool
    }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        maxConsecutiveIdenticalCalls = try c.decodeIfPresent(Int.self, forKey: .maxConsecutiveIdenticalCalls) ?? 0
        maxConsecutiveSameTool = try c.decodeIfPresent(Int.self, forKey: .maxConsecutiveSameTool) ?? 0
    }
}

public struct QuotaLimits: Codable, Equatable, Sendable {
    public var allowedModels: [String] = []
    public var requestsPerMinute = 0
    public var requestsPerDay = 0
    public var tokensPerDay: UInt64 = 0
    public init() {}
    public var isDefault: Bool {
        allowedModels.isEmpty && requestsPerMinute == 0 && requestsPerDay == 0 && tokensPerDay == 0
    }
    enum CodingKeys: String, CodingKey {
        case allowedModels, requestsPerMinute, requestsPerDay, tokensPerDay
    }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        allowedModels = try c.decodeIfPresent([String].self, forKey: .allowedModels) ?? []
        requestsPerMinute = try c.decodeIfPresent(Int.self, forKey: .requestsPerMinute) ?? 0
        requestsPerDay = try c.decodeIfPresent(Int.self, forKey: .requestsPerDay) ?? 0
        tokensPerDay = try c.decodeIfPresent(UInt64.self, forKey: .tokensPerDay) ?? 0
    }
}

public struct OtlpExportConfig: Codable, Equatable, Sendable {
    public var enabled = false
    public var endpoint = ""
    public var headers: [String: String] = [:]
    public var serviceName = "sumpter"
    public var flushIntervalSeconds = 5
    public var maxBatchSize = 64
    public var queueCapacity = 1024
    public init() {}
    public var isDefault: Bool {
        !enabled
            && endpoint.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && headers.isEmpty
            && serviceName == "sumpter"
            && flushIntervalSeconds == 5
            && maxBatchSize == 64
            && queueCapacity == 1024
    }
    enum CodingKeys: String, CodingKey {
        case enabled, endpoint, headers, serviceName, flushIntervalSeconds, maxBatchSize, queueCapacity
    }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        enabled = try c.decodeIfPresent(Bool.self, forKey: .enabled) ?? false
        endpoint = try c.decodeIfPresent(String.self, forKey: .endpoint) ?? ""
        headers = try c.decodeIfPresent([String: String].self, forKey: .headers) ?? [:]
        serviceName = try c.decodeIfPresent(String.self, forKey: .serviceName) ?? "sumpter"
        flushIntervalSeconds = try c.decodeIfPresent(Int.self, forKey: .flushIntervalSeconds) ?? 5
        maxBatchSize = try c.decodeIfPresent(Int.self, forKey: .maxBatchSize) ?? 64
        queueCapacity = try c.decodeIfPresent(Int.self, forKey: .queueCapacity) ?? 1024
    }
}

public struct EndpointRequestPolicy: Codable, Equatable, Sendable {
    public var limits = RequestLimits()
    public var quota = QuotaLimits()
    public var models: [String: CompatibilityProfile] = [:]
    public var protocolModels: [String: [String: CompatibilityProfile]] = [:]
    public init() {}
    enum CodingKeys: String, CodingKey { case limits, quota, models, protocolModels }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        limits = try c.decodeIfPresent(RequestLimits.self, forKey: .limits) ?? RequestLimits()
        quota = try c.decodeIfPresent(QuotaLimits.self, forKey: .quota) ?? QuotaLimits()
        models = try c.decodeIfPresent([String: CompatibilityProfile].self, forKey: .models) ?? [:]
        protocolModels = try c.decodeIfPresent([String: [String: CompatibilityProfile]].self, forKey: .protocolModels) ?? [:]
    }
    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(limits, forKey: .limits)
        if !quota.isDefault { try c.encode(quota, forKey: .quota) }
        if !models.isEmpty { try c.encode(models, forKey: .models) }
        if !protocolModels.isEmpty { try c.encode(protocolModels, forKey: .protocolModels) }
    }

    /// Remove empty compatibility profiles and protocol maps; return nil when
    /// nothing differs from defaults so idle endpoint selections do not leave
    /// orphan entries in persisted config.
    public func pruned() -> EndpointRequestPolicy? {
        var cleaned = EndpointRequestPolicy()
        cleaned.limits = limits
        cleaned.quota = quota
        for (model, profile) in models {
            let trimmed = model.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty, !profile.isEmpty {
                cleaned.models[trimmed] = profile
            }
        }
        for (protocolKey, mapping) in protocolModels {
            var filtered: [String: CompatibilityProfile] = [:]
            for (model, profile) in mapping {
                let trimmed = model.trimmingCharacters(in: .whitespacesAndNewlines)
                if !trimmed.isEmpty, !profile.isEmpty {
                    filtered[trimmed] = profile
                }
            }
            if !filtered.isEmpty {
                cleaned.protocolModels[protocolKey] = filtered
            }
        }
        if cleaned.limits == RequestLimits() && cleaned.quota.isDefault && cleaned.models.isEmpty && cleaned.protocolModels.isEmpty {
            return nil
        }
        return cleaned
    }
}

public struct IngressPolicy: Codable, Equatable, Sendable {
    public var maxBodyMiB = 256
    public var maxDecodedBodyMiB = 256
    public var maxBufferedMiB = 1024
    public var maxPreprocessing = 4
    public var maxDecompressions = 2
    public var bodyIdleTimeoutSeconds = 30
    public var bodyReadTimeoutSeconds = 300
    public init() {}
    enum CodingKeys: String, CodingKey {
        case maxBodyMiB = "maxBodyMib"
        case maxDecodedBodyMiB = "maxDecodedBodyMib"
        case maxBufferedMiB = "maxBufferedMib"
        case maxPreprocessing
        case maxDecompressions
        case bodyIdleTimeoutSeconds
        case bodyReadTimeoutSeconds
    }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        maxBodyMiB = try c.decodeIfPresent(Int.self, forKey: .maxBodyMiB) ?? 256
        maxDecodedBodyMiB = try c.decodeIfPresent(Int.self, forKey: .maxDecodedBodyMiB) ?? 256
        maxBufferedMiB = try c.decodeIfPresent(Int.self, forKey: .maxBufferedMiB) ?? 1024
        maxPreprocessing = try c.decodeIfPresent(Int.self, forKey: .maxPreprocessing) ?? 4
        maxDecompressions = try c.decodeIfPresent(Int.self, forKey: .maxDecompressions) ?? 2
        bodyIdleTimeoutSeconds = try c.decodeIfPresent(Int.self, forKey: .bodyIdleTimeoutSeconds) ?? 30
        bodyReadTimeoutSeconds = try c.decodeIfPresent(Int.self, forKey: .bodyReadTimeoutSeconds) ?? 300
        try validate()
    }
    public func validate() throws {
        guard (1...1024).contains(maxBodyMiB) else { throw InputValidationError("HTTP 单请求体（MiB）必须为 1–1024") }
        guard (1...1024).contains(maxDecodedBodyMiB) else { throw InputValidationError("解压输出上限（MiB）必须为 1–1024") }
        guard (1...16384).contains(maxBufferedMiB) else { throw InputValidationError("入站受控缓冲总预算（MiB）必须为 1–16384") }
        guard (1...64).contains(maxPreprocessing) else { throw InputValidationError("同时读体、解压、解析必须为 1–64") }
        guard (1...64).contains(maxDecompressions) else { throw InputValidationError("同时解压必须为 1–64") }
        guard (1...3600).contains(bodyIdleTimeoutSeconds) else { throw InputValidationError("读体空闲时限（秒）必须为 1–3600") }
        guard (1...86400).contains(bodyReadTimeoutSeconds) else { throw InputValidationError("读体总时限（秒）必须为 1–86400") }
        guard maxBufferedMiB >= maxBodyMiB + maxDecodedBodyMiB else { throw InputValidationError("入站总缓冲必须容纳原始体上限与解压输出上限之和") }
        guard bodyReadTimeoutSeconds >= bodyIdleTimeoutSeconds else { throw InputValidationError("读体总时限不得小于空闲时限") }
    }
}

public struct WebSocketPolicy: Codable, Equatable, Sendable {
    public var maxFrameMiB = 256
    public var maxMessageMiB = 256
    public var maxConnections = 4
    public var firstMessageTimeoutSeconds = 30
    public init() {}
    enum CodingKeys: String, CodingKey {
        case maxFrameMiB = "maxFrameMib"
        case maxMessageMiB = "maxMessageMib"
        case maxConnections
        case firstMessageTimeoutSeconds
    }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        maxFrameMiB = try c.decodeIfPresent(Int.self, forKey: .maxFrameMiB) ?? 256
        maxMessageMiB = try c.decodeIfPresent(Int.self, forKey: .maxMessageMiB) ?? 256
        maxConnections = try c.decodeIfPresent(Int.self, forKey: .maxConnections) ?? 4
        firstMessageTimeoutSeconds = try c.decodeIfPresent(Int.self, forKey: .firstMessageTimeoutSeconds) ?? 30
        try validate()
    }
    public func validate() throws {
        guard (1...1024).contains(maxFrameMiB) else { throw InputValidationError("单帧上限（MiB）必须为 1–1024") }
        guard (1...1024).contains(maxMessageMiB) else { throw InputValidationError("累计分片消息上限（MiB）必须为 1–1024") }
        guard (1...1024).contains(maxConnections) else { throw InputValidationError("业务连接上限必须为 1–1024") }
        guard (1...3600).contains(firstMessageTimeoutSeconds) else { throw InputValidationError("首个业务消息期限（秒）必须为 1–3600") }
        guard maxFrameMiB <= maxMessageMiB else { throw InputValidationError("WebSocket 帧上限不得超过消息上限") }
    }
}

public struct RequestPolicy: Codable, Equatable, Sendable {
    public var ingress = IngressPolicy()
    public var websocket = WebSocketPolicy()
    public var maxTotalAttempts = 0
    public var responseWaitTimeoutSeconds = 0
    public var maxConsecutiveNoResponse = 3
    public var noResponseCooldownSeconds = 300
    public var maxClientRetryAfterSeconds = 0
    public var uploadStallTimeoutSeconds = 0
    public var streamProtection = "prelude"
    public var streamBufferMiB = 16
    public var streamBufferChunks = 8192
    public var streamBufferSeconds = 0
    public var maxBufferedMiB = 128
    public var global = RequestLimits()
    public var toolLoop = ToolLoopPolicy()
    public var inboundTokens: [String: QuotaLimits] = [:]
    public var otlp = OtlpExportConfig()
    public var endpoints: [String: EndpointRequestPolicy] = [:]
    public init() {}
    enum CodingKeys: String, CodingKey {
        case ingress, websocket
        case maxTotalAttempts, responseWaitTimeoutSeconds, streamProtection, streamBufferChunks, streamBufferSeconds, global, endpoints
        case maxConsecutiveNoResponse, noResponseCooldownSeconds
        case maxClientRetryAfterSeconds, uploadStallTimeoutSeconds
        case toolLoop, inboundTokens, otlp
        case streamBufferMiB = "streamBufferMib"
        case maxBufferedMiB = "maxBufferedMib"
    }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        ingress = try c.decodeIfPresent(IngressPolicy.self, forKey: .ingress) ?? IngressPolicy()
        websocket = try c.decodeIfPresent(WebSocketPolicy.self, forKey: .websocket) ?? WebSocketPolicy()
        maxTotalAttempts = try c.decodeIfPresent(Int.self, forKey: .maxTotalAttempts) ?? 0
        responseWaitTimeoutSeconds = try c.decodeIfPresent(Int.self, forKey: .responseWaitTimeoutSeconds) ?? 0
        maxConsecutiveNoResponse = try c.decodeIfPresent(Int.self, forKey: .maxConsecutiveNoResponse) ?? 3
        noResponseCooldownSeconds = try c.decodeIfPresent(Int.self, forKey: .noResponseCooldownSeconds) ?? 300
        maxClientRetryAfterSeconds = try c.decodeIfPresent(Int.self, forKey: .maxClientRetryAfterSeconds) ?? 0
        uploadStallTimeoutSeconds = try c.decodeIfPresent(Int.self, forKey: .uploadStallTimeoutSeconds) ?? 0
        streamProtection = try c.decodeIfPresent(String.self, forKey: .streamProtection) ?? "prelude"
        streamBufferMiB = try c.decodeIfPresent(Int.self, forKey: .streamBufferMiB) ?? 16
        streamBufferChunks = try c.decodeIfPresent(Int.self, forKey: .streamBufferChunks) ?? 8192
        streamBufferSeconds = try c.decodeIfPresent(Int.self, forKey: .streamBufferSeconds) ?? 0
        maxBufferedMiB = try c.decodeIfPresent(Int.self, forKey: .maxBufferedMiB) ?? 128
        global = try c.decodeIfPresent(RequestLimits.self, forKey: .global) ?? RequestLimits()
        toolLoop = try c.decodeIfPresent(ToolLoopPolicy.self, forKey: .toolLoop) ?? ToolLoopPolicy()
        inboundTokens = try c.decodeIfPresent([String: QuotaLimits].self, forKey: .inboundTokens) ?? [:]
        otlp = try c.decodeIfPresent(OtlpExportConfig.self, forKey: .otlp) ?? OtlpExportConfig()
        endpoints = try c.decodeIfPresent([String: EndpointRequestPolicy].self, forKey: .endpoints) ?? [:]
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(ingress, forKey: .ingress)
        try c.encode(websocket, forKey: .websocket)
        try c.encode(maxTotalAttempts, forKey: .maxTotalAttempts)
        try c.encode(responseWaitTimeoutSeconds, forKey: .responseWaitTimeoutSeconds)
        try c.encode(maxConsecutiveNoResponse, forKey: .maxConsecutiveNoResponse)
        try c.encode(noResponseCooldownSeconds, forKey: .noResponseCooldownSeconds)
        if maxClientRetryAfterSeconds > 0 {
            try c.encode(maxClientRetryAfterSeconds, forKey: .maxClientRetryAfterSeconds)
        }
        if uploadStallTimeoutSeconds > 0 {
            try c.encode(uploadStallTimeoutSeconds, forKey: .uploadStallTimeoutSeconds)
        }
        try c.encode(streamProtection, forKey: .streamProtection)
        try c.encode(streamBufferMiB, forKey: .streamBufferMiB)
        try c.encode(streamBufferChunks, forKey: .streamBufferChunks)
        try c.encode(streamBufferSeconds, forKey: .streamBufferSeconds)
        try c.encode(maxBufferedMiB, forKey: .maxBufferedMiB)
        try c.encode(global, forKey: .global)
        if !toolLoop.isDefault {
            try c.encode(toolLoop, forKey: .toolLoop)
        }
        if !inboundTokens.isEmpty {
            try c.encode(inboundTokens, forKey: .inboundTokens)
        }
        if !otlp.isDefault {
            try c.encode(otlp, forKey: .otlp)
        }
        try c.encode(endpoints, forKey: .endpoints)
    }

    public func pruned() -> RequestPolicy {
        var copy = self
        copy.endpoints = endpoints.compactMapValues { $0.pruned() }
        copy.inboundTokens = inboundTokens.filter { !$0.value.isDefault }
        return copy
    }
}

public struct RequestTrace: Codable, Equatable, Sendable {
    public var steps: [RequestTraceStep]
    public var omitted: Int
}

public struct RequestTraceStep: Codable, Equatable, Sendable {
    public var atMs: Int
    public var action: String
    public var endpointId: String?
    public var detail: String
    public var durationMs: Int?
    public var label: String {
        ["plan": "规划", "candidate": "候选", "affinity": "会话归属", "rule": "分流规则", "queue": "排队", "attempt": "发送上游", "headers": "响应头",
         "buffer": "缓冲", "failure": "失败分类", "skip": "跳过", "admission_rejected": "本地限流",
         "retry_scheduled": "计划重试", "retry_wait": "重试等待", "stop": "停止", "first_chunk": "首个响应块",
         "complete": "完成"][action] ?? action
    }
    public var reason: String {
        ["configured_candidates": "按配置选择候选", "native": "原生转发", "translated": "协议转换",
         "admitted": "获得发送名额", "send": "开始发送", "received": "已收到响应头", "first_chunk_received": "已收到响应块", "transport_error": "连接失败",
         "terminal": "已收到终态", "first_output": "开始实时转发", "time_budget": "达到缓冲时限",
         "global_buffer_budget": "达到总缓冲额度", "chunk_budget": "达到响应块数上限", "byte_budget": "达到单流缓冲额度",
         "quota_exhausted": "额度耗尽", "credential": "鉴权错误", "model_unsupported": "模型不支持",
         "rate_limit": "暂时限流", "upstream_error": "上游错误", "queue_full": "队列已满", "queue_timeout": "排队超时",
         "attempt_budget": "达到总尝试上限", "response_wait_timeout": "代理响应等待达到上限", "backoff": "退避", "wait_completed": "等待结束",
         "no_response_retry_exhausted": "连续未收到响应，已停止向该入口重试",
         "same_group_capacity": "优先选择同组空闲入口", "session_group": "从当前会话调度组开始",
         "idle_timeout": "缓冲期间流空闲超时", "missing_terminal": "上游未发送终态",
         "retryable_terminal": "可重试的协议错误", "model_not_allowed": "模型不在白名单",
         "rate_limit_exceeded": "每分钟限流超限", "daily_request_quota_exceeded": "日请求配额超限",
         "daily_token_quota_exceeded": "日 Token 配额超限", "failed": "失败", "finished": "结束", "cancelled": "已取消"][detail] ?? detail
    }
}
