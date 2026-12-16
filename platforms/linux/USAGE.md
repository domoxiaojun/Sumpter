# Sumpter 使用手册（Linux 发布包）

适用版本：**0.4.108 / schema v7**。本文随发布包提供，可在解压目录阅读；安装入口见 [README](README.md)。

<!-- BEGIN SUMPTER_CANONICAL_ONBOARDING -->

## 1. 准备好三类信息

| 信息 | 填在哪里 | 谁使用 |
| --- | --- | --- |
| 上游地址、API Key、模型名 | 「入口库」或 `endpoints` | Sumpter 连接 Provider |
| 代理地址、入站 Token | 客户端连接设置；Token 在「安全」配置 | 客户端连接 Sumpter |
| 管理用户名、密码 | Linux WebUI 登录页 | 浏览器管理 Linux 服务 |

上游 Key 和入站 Token 是两套凭据。Linux 管理密码也不能代替 API Token。macOS App 使用本机 sidecar 的内部控制凭据，无需 Linux WebUI 密码。

安装入口：[Compose](DOCKER.md)、[Linux systemd](README.md)。

| 项目 | 默认位置 |
| --- | --- |
| 客户端代理地址 | `http://127.0.0.1:57878` |
| Linux 管理页 | `http://127.0.0.1:57879/admin/` |
| macOS 配置 | `~/Library/Application Support/Sumpter/config.json` |
| Linux 用户安装配置 | `${XDG_CONFIG_HOME:-~/.config}/sumpter/config.json` |
| Linux system 安装配置 | `/var/lib/sumpter/config.json` |
| Compose 配置 | 部署目录的 `config/config.json`，容器内为 `/config/config.json` |

`127.0.0.1` 指当前这台机器。客户端连接远程服务器时，使用服务器的可达地址或 SSH 隧道。不要把监听用的 `0.0.0.0` 填成客户端访问地址。

