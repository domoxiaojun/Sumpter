import Foundation

public enum ProviderModelCatalogError: Error, LocalizedError, Sendable {
    case invalidBaseURL
    /// 保留给旧调用方；当前模型目录探测允许无鉴权上游，不再主动抛出此错误。
    case missingAPIKey
    case noModels(String)

    public var errorDescription: String? {
        switch self {
        case .invalidBaseURL:
            "API 地址无效"
        case .missingAPIKey:
            "API Key 不能为空"
        case .noModels(let summary):
            summary.isEmpty ? "无可用 /models 端点" : summary
        }
    }
}

public enum ProviderModelCatalog {
    /// 未配置自定义值时的兼容默认 UA；实际探测优先使用入口配置。
    // Antigravity CLI 1.5.29, Gemini API key 模式；与 Rust 出站保持一致。
    static let geminiUserAgent = "google-genai-sdk/1.82.0 gl-go/go1.28-20261207-RC00 cl/1038649476 +747bcf6f41 X:fieldtrack,boringcrypto,nogolistexportnewformat,noruntimecgopurego"
    public static let userAgent = "claude-cli/2.1.220 (external, cli)"
    public static let candidatePaths = ["/v1/models", "/models", "/v1/model/list", "/api/v1/models"]
    public static let maxResponseBytes = 2 * 1024 * 1024
    public static let maxModelCount = 5_000

    /// 模型目录探测专用 session。出站行为面必须与 Rust 转发路径(`outbound.rs`)一致:
    /// 不读系统/环境代理、不跟随重定向、不用缓存。`URLSession.shared` 会走系统代理,
    /// 于是设了代理的机器上「获取模型」与真实转发走两条不同链路,探测结论不代表转发结果。
    ///
    /// 已知残余差异:URLSession 无法强制 HTTP/1.1(平台限制,h2 由 ALPN 自动协商),
    /// 而转发路径锁了 `http1_only()`。
    public static let directSession: URLSession = {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.connectionProxyDictionary = [:]
        configuration.requestCachePolicy = .reloadIgnoringLocalCacheData
        configuration.httpShouldUsePipelining = false
        return URLSession(configuration: configuration)
    }()

    /// 对齐转发路径的 `redirect::none()`:探测不跟随重定向。
    private static let redirectBlocker = CatalogRedirectBlocker()

    /// 系统配了代理时,在探测失败信息后追加的说明。
    ///
    /// 探测和转发一样禁用代理(见 `directSession`),所以在「只有走代理才能出网」的机器上
    /// 这里必然失败。不说明的话很容易被误读成上游挂了,而实际上真正的转发也走不通。
    /// 只报告检测到哪一类代理,不回显主机和端口(可能带内网地址或凭据)。
    static func systemProxyHint(
        settings: [String: Any]? = CFNetworkCopySystemProxySettings()?
            .takeRetainedValue() as? [String: Any]
    ) -> String? {
        guard let settings else { return nil }
        var kinds: [String] = []
        if settings[kCFNetworkProxiesHTTPEnable as String] as? Int == 1 {
            kinds.append("HTTP 代理")
        }
        if settings[kCFNetworkProxiesHTTPSEnable as String] as? Int == 1 {
            kinds.append("HTTPS 代理")
        }
        if settings[kCFNetworkProxiesProxyAutoConfigEnable as String] as? Int == 1 {
            kinds.append("自动代理配置(PAC)")
        }
        guard !kinds.isEmpty else { return nil }
        return "(系统启用了\(kinds.joined(separator: "、")):模型探测与实际转发一样不走代理,"
            + "所以这里失败并不代表上游可用——需要代理才能出网的话,转发同样不通)"
    }

    /// 汇总失败原因,并在系统配了代理时补一句口径说明。
    /// `hint` 可注入,便于在不依赖本机真实网络偏好设置的情况下测试拼接。
    static func summarize(_ errors: [String], hint: String? = systemProxyHint()) -> String {
        let summary = errors.prefix(4).joined(separator: "；")
        guard let hint else { return summary }
        return summary + hint
    }

    public static func modelIDs(from data: Data) throws -> [String] {
        let object = try JSONSerialization.jsonObject(with: data)
        return modelIDs(fromJSONObject: object)
    }

