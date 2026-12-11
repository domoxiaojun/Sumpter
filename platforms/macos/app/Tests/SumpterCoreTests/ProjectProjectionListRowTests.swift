import Foundation
import Testing

@testable import SumpterCore

/// 回归:分页列表端点走 SQLite 投影快路径,不解 `payload_json`,因此行里没有
/// `codexMetadata` / `clientDeclared`,只有服务端算好的 `projectName` /
/// `projectSource`。客户端若只按前两者推导,翻页拿到的行会全部显示「未识别项目」——
/// 而 SSE 推送的同一批事件是好的(那条路径带完整字段),表现为「详情识别到项目,
/// 列表仍显示未识别」。
@Suite struct ProjectProjectionListRowTests {
    @Test func piMemoryTaskDeclarationDecodesWithoutProjectOrCodexMetadata() throws {
        let declaration = try JSONDecoder().decode(
            ClientDeclaredMetadata.self,
            from: Data(#"{"agentRole":"memory","agentName":"observational-memory/observer"}"#.utf8)
        )
        #expect(declaration.agentRole == "memory")
        #expect(declaration.agentName == "observational-memory/observer")
        #expect(!declaration.isEmpty)
        #expect(declaration.project == nil)
    }

    @Test func projectedRowIsAttributedWithoutCodexOrDeclared() {
        let context = RuntimeEventPresentation.projectContext(
            eventKind: "client",
            metadata: nil,
            declared: nil,
            projectedName: "automode-proxy",
            projectedSource: "client_declared"
        )
        #expect(context?.name == "automode-proxy")
        #expect(context?.source == .clientDeclared)
    }

    /// 合成桶名要翻成中文再展示,不能把机器 token 直接显示给用户。
    @Test func projectedUnidentifiedBucketIsLocalized() {
        let context = RuntimeEventPresentation.projectContext(
            eventKind: "client",
            metadata: nil,
            declared: nil,
            projectedName: "unidentified_project",
            projectedSource: "missing_workspace_metadata"
        )
        #expect(context?.name == RuntimeEventPresentation.unidentifiedProjectName)
        #expect(context?.source == .missingWorkspaceMetadata)
    }

    /// 服务端投影优先于客户端自行推导,避免两边算出不同结果。
    @Test func projectedValueWinsOverClientSideDerivation() {
        let context = RuntimeEventPresentation.projectContext(
            eventKind: "client",
            metadata: nil,
            declared: ClientDeclaredMetadata(project: "client-loses"),
            projectedName: "server-wins",
            projectedSource: "workspace_local"
        )
        #expect(context?.name == "server-wins")
        #expect(context?.source == .workspaceLocal)
    }

    /// 没有投影值时(SSE 推送、单事件详情、旧 daemon)仍按完整字段推导。
    @Test func fallsBackToClientSideWhenProjectionAbsent() {
        let context = RuntimeEventPresentation.projectContext(
            eventKind: "client",
            metadata: nil,
            declared: ClientDeclaredMetadata(project: "declared-only")
        )
        #expect(context?.name == "declared-only")
        #expect(context?.source == .clientDeclared)
    }

    /// 未知来源 token 不得崩,降级为「来源未记录」。
    @Test func unknownProjectedSourceDegradesGracefully() {
        let context = RuntimeEventPresentation.projectContext(
            eventKind: "client",
            metadata: nil,
            declared: nil,
            projectedName: "some-project",
            projectedSource: "a_source_from_a_newer_daemon"
        )
        #expect(context?.source == .missingWorkspaceMetadata)
    }

    /// 列表行摘要(用户看到「未识别项目」的那一行)也必须吃投影值。
    @Test func listRowSummaryUsesProjection() {
        let summary = RuntimeEventPresentation.projectAttribution(
            eventKind: "client",
            metadata: nil,
            declared: nil,
            projectedName: "automode-proxy",
            projectedSource: "client_declared"
        )
        #expect(summary == "项目: automode-proxy（客户端声明）")
    }

    @Test func localUserFormatsWorkspaceAsNameAndLocalUser() {
        let summary = RuntimeEventPresentation.projectAttribution(
            eventKind: "client",
            metadata: nil,
            declared: nil,
            projectedName: "sumpter",
            projectedSource: "workspace_local",
            projectedLocalUser: "kkl"
        )
        #expect(summary == "sumpter 本地(kkl)")
    }

    @Test func codexSourceWorkspacePathFormatsAsLocalUser() throws {
        let metadata = try JSONDecoder().decode(
            CodexMetadata.self,
            from: Data(#"""
            {
              "workspaces": {".../claude/sumpter": {}},
              "sourceWorkspacePaths": ["/Users/kkl/Documents/claude/sumpter"]
            }
            """#.utf8)
        )
        let context = RuntimeEventPresentation.projectContext(
            eventKind: "client",
            metadata: metadata,
            declared: nil
        )
        #expect(context?.name == "sumpter")
        #expect(context?.source == .workspaceLocal)
        #expect(context?.localUser == "kkl")
        #expect(context?.source.displayLabel(localUser: context?.localUser) == "本地(kkl)")
        #expect(
            RuntimeEventPresentation.projectAttribution(
                eventKind: "client",
                metadata: metadata
            ) == "sumpter 本地(kkl)"
        )
    }

    @Test func internalFeatureProjectionIsNotPresentedAsAProject() {
        let context = RuntimeEventPresentation.projectContext(
            eventKind: "client",
            metadata: nil,
            declared: nil,
            projectedName: "internal_feature",
            projectedSource: "internal_feature",
            attributionScope: "internal_feature"
        )
        #expect(context?.name == "后台功能")
        #expect(context?.source == .internalFeature)
    }

    @Test func multipleWorkspacesAndInternalFeatureThreadClassAlignWithWebUI() {
        #expect(RuntimeEventPresentation.ProjectSource.multipleWorkspaces.label == "多工作区（未拆分）")
        let context = RuntimeEventPresentation.projectContext(
            eventKind: "client",
            metadata: nil,
            declared: nil,
            projectedName: "internal_feature",
            projectedSource: "internal_feature",
            attributionScope: "internal_feature",
            codexThreadClass: "guardian_review"
        )
        #expect(context?.name == "后台功能 · Guardian 审查")
        #expect(
            RuntimeEventPresentation.projectAttribution(
                eventKind: "client",
                metadata: nil,
                declared: nil,
                projectedName: "internal_feature",
                projectedSource: "internal_feature",
                attributionScope: "internal_feature",
                codexThreadClass: "guardian_review"
            ) == "后台功能 · Guardian 审查"
        )
    }

    @Test func requestPolicyPruningDropsEmptyAndDefaultEntries() {
        var policy = RequestPolicy()
        var emptyEndpoint = EndpointRequestPolicy()
        emptyEndpoint.models["gpt-5"] = CompatibilityProfile()
        emptyEndpoint.protocolModels["openai"] = ["gpt-5": CompatibilityProfile()]
        policy.endpoints["ep-empty"] = emptyEndpoint

        var nonDefaultEndpoint = EndpointRequestPolicy()
        nonDefaultEndpoint.limits.maxConcurrent = 4
        nonDefaultEndpoint.protocolModels["openai"] = [
            "claude": CompatibilityProfile(),
            "gpt-5": {
                var p = CompatibilityProfile()
                p.strictTools = false
                return p
            }()
        ]
        policy.endpoints["ep-keep"] = nonDefaultEndpoint

        let cleaned = policy.pruned()
        #expect(cleaned.endpoints["ep-empty"] == nil)
        #expect(cleaned.endpoints["ep-keep"]?.limits.maxConcurrent == 4)
        #expect(cleaned.endpoints["ep-keep"]?.protocolModels["openai"]?["claude"] == nil)
        #expect(cleaned.endpoints["ep-keep"]?.protocolModels["openai"]?["gpt-5"]?.strictTools == false)
    }

    @Test func requestPolicyRoundTripPreservesStage3BFieldsAndQuotaOnlyEndpoints() throws {
        let raw = """
        {
          "maxClientRetryAfterSeconds": 45,
          "uploadStallTimeoutSeconds": 25,
          "toolLoop": { "maxConsecutiveIdenticalCalls": 3, "maxConsecutiveSameTool": 8 },
          "inboundTokens": {
            "tok-a": { "allowedModels": ["claude-*"], "requestsPerMinute": 12, "requestsPerDay": 300, "tokensPerDay": 500000 }
          },
          "otlp": {
            "enabled": true,
            "endpoint": "https://collector.invalid/v1/traces",
            "headers": { "Authorization": "Bearer test" },
            "serviceName": "sumpter-mac",
            "flushIntervalSeconds": 10,
            "maxBatchSize": 32,
            "queueCapacity": 128
          },
          "endpoints": {
            "ep-quota": {
              "limits": { "maxConcurrent": 0, "maxQueued": 128, "queueTimeoutSeconds": 30, "requestsPerMinute": 0 },
              "quota": { "allowedModels": ["gpt-5"], "requestsPerMinute": 20, "requestsPerDay": 200, "tokensPerDay": 100000 }
            }
          }
        }
        """
        let decoded = try JSONDecoder().decode(RequestPolicy.self, from: Data(raw.utf8))
        let pruned = decoded.pruned()
        let encoded = try JSONEncoder().encode(pruned)
        let roundTrip = try JSONDecoder().decode(RequestPolicy.self, from: encoded)

        #expect(roundTrip.maxClientRetryAfterSeconds == 45)
        #expect(roundTrip.uploadStallTimeoutSeconds == 25)
        #expect(roundTrip.toolLoop.maxConsecutiveIdenticalCalls == 3)
        #expect(roundTrip.toolLoop.maxConsecutiveSameTool == 8)
        #expect(roundTrip.inboundTokens["tok-a"]?.allowedModels == ["claude-*"])
        #expect(roundTrip.inboundTokens["tok-a"]?.tokensPerDay == 500000)
        #expect(roundTrip.otlp.enabled == true)
        #expect(roundTrip.otlp.endpoint == "https://collector.invalid/v1/traces")
        #expect(roundTrip.otlp.headers["Authorization"] == "Bearer test")
        #expect(roundTrip.endpoints["ep-quota"]?.quota.allowedModels == ["gpt-5"])
        #expect(roundTrip.endpoints["ep-quota"]?.quota.tokensPerDay == 100000)

        #expect(Endpoint.isForbiddenCustomHeader("Authorization"))
        #expect(Endpoint.isForbiddenCustomHeader("x-api-key"))
        #expect(Endpoint.isForbiddenCustomHeader("Content-Type"))
        #expect(Endpoint.proxyURLValidationError("http://user:p@ss@proxy.invalid:8080") != nil)
        #expect(Endpoint.proxyURLValidationError("http://proxy.invalid:8080?x=1") != nil)
        #expect(throws: Error.self) {
            _ = try Endpoint.validatedCustomHeaders(["X-Team": "中文"])
        }
    }
}
