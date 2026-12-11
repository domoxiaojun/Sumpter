import SumpterCore
import SwiftUI

struct ProviderAccountEditorSheet: View {
    @ObservedObject var model: AppModel
    let providerName: String
    let row: EndpointDisplayRow?
    let onClose: () -> Void

    @State private var idText: String
    @State private var name: String
    @State private var baseURL: String
    @State private var resolveIP: String
    @State private var proxyURL: String
    @State private var customHeadersText: String
    @State private var protocolName: String
    @State private var enabled: Bool
    @State private var apiKey: String
    @State private var priorityText: String
    @State private var stickyGroup: String
    @State private var keepAlive: Bool
    @State private var livePassthrough: Bool
    @State private var anthropicUA: String
    @State private var openaiUA: String
    @State private var geminiUA: String
    @State private var anthropicUAMode: UserAgentMode
    @State private var openaiUAMode: UserAgentMode
    @State private var geminiUAMode: UserAgentMode
    @State private var submission = SubmissionState.idle
    @State private var showPricingEditor = false

    init(
        model: AppModel,
        providerName: String,
        row: EndpointDisplayRow?,
        onClose: @escaping () -> Void
    ) {
        self.model = model
        self.providerName = providerName
        self.row = row
        self.onClose = onClose
        _idText = State(initialValue: row?.id ?? "")
        _name = State(initialValue: row?.name ?? "")
        _baseURL = State(initialValue: row?.baseURL ?? "https://")
        _resolveIP = State(initialValue: row?.resolveIP ?? "")
        _proxyURL = State(initialValue: row?.proxyURL ?? "")
        _customHeadersText = State(initialValue: row?.customHeadersEditorText ?? "")
        _protocolName = State(initialValue: row?.protocolName ?? EndpointProtocolMode.auto.rawValue)
        _enabled = State(initialValue: row?.enabled ?? true)
        _apiKey = State(initialValue: row?.apiKey ?? "")
        _priorityText = State(initialValue: row?.priorityText ?? "0")
        _stickyGroup = State(initialValue: row?.stickyGroup ?? "")
        // 新入口默认开启；编辑已有入口时保留磁盘中的显式值。
        _keepAlive = State(initialValue: row?.keepAlive ?? true)
        _livePassthrough = State(initialValue: row?.livePassthrough ?? false)
        _anthropicUA = State(initialValue: row?.userAgent.anthropic.value ?? "")
        _openaiUA = State(initialValue: row?.userAgent.openai.value ?? "")
        _geminiUA = State(initialValue: row?.userAgent.gemini.value ?? "")
        _anthropicUAMode = State(initialValue: row?.userAgent.anthropic.mode ?? .auto)
        _openaiUAMode = State(initialValue: row?.userAgent.openai.mode ?? .auto)
        _geminiUAMode = State(initialValue: row?.userAgent.gemini.mode ?? .auto)
    }