    public static func modelIDs(fromJSONObject object: Any) -> [String] {
        func visit(_ value: Any, into ids: inout Set<String>, depth: Int) {
            guard depth <= 8, ids.count < maxModelCount else { return }
            if let string = value as? String {
                let trimmed = string.trimmingCharacters(in: .whitespacesAndNewlines)
                if !trimmed.isEmpty { ids.insert(trimmed) }
                return
            }
            if let array = value as? [Any] {
                array.forEach { visit($0, into: &ids, depth: depth + 1) }
                return
            }
            guard let dictionary = value as? [String: Any] else { return }
            let before = ids.count
            for key in ["data", "models", "result", "items", "results"] {
                if let child = dictionary[key] { visit(child, into: &ids, depth: depth + 1) }
            }
            if ids.count == before {
                for key in ["id", "slug", "name", "model", "model_id"] {
                    if let model = dictionary[key] as? String {
                        visit(model, into: &ids, depth: depth + 1)
                        break
                    }
                }
            }
            if ids.count == before, let entries = dictionary["models"] as? [String: Any] {
                entries.keys.forEach { ids.insert($0) }
            }
            if ids.count == before,
               !dictionary.isEmpty,
               ["data", "models", "result", "items", "results"].allSatisfy({ dictionary[$0] == nil }),
               dictionary.values.allSatisfy({ $0 is [String: Any] || $0 is NSNull }) {
                dictionary.keys.forEach { ids.insert($0) }
            }
        }

        var ids = Set<String>()
        visit(object, into: &ids, depth: 0)
        return ids.sorted().prefix(maxModelCount).map { $0 }
    }

    /// Resolve candidate paths against the configured base path. A base URL
    /// ending in `/v1` must not produce `/v1/v1/models`; custom prefixes such
    /// as `/apps/anthropic` are retained for every candidate.
    static func candidateURLs(baseURL: URL, protocolMode: ProviderProtocol = .openai) -> [URL] {
        if protocolMode == .gemini {
            var components = URLComponents(url: baseURL, resolvingAgainstBaseURL: false)
            let prefix = baseURL.path.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
            let versioned = ["v1", "v1beta", "v1alpha"].contains(prefix.split(separator: "/").last.map(String.init) ?? "")
            components?.path = (prefix.isEmpty ? "" : "/" + prefix) + (versioned ? "/models" : "/v1beta/models")
            components?.queryItems = [URLQueryItem(name: "pageSize", value: "1000")]
            components?.fragment = nil
            if let url = components?.url { return [url] }
            return []
        }
        let prefix = baseURL.path.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
        let prefixPath = prefix.isEmpty ? "" : "/\(prefix)"
        var paths: [String] = []
        func append(_ candidate: String) {
            let path: String
            if prefixPath.hasSuffix("/v1") && candidate.hasPrefix("/v1/") {
                path = prefixPath + String(candidate.dropFirst(3))
            } else {
                path = prefixPath + candidate
            }
            if !paths.contains(path) { paths.append(path) }
        }
        append("/v1/models")
        append("/models")
        append("/v1/model/list")
        if prefixPath.isEmpty { append("/api/v1/models") }
        return paths.compactMap { path in
            var components = URLComponents(url: baseURL, resolvingAgainstBaseURL: false)
            components?.path = path
            components?.query = nil
            components?.fragment = nil
            return components?.url
        }
    }

    struct ProbeIdentity {
        let protocolMode: ProviderProtocol
        let userAgent: String
    }

    static func probeIdentities(mode: EndpointProtocolMode, settings: UserAgentSettings) -> [ProbeIdentity] {
        let protocols: [ProviderProtocol]
        if mode == .anthropic {
            protocols = [.anthropic, .openai]
        } else if let fixed = mode.fixedProtocol {
            protocols = [fixed]
        } else {
            protocols = [.openai, .anthropic, .gemini]
        }
        return protocols.map { proto in
            let rule: UserAgentRule
            switch proto {
            case .anthropic: rule = settings.anthropic
            case .openai, .openaiResponses: rule = settings.openai
            case .gemini: rule = settings.gemini
            }
            let configured = rule.value.trimmingCharacters(in: .whitespacesAndNewlines)
            return ProbeIdentity(protocolMode: proto, userAgent: configured.isEmpty
                ? (proto == .anthropic ? userAgent : proto == .gemini ? geminiUserAgent : "codex_cli_rs/0.5.0") : configured)
        }
    }

