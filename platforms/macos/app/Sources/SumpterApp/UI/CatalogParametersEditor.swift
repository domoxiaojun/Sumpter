import SumpterCore
import SwiftUI

extension ModelParameters {
    var displayFields: [String: String] {
        ["force": force == true ? "true" : nil, "contextWindow": contextWindow.map(String.init), "maxContextWindow": maxContextWindow.map(String.init),
         "maxOutputTokens": maxOutputTokens.map(String.init), "reasoningLevels": reasoningLevels?.joined(separator: ","),
         "defaultReasoningLevel": defaultReasoningLevel, "inputModalities": inputModalities?.joined(separator: ","),
         "outputModalities": outputModalities?.joined(separator: ",")].compactMapValues { $0 }
    }

    static func readFields(_ fields: [String: String]) throws -> ModelParameters? {
        let values = fields.mapValues { $0.trimmingCharacters(in: .whitespacesAndNewlines) }.filter { !$0.value.isEmpty }
        guard values.keys.contains(where: { $0 != "force" }) else { return nil }
        func number(_ key: String) throws -> Int? {
            guard let text = values[key] else { return nil }
            guard let n = Int(text), n > 0, n <= Int32.max else { throw AppModelError.invalidInput("窗口及输出上限须为正整数") }
            return n
        }
        func list(_ key: String) -> [String]? {
            values[key]?.split(separator: ",").map { $0.trimmingCharacters(in: .whitespaces).lowercased() }
        }
        var result = ModelParameters()
        result.force = values["force"] == "true" ? true : nil
        result.contextWindow = try number("contextWindow")
        result.maxContextWindow = try number("maxContextWindow")
        result.maxOutputTokens = try number("maxOutputTokens")
        result.reasoningLevels = list("reasoningLevels")
        result.defaultReasoningLevel = values["defaultReasoningLevel"]?.lowercased()
        result.inputModalities = list("inputModalities")
        result.outputModalities = list("outputModalities")
        if let levels = result.reasoningLevels {
            guard !levels.isEmpty, levels.count <= 32, Set(levels).count == levels.count,
                  levels.allSatisfy({ ReasoningEffort(rawValue: $0) != nil }) else { throw AppModelError.invalidInput("推理档位格式无效或重复") }
        }
        if let level = result.defaultReasoningLevel, ReasoningEffort(rawValue: level) == nil || result.reasoningLevels?.contains(level) == false {
            throw AppModelError.invalidInput("默认档位不在支持列表中")
        }
        return result
    }
}