    var body: some View {
        SheetShell(
            title: row == nil ? "添加 Provider" : "编辑 Provider",
            primaryTitle: submission.isSubmitting ? "保存中..." : (row == nil ? "添加" : "保存"),
            primaryDisabled: submission.isSubmitting || !canSubmit,
            onCancel: onClose,
            onSubmit: submit
        ) {
            VStack(alignment: .leading, spacing: 12) {
                if row == nil {
                    Text("新入口仅加入入口库；请到模型组手动添加入口并选择承接范围。")
                        .font(.caption).foregroundStyle(.secondary)
                }
                FormLine(title: "Provider") {
                    Text(providerName)
                        .foregroundStyle(.secondary)
                }
                FormLine(title: "入口 ID") {
                    if let row {
                        Text(row.id)
                            .font(.callout.monospaced())
                            .foregroundStyle(.secondary)
                            .textSelection(.enabled)
                    } else {
                        TextField("留空则按名称自动生成", text: $idText)
                    }
                }
                FormLine(title: "名称") {
                    TextField("名称", text: $name)
                }
                FormLine(title: "入口状态") {
                    Toggle("启用", isOn: $enabled).labelsHidden()
                }
                FormLine(title: "API 地址") {
                    TextField("https://api.example.com", text: $baseURL)
                }
                FormLine(title: "指定解析 IP") {
                    VStack(alignment: .leading, spacing: 2) {
                        TextField("留空使用系统 DNS", text: $resolveIP)
                        Text("连接固定 IPv4/IPv6 地址；Host、HTTPS SNI、证书校验和 WebSocket 握手仍使用 API 地址中的域名。")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                FormLine(title: "出站代理 URL") {
                    VStack(alignment: .leading, spacing: 2) {
                        TextField("留空直连（支持 http://、https://、socks5://、socks5h://）", text: $proxyURL)
                        Text("按入口设置出站代理，同时应用于上游转发与模型目录拉取；可包含用户名和密码，摘要视图会自动脱敏。")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
                FormLine(title: "自定义请求头") {
                    VStack(alignment: .leading, spacing: 4) {
                        TextEditor(text: $customHeadersText)
                            .font(.body.monospaced())
                            .frame(minHeight: 70)
                            .overlay(
                                RoundedRectangle(cornerRadius: 6)
                                    .stroke(Color.secondary.opacity(0.25), lineWidth: 1)
                            )
                        Text("每行一条（Header-Name: value），注入该入口的上游请求与模型目录拉取，按名称覆盖默认请求头。禁止覆写 host、content-length、transfer-encoding、connection、keep-alive、te、trailer、upgrade、proxy-connection、proxy-authorization。")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
                FormLine(title: "API Key") {
                    VStack(alignment: .leading, spacing: 2) {
                        RevealableSecureField(placeholder: "留空 = 无鉴权转发", text: $apiKey)
                        Text(row == nil
                            ? "留空则不发鉴权头(适合本地/内网无鉴权上游);是否需要鉴权请按上游服务要求配置。"
                            : "已保存的 Key 已经填在这里,点右侧眼睛看完整值;清空再保存 = 该入口改为无鉴权转发。")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                FormLine(title: "入口协议") {
                    VStack(alignment: .leading, spacing: 2) {
                        Picker("入口协议", selection: $protocolName) {
                            ForEach(EndpointProtocolMode.allCases, id: \.rawValue) { item in
                                Text(item.displayName).tag(item.rawValue)
                            }
                        }
                        .labelsHidden()
                        .frame(width: 190, alignment: .leading)
                        Text("自动会按请求入口选择 Anthropic、OpenAI Chat、Responses 或 Gemini；固定协议用于指定上游格式。")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
                FormLine(title: "上游 User-Agent") {
                    VStack(alignment: .leading, spacing: 6) {
                        userAgentLine("Anthropic", mode: $anthropicUAMode, value: $anthropicUA)
                        userAgentLine("OpenAI（Chat / Responses）", mode: $openaiUAMode, value: $openaiUA)
                        userAgentLine("Gemini", mode: $geminiUAMode, value: $geminiUA)
                        Text("自动保留客户端非空 UA，缺失时补填写值；自动留空沿用现有行为，强覆盖留空使用默认 UA。最多 512 字节，不能包含换行或控制字符。")
                            .font(.caption).foregroundStyle(.secondary)
                        Text("获取模型：固定协议使用对应 UA；自动协议依次尝试不同 UA，总超时 12 秒。")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                }
                FormLine(title: "优先级") {
                    VStack(alignment: .leading, spacing: 2) {
                        TextField("0", text: $priorityText)
                            .frame(width: 100)
                        Text("数值越小越优先；同级按入口配置顺序。新入口默认 0。")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                FormLine(title: "粘性分组") {
                    VStack(alignment: .leading, spacing: 2) {
                        TextField("留空则使用入口 ID 作为独立粘性组", text: $stickyGroup)
                        Text("留空入口也参与统一 Provider 分流；同组入口共享会话粘性，传输失败不会建立账号级冷却。")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                FormLine(title: "连接复用") {
                    VStack(alignment: .leading, spacing: 2) {
                        Toggle("启用 Keep-Alive", isOn: $keepAlive)
                            .labelsHidden()
                        Text("新入口默认启用；可按入口关闭。启用后复用该入口的出站连接，减少重复 TCP/TLS 握手。")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                FormLine(title: "原生能力") {
                    VStack(alignment: .leading, spacing: 2) {
                        Toggle("Live / Realtime 原样透传", isOn: $livePassthrough)
                            .labelsHidden()
                        Text("用于上游不在模型目录公开语音模型的入口；只声明路由能力，不把私有模型加入模型列表。")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                FormLine(title: "成本价格") {
                    VStack(alignment: .leading, spacing: 6) {
                        Button {
                            showPricingEditor = true
                        } label: {
                            Label("编辑此入口价格", systemImage: "yensign.circle")
                        }
                        .disabled(row == nil)
                        .frame(minHeight: 44)
                        Text(row == nil
                            ? "请先保存入口，再为该入口维护输入、输出和缓存价格。"
                            : "价格按此入口的模型分别维护；未配置专属价格时使用全局回退。")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
                SheetErrorText(submission.errorText)
            }
        }
        .sheet(isPresented: $showPricingEditor) {
            RuntimePricingEditor(model: model, endpointID: row?.id)
        }
    }

    // 空 API Key 合法(= 无鉴权转发),不再拦提交。
    private var canSubmit: Bool {
        !name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty &&
            !baseURL.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    private func submit() {
        guard submission.begin() else { return }
        Task {
            do {
                let priority = try parsePriority(priorityText)
                if let row {
                    try await model.updateProviderAccount(
                        id: row.id,
                        name: name,
                        baseURLText: baseURL,
                        resolveIPText: resolveIP,
                        protocolName: protocolName,
                        enabled: enabled,
                        apiKey: apiKey,
                        priority: priority,
                        stickyGroup: stickyGroup,
                        keepAlive: keepAlive,
                        livePassthrough: livePassthrough,
                        userAgent: userAgentSettings,
                        proxyURLText: proxyURL,
                        customHeadersText: customHeadersText
                    )
                } else {
                    try await model.addProviderAccount(
                        idText: idText,
                        name: name,
                        baseURLText: baseURL,
                        resolveIPText: resolveIP,
                        protocolName: protocolName,
                        enabled: enabled,
                        apiKey: apiKey,
                        priority: priority,
                        stickyGroup: stickyGroup,
                        keepAlive: keepAlive,
                        livePassthrough: livePassthrough,
                        userAgent: userAgentSettings,
                        proxyURLText: proxyURL,
                        customHeadersText: customHeadersText
                    )
                }
                submission.succeed()
                onClose()
            } catch {
                submission.fail(error.localizedDescription)
            }
        }
    }

    private func parsePriority(_ text: String) throws -> Int {
        let cleaned = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let value = Int(cleaned), value >= 0 else {
            throw AppModelError.invalidInput("优先级必须是非负整数")
        }
        return value
    }

    private var userAgentSettings: UserAgentSettings {
        UserAgentSettings(
            anthropic: UserAgentRule(mode: anthropicUAMode, value: anthropicUA),
            openai: UserAgentRule(mode: openaiUAMode, value: openaiUA),
            gemini: UserAgentRule(mode: geminiUAMode, value: geminiUA)
        )
    }

    @ViewBuilder
    private func userAgentLine(
        _ label: String,
        mode: Binding<UserAgentMode>,
        value: Binding<String>
    ) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                Text(label).font(.caption)
                Spacer(minLength: 4)
                Picker("\(label) UA 模式", selection: mode) {
                    Text("自动").tag(UserAgentMode.auto)
                    Text("强覆盖").tag(UserAgentMode.forced)
                }.labelsHidden().frame(width: 90)
            }
            TextField("填写 UA，留空沿用默认行为", text: value)
                .accessibilityLabel("\(label) User-Agent")
        }
    }
}

struct SheetErrorText: View {
    let text: String

    init(_ text: String) {
        self.text = text
    }

    var body: some View {
        if !text.isEmpty {
            Text(text)
                .font(.caption)
                .foregroundStyle(.red)
                .fixedSize(horizontal: false, vertical: true)
                .padding(.leading, 122)
        }
    }
}