    public static func fetch(
        baseURL: URL,
        apiKey: String,
        timeout: TimeInterval = 3,
        overallDeadline: TimeInterval = 12,
        session: URLSession = directSession,
        protocolMode: EndpointProtocolMode = .anthropic,
        userAgentSettings: UserAgentSettings = UserAgentSettings()
    ) async throws -> [String] {
        let key = apiKey.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let scheme = baseURL.scheme?.lowercased(),
              (scheme == "http" || scheme == "https"),
              baseURL.host != nil,
              baseURL.user == nil,
              baseURL.password == nil,
              baseURL.query == nil,
              baseURL.fragment == nil else {
            throw ProviderModelCatalogError.invalidBaseURL
        }

        // 无 API Key 也要尝试无鉴权目录端点：本地/内网兼容服务常故意不要求
        // 鉴权。带 Key 时先复用 Rust 数据面同时发送的两种鉴权头，再尝试
        // 单头兼容组合；无 Key 时每个候选路径只发一次。
        let identities = probeIdentities(mode: protocolMode, settings: try userAgentSettings.validated())
        var errors: [String] = []
        var discovered = Set<String>()
        let deadline = Date().addingTimeInterval(overallDeadline)

        identitiesLoop: for (index, identity) in identities.enumerated() {
            let budget = max(0, deadline.timeIntervalSinceNow) / Double(identities.count - index)
            let identityDeadline = Date().addingTimeInterval(budget)
            for headers in authenticationHeaderSets(for: key, protocolMode: identity.protocolMode) {
                for url in candidateURLs(baseURL: baseURL, protocolMode: identity.protocolMode) {
                    let path = url.path
                    let remaining = identityDeadline.timeIntervalSinceNow
                    if remaining <= 0 {
                        errors.append("目录身份探测超时，继续其它身份")
                        continue identitiesLoop
                    }
                    var request = URLRequest(url: url, timeoutInterval: min(timeout, remaining))
                    for (header, value) in headers where !header.isEmpty {
                        request.setValue(value, forHTTPHeaderField: header)
                    }
                    request.setValue("application/json", forHTTPHeaderField: "Accept")
                    request.setValue("identity", forHTTPHeaderField: "Accept-Encoding")
                    request.setValue("close", forHTTPHeaderField: "Connection")
                    if identity.protocolMode == .anthropic {
                        request.setValue("2023-06-01", forHTTPHeaderField: "anthropic-version")
                    }
                    request.setValue(identity.userAgent, forHTTPHeaderField: "User-Agent")
                    do {
                        let (data, response) = try await session.data(for: request, delegate: redirectBlocker)
                        let status = (response as? HTTPURLResponse)?.statusCode ?? 200
                        guard status == 200 else {
                            errors.append("\(path) HTTP \(status)")
                            continue
                        }
                        guard data.count <= maxResponseBytes else {
                            errors.append("\(path) 响应过大(>\(maxResponseBytes / 1024) KiB)")
                            continue
                        }
                        let ids = try await paginatedModelIDs(
                            firstPage: data, request: request, session: session,
                            protocolMode: identity.protocolMode, deadline: identityDeadline, timeout: timeout
                        )
                        if !ids.isEmpty {
                            for id in ids where discovered.count < maxModelCount {
                                discovered.insert(id)
                            }
                            continue identitiesLoop
                        }
                        errors.append("\(path) 200 但无模型列表")
                    } catch {
                        if Task.isCancelled { throw CancellationError() }
                        errors.append("\(path) \(String(error.localizedDescription.prefix(50)))")
                    }
                }
            }
        }
        if !discovered.isEmpty { return discovered.sorted() }
        throw ProviderModelCatalogError.noModels(summarize(dedupedErrors(errors)))
    }

    private static func dedupedErrors(_ errors: [String]) -> [String] {
        var unique: [String] = []
        for error in errors where !unique.contains(error) {
            unique.append(error)
        }
        return unique
    }

