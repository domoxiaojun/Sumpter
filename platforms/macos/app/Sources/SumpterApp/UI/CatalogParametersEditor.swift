import SumpterCore
import SwiftUI

extension ModelParameters {
    var displayFields: [String: String] {
        ["contextWindow": contextWindow.map(String.init), "maxContextWindow": maxContextWindow.map(String.init),
         "maxOutputTokens": maxOutputTokens.map(String.init), "reasoningLevels": reasoningLevels?.joined(separator: ","),
         "defaultReasoningLevel": defaultReasoningLevel, "inputModalities": inputModalities?.joined(separator: ","),
         "outputModalities": outputModalities?.joined(separator: ",")].compactMapValues { $0 }
    }

    static func readFields(_ fields: [String: String]) throws -> ModelParameters? {
        let values = fields.mapValues { $0.trimmingCharacters(in: .whitespacesAndNewlines) }.filter { !$0.value.isEmpty }
        guard !values.isEmpty else { return nil }
        func number(_ key: String) throws -> Int? {
            guard let text = values[key] else { return nil }
            guard let n = Int(text), n > 0, n <= Int32.max else { throw AppModelError.invalidInput("窗口及输出上限须为正整数") }
            return n
        }
        func list(_ key: String) -> [String]? {
            values[key]?.split(separator: ",").map { $0.trimmingCharacters(in: .whitespaces).lowercased() }
        }
        var result = ModelParameters()
        result.contextWindow = try number("contextWindow")
        result.maxContextWindow = try number("maxContextWindow")
        result.maxOutputTokens = try number("maxOutputTokens")
        result.reasoningLevels = list("reasoningLevels")
        result.defaultReasoningLevel = values["defaultReasoningLevel"]?.lowercased()
        result.inputModalities = list("inputModalities")
        result.outputModalities = list("outputModalities")
        return result
    }
}

struct CatalogParametersEditor: View {
    @ObservedObject var model: AppModel
    let endpointID: String
    let pattern: String
    @Binding var metadataModel: String
    @Binding var parameters: [String: String]
    private let fields = [("contextWindow", "上下文"), ("maxContextWindow", "最大上下文"), ("maxOutputTokens", "最大输出"),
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
                if let ref = detail?.reference {
                    Text("\(ref.source) 参考（非部署保证）：输入 \(ref.spec.parameters.displayFields["inputModalities"] ?? "未知") · 输出 \(ref.spec.parameters.displayFields["outputModalities"] ?? "未知") · 推理 \(ref.spec.reasoning.map { $0 ? "支持" : "不支持" } ?? "未知")")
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
