import SumpterCore
import SwiftUI

struct RuntimeEventInspector: View {
    let event: RuntimeEvent
    let chain: [RuntimeEvent]
    var liveStream: LiveStreamTelemetry? = nil
    @Binding var expanded: Set<String>
    var onClose: (() -> Void)?

    private let groups = [("routing", "路由与重试"), ("usage", "用量与缓存"), ("identity", "会话与代理"),
                          ("response", "请求与响应"), ("tools", "工具与通知"), ("advanced", "高级诊断")]
    private var notify: Bool { event.kind == "notify" }
    private var usage: ResponseUsage? { event.observedUsage }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(alignment: .center, spacing: 8) {
                Text("选中事件").font(.headline)
                Spacer(minLength: 8)
                if let onClose {
                    Button(action: onClose) {
                        Label("收起详情", systemImage: "xmark.circle")
                            .font(.caption.weight(.medium))
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                    .accessibilityLabel("收起选中事件详情")
                }
            }
            Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 12, verticalSpacing: 6) {
                InfoRow(title: "时间 / 类型", value: "\(RuntimeEventDisplay.dateTime(event.timestamp)) · \(RuntimeEventDisplay.kind(event.kind))")
                InfoRow(title: "客户端 / 项目", value: RuntimeEventDisplay.requestSummary(event))
                InfoRow(title: "请求源 IP", value: event.sourceIP ?? "—", copyable: event.sourceIP != nil)
                if notify { InfoRow(title: "Hook 类型", value: event.hookEvent ?? "—") }
                if !notify {
                    InfoRow(title: "客户端模型 / 入口", value: "\(event.clientModel ?? "—") · \(RuntimeEventDisplay.endpoint(event))")
                    InfoRow(title: event.kind == "upstream" ? "上游 HTTP" : "客户端 HTTP", value: RuntimeEventDisplay.httpStatus(event))
                        .foregroundStyle(RuntimeEventDisplay.httpStatusColor(event))
                    InfoRow(title: "最终结果", value: RuntimeEventDisplay.outcome(event))
                        .foregroundStyle(RuntimeEventDisplay.statusColor(event))
                    InfoRow(title: "TTFB / 总耗时", value: "\(event.ttfbMS.map { RuntimeEventPresentation.durationDisplay($0) } ?? "—") / \(RuntimeEventPresentation.durationDisplay(event.durationMS))")
                    if event.kind == "client", event.upstreamTTFBMS != nil || event.upstreamDurationMS != nil {
                        InfoRow(title: "上游 TTFB / 总耗时", value: "\(event.upstreamTTFBMS.map { RuntimeEventPresentation.durationDisplay($0) } ?? "—") / \(event.upstreamDurationMS.map { RuntimeEventPresentation.durationDisplay($0) } ?? "—")")
                    }
                    GridRow {
                        Text("缓存 / 用量").font(.callout).foregroundStyle(.secondary)
                            .frame(minWidth: 92, alignment: .trailing)
                        Text("\(event.cacheReadLabel)  \(Text(event.cacheReadHitRateLabel).font(.caption2.monospacedDigit()).foregroundColor(.secondary)) · \(event.usageSummaryLabel)")
                            .font(.callout)
                            .fixedSize(horizontal: false, vertical: true)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                }
            }
            let message = RuntimeEventDisplay.friendlyMessage(event)
            if !message.isEmpty || event.isFailed || event.failover {
                Text((event.failover ? "重试 / 故障转移 · " : "") + (message.isEmpty ? failureSummary : message))
                    .font(.callout).foregroundStyle(event.isFailed ? Color.red : Color.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            ForEach(groups.filter { !notify || ["identity", "tools", "advanced"].contains($0.0) }, id: \.0) { key, title in
                Divider()
                FullRowDisclosure(isExpanded: binding(key), label: {
                    VStack(alignment: .leading, spacing: 3) {
                        Text(title).font(.callout.weight(.semibold))
                        Text(summary(key)).font(.caption).foregroundStyle(.secondary)
                    }
                }) {
                    if event.detailsOmitted == true {
                        Text("正在加载详情…").font(.caption).foregroundStyle(.secondary)
                    } else {
                        content(key)
                    }
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .textSelection(.enabled)
    }

    private func binding(_ key: String) -> Binding<Bool> {
        let id = "\(event.id):\(key)"
        return Binding(get: { expanded.contains(id) }, set: { value in
            if value { expanded.insert(id) } else { expanded.remove(id) }
        })
    }

    private var failureSummary: String {
        event.failureKind.map(RuntimeEventPresentation.failureKindDisplay) ?? (event.isFailed ? "响应失败，原因未报告" : "")
    }

    private func summary(_ key: String) -> String {
        switch key {
        case "routing": "\(RuntimeEventDisplay.endpoint(event)) · \(chain.filter { $0.kind == "upstream" }.count) 次上游尝试"
        case "usage": event.cacheReadLabel
        case "identity": event.agentSummaryLabel ?? "会话、父子关系与归因来源"
        case "response": "\(event.requestMethod ?? "—") · \(RuntimeEventDisplay.httpStatus(event))"
        case "tools": event.toolCalls.map { "\($0.count) 种工具" } ?? event.hookEvent ?? "按需查看"
        default: "元数据、流观测与原始事件"
        }
    }

    private func usageRows() -> [(String, String?)] {
        let speed = RuntimeEventPresentation.outputSpeed(for: event, live: liveStream)
        let liveOutputLabel = (event.isInFlight && usage?.outputTokens == nil && (liveStream?.outputTokens ?? 0) > 0)
            ? "\(liveStream?.isEstimated == true ? "≈ " : "")\(RuntimeEventPresentation.tokenCountDisplay(liveStream?.outputTokens))"
            : nil
        var result: [(String, String?)] = [
            ("缓存读占比", event.cacheReadTokenRatio.map { $0.formatted(.percent.precision(.fractionLength(1))) }),
            ("缓存读状态", event.cacheRead?.statusLabel),
            ("缓存证据", event.cacheRead?.reasonLabel),
            ("缓存读计数", ["confirmed": "已确认", "provisional": "暂定，可能增加", "unknown": "未知"][event.cacheRead?.finality ?? "unknown"]),
            ("输入 token", usage?.inputTokens.map(String.init)),
            ("输出 token", usage?.outputTokens.map(String.init) ?? liveOutputLabel),
            ("输出速度", speed?.text),
            ("速度说明", speed?.help),
            ("有效输出窗口", event.streamTrace?.outputSpanMS.map { RuntimeEventPresentation.durationDisplay($0) }),
        ]
        if let pauseMS = event.streamTrace?.serverToolPauseMS, pauseMS > 0 {
            result.append(("服务端工具暂停", RuntimeEventPresentation.durationDisplay(pauseMS)))
        }
        result.append(contentsOf: [
            ("缓存读 token", usage?.cacheReadInputTokens.map(String.init)),
            ("缓存写 token", usage?.cacheCreationInputTokens.map(String.init)),
            ("推理 token（输出子集）", usage?.reasoningTokens.map(String.init)),
        ])
        return result
    }

    @ViewBuilder private func rows(_ fields: [(String, String?)]) -> some View {
        Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 12, verticalSpacing: 6) {
            ForEach(Array(fields.enumerated()), id: \.offset) { _, item in
                InfoRow(title: item.0, value: item.1 ?? "—", copyable: item.1 != nil)
            }
        }
    }

    @ViewBuilder private func content(_ key: String) -> some View {
        switch key {
        case "routing":
            rows([("客户端模型", event.clientModel), ("逻辑模型", event.effectiveModel), ("上游模型", event.upstreamModel),
                  ("入口", event.endpointName), ("模型组", event.modelGroupName ?? event.modelGroupID),
                  ("命中规则", event.featureRuleID), ("用途", RuntimeEventDisplay.purpose(event))])
            if let trace = event.requestTrace ?? chain.first(where: { $0.kind == "client" })?.requestTrace {
                Text("路由过程").font(.headline).padding(.top, 8)
                ForEach(Array(trace.steps.enumerated()), id: \.offset) { _, step in
                    HStack(alignment: .firstTextBaseline) {
                        Text("+\(step.atMs) ms").monospacedDigit().foregroundStyle(.secondary).frame(width: 85, alignment: .leading)
                        Text(step.label).frame(width: 90, alignment: .leading)
                        Text([step.endpointId, step.reason, step.durationMs.map { "\($0) ms" }].compactMap { $0 }.joined(separator: " · "))
                    }.font(.caption)
                }
                if trace.omitted > 0 { Text("另外 \(trace.omitted) 个步骤因记录上限省略。").font(.caption).foregroundStyle(.secondary) }
                Text("时间相对本次请求；计划重试不代表已再次发送，重叠阶段不直接相加。").font(.caption).foregroundStyle(.secondary)
            } else {
                Text("此记录没有路由过程；不补造旧记录的阶段耗时。").font(.caption).foregroundStyle(.secondary)
            }
        case "usage":
            rows(usageRows())
        case "identity":
            rows([("代理", event.agentSummaryLabel), ("客户端形态", RuntimeEventPresentation.clientVariant(event.clientVariant)), ("请求类型", RuntimeEventPresentation.observedRequestKind(event.requestKind)), ("归因依据", RuntimeEventPresentation.clientAttribution(event.clientAttribution)), ("代理角色", RuntimeEventPresentation.agentRole(event.agentRole)), ("请求 ID", event.requestID),
                  ("会话 ID", event.sessionID), ("会话来源", event.sessionSource), ("线程 ID", event.codexMetadata?.threadID),
                  ("回合 ID", event.codexMetadata?.turnID), ("父线程", event.parentThreadID ?? event.codexMetadata?.parentThreadID),
                  ("父回合", event.parentTurnID ?? event.codexMetadata?.parentTurnID), ("根回合", event.rootTurnID ?? event.codexMetadata?.rootTurnID),
                  ("Grok agent ID", event.grokMetadata?.agentID), ("项目来源", event.projectSource), ("工作区", event.clientDeclared?.workspace)])
        case "response":
            rows([("方法", event.requestMethod), ("路径", event.requestPath),
                  ("传输", RuntimeEventPresentation.transportDisplay(event.transport)),
                  ("协议", RuntimeEventPresentation.protocolPath(sourceFormat: event.sourceFormat, targetFormat: event.targetFormat, routeMode: event.routeMode)),
                  ("本层 HTTP", RuntimeEventDisplay.httpStatus(event)), ("直接上游 HTTP", event.upstreamStatusCode.map { "HTTP \($0)" }),
                  ("最终结果", RuntimeEventDisplay.outcome(event)), ("失败类型 / 阶段", failureSummary),
                  ("停止原因", event.streamTrace?.stopReason), ("超时阈值", event.timeoutMS.map { RuntimeEventPresentation.durationDisplay($0) }),
                  ("错误详情", event.failureDetail)])
        case "tools":
            rows([("工具名称（去重）", event.toolCalls?.joined(separator: "、")),
                  ("工具观测截断", event.streamTrace?.toolCallsTruncated == true ? "是" : "否"),
                  ("Hook 类型", event.hookEvent), ("通知文案", notify ? event.message : nil)])
        default:
            rows([("上游追踪 ID", event.upstreamRequestID), ("上游主机", event.upstreamHost), ("入口 ID", event.endpointID), ("事件 ID", event.id)])
            Button("复制完整事件 JSON") { _ = PasteboardCopy.write(eventJSON) }
            ScrollView { Text(eventJSON).font(.caption.monospaced()).frame(maxWidth: .infinity, alignment: .leading) }
                .frame(maxHeight: 480)
        }
    }

    private var eventJSON: String {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        return (try? encoder.encode(event)).flatMap { String(data: $0, encoding: .utf8) } ?? "无法编码事件"
    }
}