    /// 返回目录探测使用的鉴权组合；空 Key 用一个空头标记表示无鉴权请求。
    /// 设为 internal 便于纯单元测试锁定“空 Key 不再短路、且不发空头”的契约。
    static func authenticationHeaders(for key: String) -> [(String, String)] {
        let trimmed = key.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            return [("", "")]
        }
        return [
            ("x-api-key", trimmed),
            ("Authorization", "Bearer \(trimmed)"),
            ("Authorization", "x-api-key \(trimmed)")
        ]
    }

    /// 探测优先复用数据面同时发送的两种鉴权头；随后保留单头兼容重试。
    static func authenticationHeaderSets(for key: String, protocolMode: ProviderProtocol = .openai) -> [[(String, String)]] {
        let trimmed = key.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return [[]] }
        if protocolMode == .gemini {
            if trimmed.hasPrefix("Bearer ") {
                return [[("Authorization", "Bearer " + trimmed.dropFirst(7).trimmingCharacters(in: .whitespacesAndNewlines))]]
            }
            return [[("x-goog-api-key", trimmed)]]
        }
        return [
            [("Authorization", "Bearer \(trimmed)"), ("x-api-key", trimmed)],
            [("x-api-key", trimmed)],
            [("Authorization", "Bearer \(trimmed)")],
            [("Authorization", "x-api-key \(trimmed)")],
        ]
    }

    private static func paginatedModelIDs(
        firstPage: Data, request: URLRequest, session: URLSession,
        protocolMode: ProviderProtocol, deadline: Date, timeout: TimeInterval
    ) async throws -> [String] {
        guard protocolMode == .gemini else { return try modelIDs(from: firstPage) }
        var data = firstPage
        var totalBytes = 0
        var itemCount = 0
        var seen = Set<String>()
        var ids = Set<String>()
        while true {
            try Task.checkCancellation()
            totalBytes += data.count
            guard totalBytes <= maxResponseBytes else {
                throw ProviderModelCatalogError.noModels("Gemini 模型目录分页总响应过大")
            }
            let object = try JSONSerialization.jsonObject(with: data)
            if let items = (object as? [String: Any])?["models"] as? [Any] {
                itemCount += items.count
            }
            guard itemCount <= maxModelCount else {
                throw ProviderModelCatalogError.noModels("Gemini 模型目录数量超限")
            }
            for id in modelIDs(fromJSONObject: object) {
                ids.insert(id.hasPrefix("models/") ? String(id.dropFirst(7)) : id)
            }
            let dictionary = object as? [String: Any]
            guard let rawToken = dictionary?["nextPageToken"], !(rawToken is NSNull) else { break }
            guard let token = rawToken as? String else {
                throw ProviderModelCatalogError.noModels("Gemini nextPageToken 必须是字符串")
            }
            if token.isEmpty { break }
            guard dictionary?["models"] is [Any], seen.insert(token).inserted, seen.count <= 100 else {
                throw ProviderModelCatalogError.noModels("Gemini 模型目录分页重复或无效")
            }
            let remaining = deadline.timeIntervalSinceNow
            guard remaining > 0, let url = request.url,
                  var components = URLComponents(url: url, resolvingAgainstBaseURL: false) else {
                throw ProviderModelCatalogError.noModels("Gemini 模型目录分页超时")
            }
            components.queryItems = (components.queryItems ?? []) + [URLQueryItem(name: "pageToken", value: token)]
            components.percentEncodedQuery = components.percentEncodedQuery?.replacingOccurrences(of: "+", with: "%2B")
            var next = request
            next.url = components.url
            next.timeoutInterval = min(timeout, remaining)
            let (page, response) = try await session.data(for: next, delegate: redirectBlocker)
            let status = (response as? HTTPURLResponse)?.statusCode ?? 200
            guard status == 200 else {
                throw ProviderModelCatalogError.noModels("Gemini 模型目录分页 HTTP \(status)")
            }
            guard let pageObject = try JSONSerialization.jsonObject(with: page) as? [String: Any],
                  pageObject["models"] is [Any] else {
                throw ProviderModelCatalogError.noModels("Gemini 模型目录分页缺少 models 数组")
            }
            data = page
        }
        return ids.sorted()
    }
}

/// 探测请求不跟随重定向,与转发路径 `reqwest::redirect::Policy::none()` 对齐。
/// 上游把 `/v1/models` 重定向到别处时,探测若跟随会给出转发拿不到的「可用」假象。
final class CatalogRedirectBlocker: NSObject, URLSessionTaskDelegate, Sendable {
    func urlSession(
        _ session: URLSession,
        task: URLSessionTask,
        willPerformHTTPRedirection response: HTTPURLResponse,
        newRequest request: URLRequest
    ) async -> URLRequest? {
        nil
    }
}