struct CatalogParametersEditor: View {
    @ObservedObject var model: AppModel
    let endpointID: String
    let pattern: String
    @Binding var metadataModel: String
    @Binding var parameters: [String: String]
    private let fields = [("contextWindow", "默认窗口"), ("maxContextWindow", "最大窗口"), ("maxOutputTokens", "最大输出"),
                          ("reasoningLevels", "推理档位"), ("defaultReasoningLevel", "默认档位"), ("inputModalities", "输入模态"), ("outputModalities", "输出模态")]
    var body: some View {
        let detail = model.modelCatalogStatus?.modelDetails.first { $0.endpointID == endpointID && $0.clientPattern == pattern }
        DisclosureGroup("目录参数 · \(detail?.status ?? "自动匹配")") {
            VStack(alignment: .leading, spacing: 8) {
                Text("仅修改目录声明，不改变请求名。留空自动，多个值用英文逗号分隔。")
                FormLine(title: "规范型号") { TextField(detail?.canonical ?? "自动匹配", text: $metadataModel) }
                ForEach(fields, id: \.0) { key, title in
                    FormLine(title: title) {
                        TextField("自动", text: Binding(get: { parameters[key] ?? "" }, set: { parameters[key] = $0 }))
                        if let detail {
                            Text("\(detail.parameters.displayFields[key] ?? "未知") · \(detail.sources[key] ?? "兼容默认")")
                                .foregroundStyle(.secondary).textSelection(.enabled)
                        }
                    }
                }
                if let detail {
                    Text("上游声明速度：\(tierLabel(detail.serviceTiers)) · Responses 共同速度：\(tierLabel(detail.effectiveTiers))")
                    if let effective = detail.effectiveParameters {
                        Text("Codex / Responses：默认窗口 \(effective.displayFields["contextWindow"] ?? "未知") · 最大窗口 \(effective.displayFields["maxContextWindow"] ?? "未知") · 最大输出 \(effective.displayFields["maxOutputTokens"] ?? "未知") · 推理 \(detail.effectiveEfforts.map { $0.isEmpty ? "无共同档位" : $0.joined(separator: "、") } ?? "未知")")
                    }
                    ForEach(detail.routeNotes ?? [], id: \.self) { note in Text(note).foregroundStyle(.orange) }
                }
                Toggle("强制覆盖上游声明（可能导致请求失败，不会开通权限）", isOn: Binding(
                    get: { parameters["force"] == "true" },
                    set: { parameters["force"] = $0 ? "true" : nil }
                ))
                if let ref = detail?.reference {
                    let fields = ref.spec.parameters.displayFields
                    let reasoning = fields["reasoningLevels"] ?? ref.spec.reasoning.map { $0 ? "支持" : "不支持" } ?? "未知"
                    Text("\(ref.source) · 模型规格").fontWeight(.semibold)
                    Text("总上下文 \(ref.spec.totalContext.map(String.init) ?? "未知") · 最大输入 \(ref.spec.maxInputTokens.map(String.init) ?? "未知") · 最大输出 \(fields["maxOutputTokens"] ?? "未知")")
                    Text("输入 \(fields["inputModalities"] ?? "未知") · 输出 \(fields["outputModalities"] ?? "未知") · 推理 \(reasoning)")
                    Text("速度 \(tierLabel(ref.spec.serviceTiers?.isEmpty == true ? nil : ref.spec.serviceTiers)) · 公开规格不代表账号已开通，未自动启用加速。")
                }
                if let conflicts = detail?.conflicts, !conflicts.isEmpty {
                    Text("来源差异：" + conflicts.joined(separator: "、")).foregroundStyle(.orange)
                }
                HStack {
                    Button("恢复自动") { metadataModel = ""; parameters = [:] }
                    Button("刷新目录") { model.triggerModelCatalogRefresh() }.disabled(model.modelCatalogBusy)
                }
            }.font(.caption).padding(.top, 6)
        }.onAppear { if !model.modelCatalogBusy { model.refreshModelCatalogStatus() } }
    }
}

private func tierLabel(_ tiers: [String]?) -> String {
    guard let tiers else { return "未知" }
    return tiers.isEmpty ? "无" : tiers.map { ["priority": "Fast", "ultrafast": "Ultrafast"][$0] ?? $0 }.joined(separator: "、")
}

func catalogEffort(_ value: String) throws -> ReasoningEffort? {
    guard !value.isEmpty else { return nil }
    guard let effort = ReasoningEffort(rawValue: value) else { throw AppModelError.invalidInput("推理档位格式无效") }
    return effort
}

struct CatalogEffortChoice: View {
    @ObservedObject var model: AppModel
    let endpointID: String
    let pattern: String
    @Binding var choice: String
    var manualLevels: String?

    private var levels: [String]? {
        if let text = manualLevels, !text.isEmpty {
            return text.split(separator: ",").compactMap {
                ReasoningEffort(rawValue: $0.trimmingCharacters(in: .whitespaces))?.rawValue
            }.reduce(into: []) { if !$0.contains($1) { $0.append($1) } }
        }
        let row = model.modelCatalogStatus?.modelDetails.first {
            (endpointID.isEmpty || $0.endpointID == endpointID) && $0.clientPattern == pattern
        }
        if endpointID.isEmpty { return row?.effectiveEfforts }
        return row?.sources["reasoningLevels"] == nil ? nil : row?.parameters.reasoningLevels
    }

    var body: some View {
        Group {
            if let levels {
                Picker("推理档位", selection: $choice) {
                    Text("跟随原请求").tag("")
                    if !choice.isEmpty && !levels.contains(choice) { Text("\(choice)（未列出）").tag(choice) }
                    ForEach(levels, id: \.self) { level in
                        Text(level).tag(level)
                    }
                }.labelsHidden()
            } else {
                TextField("未提供档位，留空跟随原请求", text: $choice)
            }
        }.onAppear { if model.modelCatalogStatus == nil && !model.modelCatalogBusy { model.refreshModelCatalogStatus() } }
    }
}