安全设置可额外启用 HTTPS/WSS 监听（默认端口 57880），原 HTTP 端口继续可用。填写服务主机上的 PEM 证书链和私钥绝对路径；Sumpter 允许自签名，不额外检查证书信任、域名或有效期，客户端仍按自身规则校验证书。配置字段见 [本文的配置步骤](#2-配好第一个上游)。

## 2. 配好第一个上游

先完成一条普通文本请求，再逐项启用其它能力。

1. 打开「入口库」，新建入口并填写名称。
2. 填入服务商提供的 API 基础地址和 API Key。地址是上游 API 地址，不是服务商控制台网页。
3. 选择与上游相符的协议。`auto` 可用于支持多种 API 的服务；协议标签不会替上游实现缺失的 API。
4. 获取模型目录，添加你要使用的模型。获取目录只提供候选，**不会自动开放全部模型**。
5. 在映射中设置客户端模型名。上游名称相同时留空 `upstreamModel`；不同时填写实际名称。
6. 保存并启用入口，然后进入「模型组」，启用一个组、添加该模型、绑定这个入口。

复制完整配置示例时，示例入口、功能分流和默认模型组都处于停用状态；`.invalid` 域名只是占位符。替换真实信息并启用相应项目后才能使用。

模型必须同时满足：入口有映射、模型组开放它、入口绑定允许它。删除入口映射后，模型组里残留的名称不会继续授权该模型。

## 3. 设置访问权限

在「安全 → 入站 API Token」统一管理默认和新增 Token：直接编辑名称，点击「显示」查看已保存的凭据、点击「复制」取用；要替换凭据，点击「修改 Token」后输入并保存，也可以生成新凭据。默认 Token 的启用开关不会删除原凭据；重新启用时可继续使用。把对应凭据填到客户端 API Key / Token 字段；明文默认隐藏，查看后 60 秒自动隐藏。每个客户端或项目可使用不同的 Token，它们不必与任何 Provider Key 相同。

在「统计」选择「入站 Token」，请求、Token 用量、费用、项目/会话、错误和导出会应用同一筛选。统计按稳定 ID 关联，改名不拆分记录，删除仍保留历史；旧记录没有 Token 信息时显示「未记录 Token」，不会猜测归属。包括默认项在内的全部 Token 停用时会拒绝请求；删除所有 Token 后则关闭入站认证。

配置沿用 schema v7，使用 `listener.authTokenName`、`listener.authTokenEnabled` 与 `listener.authTokens`（每项包含 `id`、`name`、`enabled`、`token`）。运行数据库仍为 schema 5 / projection 11，归属写入事件 JSON，不升级数据库或回填历史。

`listener.allowedCIDRs` 是允许访问的 IP 网段列表，空数组表示不按网段限制。Compose 默认只将端口发布到宿主机回环地址；远程使用按部署教程设置 SSH 隧道、VPN 或 HTTPS 反向代理。

经反向代理或隧道接入时，只要代理设置了 `X-Real-IP` 或 `X-Forwarded-For`，运行事件就直接显示其中的客户端 IP，不需要预先登记代理地址；没有这些头时显示 TCP 对端。多层代理可把已知代理填进 `listener.trustedProxyCIDRs`（安全页「可信代理 IP / CIDR」），让 `X-Forwarded-For` 链跳过它们。它只影响事件显示，不改变入站 Token 与 CIDR 白名单的判定。

Linux 首次管理用户名为 `kkl`，密码来自部署时准备的 `admin-password`。登录后可在「安全」修改用户名和密码；文件会保存为 Argon2 哈希 JSON，初始密码随即失效。重启服务会让现有浏览器会话失效，需要重新登录。

## 4. 接入客户端

下面都以客户端和 Sumpter 在同一台机器为例。`your-enabled-model` 必须换成已经配置好的客户端模型名，Token 必须换成自己的代理入站 Token。将配置合并到已有文件，不要覆盖其它 Provider 或个人设置。

### Claude Code

在启动 Claude Code 的终端设置：

```bash
export ANTHROPIC_BASE_URL='http://127.0.0.1:57878'
export ANTHROPIC_AUTH_TOKEN='你的代理入站 Token'
claude --model your-enabled-model
```

确认客户端没有仍然生效的另一套连接设置。需要长期使用时，将连接配置保存到客户端支持的配置位置。

### Codex 与 OpenAI 兼容客户端

Codex 自定义 Provider 使用 Responses API，Base URL 带 `/v1`。将下面配置合并到 `~/.codex/config.toml`：

```toml
model_provider = "sumpter"
model = "your-enabled-model"

[model_providers.sumpter]
name = "Sumpter"
base_url = "http://127.0.0.1:57878/v1"
wire_api = "responses"
env_key = "SUMPTER_API_KEY"
```

在启动客户端的环境中设置：

```bash
export SUMPTER_API_KEY='你的代理入站 Token'
codex
```

其它 OpenAI 兼容客户端也通常使用 `http://127.0.0.1:57878/v1`，按客户端实际发送的 Chat Completions 或 Responses API 配置上游。图形客户端需在其自身连接设置中填写地址和凭据，不能假定它继承终端环境。

### Grok Build

在 Grok Build 的模型连接设置中，将 API 地址改为 Sumpter 的 `/v1` 地址，API Key 改为代理入站 Token，模型改为已开放的客户端模型名。保留 Grok 原有的其它配置。客户端身份可在安全页绑定独立 Token；项目需要原生工作区证据。

### Gemini CLI

在 Gemini CLI 选择 Gemini API Key 接入方式，再设置原生连接并启动：

```bash
export GOOGLE_GEMINI_BASE_URL='http://127.0.0.1:57878'
export GEMINI_API_KEY='你的代理入站 Token'
gemini --model your-enabled-model
```

此配置使用 Gemini Developer API 原生路径。Vertex、Code Assist、OAuth 和 Service Account 需要各自的连接配置。

### pi

在 `~/.pi/agent/models.json` 的 `providers` 中添加：

```json
{
  "providers": {
    "sumpter": {
      "baseUrl": "http://127.0.0.1:57878/v1",
      "api": "openai-responses",
      "apiKey": "$SUMPTER_API_KEY",
      "headers": { "X-Sumpter-Client": "pi" },
      "models": [{ "id": "your-enabled-model" }]
    }
  }
}
```

```bash
export SUMPTER_API_KEY='你的代理入站 Token'
pi --provider sumpter --model your-enabled-model
```

| pi 的 API 类型 | Base URL |
| --- | --- |
| `openai-responses` / `openai-completions` | `http://127.0.0.1:57878/v1` |
| `anthropic-messages` | `http://127.0.0.1:57878` |
| `google-generative-ai` | `http://127.0.0.1:57878/v1beta` |

按实际模型补充上下文、输出上限和 reasoning 能力。若本机明确关闭入站认证，要求非空 Key 的客户端可以填非空占位值 `sumpter`。

## 5. 让统计识别客户端、项目和会话

客户端原生身份与会话自动观测。UA 只有 SDK 名称或未发送身份时，在“安全 → 客户端识别”为独立入站 Token 绑定客户端。也可配置精确 UA 别名与可撤销的统计分组映射。详见 [客户端归因](../../docs/client-attribution.md)。

项目仅根据原生请求中的工作区信息识别；没有证据保持未知。无需安装归因脚本。已安装旧包装器的电脑需手动移除 Shell 注册及显式加载的 Pi 扩展，再重启客户端；升级不会修改客户端机器上的文件或历史数据。

发送请求后在“运行”检查产品、宿主、引擎、角色、用途与依据。没有请求表示暂无证据。`X-Sumpter-Workspace` 等旧声明仍兼容，所有私有头默认在出站前剥离；仅明确配置的 Sumpter 中继目标接收有界来源标签。

## 6. 配置多个入口和模型组

入口库负责“连接谁”，模型组负责“哪些模型可以通过哪些入口”。一个代理地址可以服务多个模型组，客户端继续使用模型名，无需选择组专属地址。

| 设置 | 作用 |
| --- | --- |
| 组优先级 | 数值小的组先进入候选序列 |
| 绑定优先级 | 同一组内，数值小的入口优先 |
| `priority` | 按优先级和配置顺序选择 |
| `randomSticky` | 新会话从最低优先级的候选调度组中随机选择，后续保持会话归属 |
| `roundRobinSticky` | 新会话依次分配到同级调度组，后续保持会话归属 |
| `stickyGroup` | 多个入口使用同一个值时，共享调度归属；组内仍按配置顺序尝试 |
| 绑定 `overrides` | 仅为这个绑定中的模型覆盖上游名称或入口优先级 |

例如，主用入口优先级为 `0`，备用入口为 `10`，主用出现可切换故障时才访问备用。如果希望新会话分散到多个入口，给它们相同优先级和不同调度组，再选择随机或轮询粘性。

会话粘性会优先沿用已有归属，因此修改优先级后，旧会话不一定立即换入口。可在项目或会话操作中清除粘性，再发新请求。轮询游标随进程重启或配置重载重新开始，已有有效归属仍会保留。

## 7. 设置故障切换与超时

通常先保留默认值，确认上游可用后再按实际需求调整。

- `responseTimeoutSeconds` 限制每次上游尝试等待响应头的时间；映射级 `failoverTimeoutSeconds` 可进一步缩短某模型的等待时间，两者取较小值。
- `streamIdleTimeoutSeconds` 限制 HTTP 流连续无数据的时间，以及 WebSocket 首条业务消息后的双向帧空闲时间（含 Ping/Pong 活动）。null 不限制，等待首条业务消息不计入；它不是请求总时长。
- `maxStreamErrorRetries` 控制 HTTP 200 Responses 流输出前的暂时性错误重试（限流、服务器错误、断流等）；默认前奏保护在首个业务输出前缓冲，避免客户端先收到空流或前奏失败，并在开始输出后实时转发（可在请求策略中切换为完整缓冲到终态）；`failoverOnStreamError` 控制耗尽后切换入口。默认 0 次且关闭切换；单次缓存上限 16 MiB，超出后恢复实时转发。
- `max500Retries` 控制当前入口收到 500 后的额外重试；`failoverOn500` 决定耗尽后是否切换入口。
- `sessionStickyRetries` 控制当前粘性调度组遇到非 500 可重试故障后的额外尝试。
- `maxDeferredRounds` 与 `maxRetryDurationSeconds` 都为 `0` 时，可重试故障没有轮数和总时长上限；客户端断开会取消等待。希望请求尽快结束时，应设置有限上限。
- `retryRateLimitUntilAvailable` 默认关闭；开启后整轮失败全部为 429/503 时持续指数退避重试且不把 429/503 透传给客户端，忽略故障重试最大轮数、跨轮最长时长和总尝试上限，直到上游恢复、客户端断开或达到请求策略的响应等待截止；同轮已 429 的入口不再被粘性重试立即重复命中，超过 5 分钟的 Retry-After 仍快速失败。
- `requestPolicy.responseWaitTimeoutSeconds` 提供可选的代理响应总等待截止，覆盖排队、重试、退避和缓冲；默认 0 不限，开启后到时返回本地 504，已交付的长回答不截断。
- `passThroughRetryDelay` 控制失败响应中的 `Retry-After` / `retry_delay` 是否继续传给客户端；它不是入口冷却时间开关。

上游 `Retry-After` 的单次上限为 300 秒，显式设置的 `maxRetryDurationSeconds` 优先：若剩余预算容纳不下等待，就返回最终响应。HTTP 头和本地产生的错误提示也使用此上限；原生 SSE/WebSocket 业务帧保持原样。指数退避基数最多 30 秒，再加不超过 20% 且最多 1 秒的正向抖动。429/503 即使带额度字段也继续按重试预算处理；其它明确硬额度和凭据错误仍停止同入口重试。

“安全 → 全客户端请求策略”可设置所有客户端的 HTTP/SSE 并发、排队、RPM 和总尝试上限。默认不限并发/RPM，流保护默认采用前奏保护（`prelude`），单流默认 16 MiB/8192 块、总缓冲 128 MiB；前奏保护提交业务输出后立即实时转发，不再透明重放，需要中途断流恢复时可选完整缓冲（会拉高首字延迟并影响客户端实时流速率）。请求详情提供排队、重试、缓冲和失败原因时间线。入站 HTTP 默认原始/解压各 256 MiB、共享缓冲 1024 MiB；Realtime/Live WebSocket 使用独立的 256 MiB 帧/消息上限与 4 条连接配额，安全额度可在同一面板调整。

收到上游错误后，代理按重试策略处理并尽量保留最终上游状态和错误内容。尚未发往上游的认证、路由、存储或连接问题仍可能产生本地错误。

## 8. 理解协议和高级能力

会话请求按协议择路:入口协议与客户端一致时保留客户端实际请求路径、查询和其余负载,按入口基础路径规则组合最终 URL;不一致时在该模型的映射范围内把请求转成入口协议,响应再转回客户端协议。Anthropic Messages、OpenAI Chat Completions、OpenAI Responses 与 Gemini `generateContent`/`streamGenerateContent` 之间两两可转;Compact、countTokens、embedContent、图片生成与 Realtime 等没有会话语义的接口不参与转换。

转换不是全功能兼容：Sumpter 自有 reasoning envelope 可按既有校验还原，外部密文不能跨协议回放。`client_metadata`、`compaction_trigger`、非标准 `incremental_tools` 和 Lite 专属控制项等无等价物时，在发往上游前返回 `unsupported_field` 并说明字段和协议方向；同协议请求继续原样转发。

Codex 目录中的工具搜索、网页搜索和服务等级按实际有效路由取交集，未知能力不声明支持。Responses WS 已移除，目录始终声明 `prefer_websockets=false`。网页搜索不会开启工具搜索。能力账本随目录刷新建立，重启后重新发现；获取模型和能力不自动开放模型授权。

| 请求 | 使用要求 |
| --- | --- |
| Messages / Chat Completions / Responses | 上游支持客户端实际发送的 API |
| Gemini | 上游支持 Developer API 原生模型路径 |
| 图片、文件、视频 | 上游实现对应资源接口；异步资源后续请求依赖原入口绑定 |
| Responses 传输 | 使用 POST 与 HTTP/SSE；WS 升级返回 426，引导兼容客户端回退，且不计推理请求 |
| Realtime/Live WebSocket | 仅已声明实时路径可升级，先完成上游握手；保留原生帧转发 |
| Codex Live | 入口声明 `capabilities: ["live"]`；保留显式 Live 模型、SDP 与会话字段；`/wham/realtime/calls`（含 `/backend-api` 前缀）适配至上游 `/v1/realtime/calls`，不要求私有模型出现在 mapping 或模型目录 |
| 标准 Realtime | 同一入口级 `live` 能力承接；保留客户端公开模型名，由 CPA 内部选择 Codex OAuth 凭据 |

没有可用 Live 入口时会出现 `no_live_provider`。能发送普通文本请求不代表上游支持语音、视频或所有资源接口；更改协议标签也不会补齐这些能力。

语音会话的创建请求与后续控制连接必须经过同一 Sumpter 实例。支持 app-server 创建会话的客户端需要同时配置创建地址与 WebSocket 地址；当前桌面版自行创建的 `existingCall` 流程不读取 app-server 的创建地址覆盖，只设置 WebSocket 地址会出现未知会话 410。服务端接口兼容不代表该桌面流程已接通，具体边界见 [Linux 安装与维护](README.md#故障排查) 或 [Compose 排障](DOCKER.md#故障排查)。

「Claude Code 路由」中的 WebSearch、WebFetch 和安全分类器分流识别独立子请求，可为其选择目标模型和入口。第一次配置可先全部关闭。字段细节见 [本文的配置步骤](#2-配好第一个上游)。

## 9. 日常查看与维护

| 页面 | 用法 |
| --- | --- |
| 运行 | 查看代理状态、进行中请求和完成记录，打开详情检查上游尝试链 |
| 入口库 | 管理上游连接、获取模型、编辑映射 |
| 模型组 | 设置开放模型、入口绑定和调度策略 |
| Claude Code 路由 | 设置特定子请求的分流目标 |
| 安全 | 设置访问控制、全客户端请求策略、客户端归因；Linux 另有管理凭据 |
| 统计 | 按时间、客户端、模型、入口、项目和会话查看请求与用量 |
| 诊断 | 查看服务问题、存储状态，按需开启和导出诊断捕获 |

统计的“自定义”范围支持选择开始和结束日期，包含结束当天；起止相同可查看单日。日期按查看设备的本地时区计算，点击“应用”后统一更新统计、筛选项、分页和导出。完全过去的日期范围使用手动刷新；包含今天时遵循自动刷新开关。

运行与统计数据按页面需要加载。离开页面或隐藏窗口/浏览器标签后暂停页面查询，自动刷新开启时仍保留轻量状态检查和通知。隐藏 60 秒后释放页面缓存，再次打开重新加载；筛选、日期、排序和每页条数会保留，配置草稿不参与清理。

一条客户端请求可能包含多次上游尝试。排障时查看最终结果，不要仅凭某次尝试的状态码判断整条请求失败。首字节耗时、总耗时和进行中状态也分别表示不同阶段。

Token 统计来自上游 usage；未上报与明确的零值不同。缓存读写口径随协议不同，成本是基于配置价格的估算，不等于服务商账单。

统计保存在配置目录的 `runtime.sqlite3`，无需安装数据库。保留策略的时间和容量上限任一达到便轮换最旧的已完成请求组，进行中的整组受保护；两项都不设置时不会自动删除历史。删除会话、清空统计和重建数据库有不同范围，执行前阅读界面提示并保留需要的数据。

手工编辑配置后需重载；修改 Linux Admin 监听或凭据文件后需重启进程。备份时停止服务并复制整个配置目录，包含存在的 SQLite WAL 和资源绑定。详细步骤见对应安装教程。

## 10. 第一条请求没有成功

按以下顺序检查：

1. 客户端访问的是代理端口 `57878`，浏览器访问的是管理端口 `57879`。
2. 客户端和服务器是否在同一台机器；远程部署的端口发布和隧道是否正确。
3. 入站 Token 是否一致，Provider API Key 是否仍有效。
4. 入口、模型组、绑定是否启用，模型是否在三者允许范围内。
5. 运行详情中的实际出站地址、模型、上游错误和最终结果是否符合预期。
6. 只有特定会话出错时，用新会话复测；跨上游的加密推理状态未必兼容。

进一步排查见 [Linux 安装与维护](README.md#故障排查) 或 [Compose 排障](DOCKER.md#故障排查)。报告问题时附平台、版本、安装方式、复现步骤和脱敏错误，不附真实配置或完整诊断捕获。

<!-- END SUMPTER_CANONICAL_ONBOARDING -->
