# 配置参考（schema v7）

Sumpter 使用一份 JSON 配置文件，Linux 和 macOS 共用格式。新用户应先在 WebUI 配置；只有需要审阅、备份或自动化时才手工编辑。

- Linux 用户服务：`${XDG_CONFIG_HOME:-~/.config}/sumpter/config.json`
- Linux system 服务：`/var/lib/sumpter/config.json`
- macOS：`~/Library/Application Support/Sumpter/config.json`
- Compose：部署目录 `config/config.json`

真实 API Key、入站 Token 和密码只能放在仓库外，文件权限为 0600。完整占位模板是 [config.example.json](../config.example.json)；两平台副本由同步脚本维护。

## 顶层字段

| 字段 | 类型 | 用途 |
| --- | --- | --- |
| `schemaVersion` | `7` | 当前格式版本，保存时必须明确为 7 |
| `listener` | 对象 | 代理数据面监听和入站访问控制 |
| `retry` | 对象 | 超时、重试、退避和失败响应行为 |
| `requestPolicy` | 对象或省略 | HTTP/SSE 并发、排队、RPM、总尝试预算、连续无响应保护、Responses 缓冲和兼容声明；连续无响应默认同入口 3 次后拦截相同请求 300 秒，见[请求策略](request-policy.md) |
| `endpoints` | 数组 | Provider 地址、凭据、协议标签和入口映射 |
| `modelGroups` | 数组或省略 | 统一地址开放哪些模型，以及入口绑定和调度 |
| `featureRules` | 数组 | WebSearch、WebFetch、安全分类器等子请求分流 |
| `sessionStickyTtlHours` | 数字 | 会话归属保留时长；0 表示不按时间淘汰 |

`pools`、`globalModels`、`main_accounts`、`feature_routes`、`secretRef` 和 `target.poolID` 不属于 v7。旧 v3–v6 文件会在加载时兼容迁移；仅有旧 `keys.json` 不会自动转换。

## listener

```json
"listener": {
  "host": "127.0.0.1",
  "port": 57878,
  "allowedCIDRs": [],
  "authToken": "",
  "trustedProxyCIDRs": []
}
```

`host` 和 `port` 是客户端访问的代理数据面。空 `authToken` 表示不校验入站 Token；生产环境建议设置随机非空值。`allowedCIDRs` 非空时只允许列出的 IP 网段。

`trustedProxyCIDRs` 是已知反向代理的 IP 或 CIDR 列表，默认空，省略时按空处理。请求事件的 `sourceIP` 按 `X-Real-IP`（单个纯 IP）、`X-Forwarded-For`、TCP 对端的顺序取第一个合法值，不要求对端命中该列表；列表只影响 `X-Forwarded-For` 链的取法：为空时取最左侧地址，非空时从右向左跳过所列代理，取第一个非代理地址。含主机名或端口、超过 4 KiB 或 32 项的头视为不合法，跳到下一来源。转发头由请求方声明，Sumpter 不校验其来源，直连客户端因此可以自行声明来源地址；它只影响事件记录。入站 Token、`allowedCIDRs` 与 `/__status` 的网络边界继续检查 TCP 对端，转发给上游的请求头也不改写。配置了入站 Token 时，`/__status` 还要携带同一凭据；响应只含计数和监听摘要，近期事件仍在登录后的管理 API。同机 Nginx 示例不反代 `/__status` 和其他 `/__` 控制路径。两组列表里的非法条目会在加载和保存时报错。部署方式见 [Compose 教程](../platforms/linux/DOCKER.md)。

Compose 特例：容器内 `host` 应为 `0.0.0.0`，容器端口保持 57878；宿主机暴露地址和端口由 Compose `ports` 决定。Linux systemd / macOS 本机通常使用 `127.0.0.1`。

Linux Admin 是独立监听，默认 `127.0.0.1:57879`，由 CLI 参数或环境变量设置，不写入 `listener`：`--admin-host`、`--admin-port`、`SUMPTER_ADMIN_HOST`、`SUMPTER_ADMIN_PORT`。管理密码默认是配置目录的 `admin-password`，可由 `--admin-password-file` 或 `SUMPTER_ADMIN_PASSWORD_FILE` 覆盖。双端后台统计/趋势查询默认实时计算（`SUMPTER_ANALYTICS_CACHE_TTL_SECONDS=0`），大规模高频看板可通过环境变量 `SUMPTER_ANALYTICS_CACHE_TTL_SECONDS`（`1..=30` 秒）与 `SUMPTER_ANALYTICS_CACHE_MAX_BYTES`（默认 `33554432` 即 32 MiB，范围 `1 MiB..=512 MiB`）启用进程内 LRU 结果缓存，数据库重置/清理/删会话或改价格时即时失效。

### 同时启用 HTTPS

HTTP 的 `listener.port` 保持运行。可在同一 `host` 上增加独立 HTTPS/WSS 端口，两端设置页均提供对应字段：

```json
"tls": {
  "enabled": true,
  "port": 57880,
  "certificatePath": "/absolute/path/server-chain.pem",
  "privateKeyPath": "/absolute/path/server-key.pem"
}
```

以上对象放在 `listener` 内。省略 `tls` 或将 `enabled` 设为 `false` 时仅启用原 HTTP 端口；HTTPS 默认端口为 57880，不能与 HTTP 端口相同。客户端可同时使用 `http://127.0.0.1:57878/v1` 和 `https://127.0.0.1:57880/v1`。两者共用入站 Token、CIDR、路由和流式/Realtime 管线，Admin 管理监听保持独立。

`certificatePath` 是服务进程所在主机的 PEM 证书链绝对路径（服务器证书在前），`privateKeyPath` 是未加密 PEM 私钥绝对路径。支持 TLS 1.2/1.3 与 HTTP/1.1（含 SSE、WebSocket 升级）。Sumpter 接受自签名证书，不额外检查信任链、域名或有效期；TLS 库仍必须能解析证书、加载私钥并确认二者匹配。无法加载时明确报错，不把 HTTPS 端口退回明文。

保存监听变更会重启代理监听并中断当前连接。Linux 在新绑定失败时恢复旧 HTTP/HTTPS 监听和配置，证书加载失败不会停止旧监听；macOS 沿用 App 的保存/重启回滚流程。替换同路径证书后，Linux 可重载配置，macOS 请停止并重新启动代理。客户端是否信任证书由客户端自身决定，Sumpter 不安装信任，也不关闭上游 HTTPS 的证书校验。

原生 HTTPS 只提供加密入站，不自动接管 Codex 的桌面后端 API；桌面语音完整接入仍需[桌面网关适配](codex-desktop-gateway.md)。网关原型与原生 HTTPS 默认都使用 57880，如同时运行须为其中一个指定其他端口。

## endpoints

```json
{
  "id": "provider-main",
  "name": "主入口",
  "baseURL": "https://api.example.com",
  "protocol": "auto",
  "enabled": true,
  "apiKey": "只放本机文件",
  "priority": 0,
  "stickyGroup": "provider-main",
  "mappings": [
    {
      "clientPattern": "claude-opus-*",
      "upstreamModel": "",
      "thinking": "adaptive",
      "context": "standard"
    }
  ]
}
```

| 字段 | 说明 |
| --- | --- |
| `id` | 唯一 ID，也是统计聚合键；修改会切断历史入口统计 |
| `baseURL` | Provider API 根地址；Anthropic、Chat Completions、Responses 兼容根地址和末尾带 `/v1` 的地址，不会重复拼接版本段；不要填控制台网页地址 |
| `apiKey` | 发往该 Provider 的凭据，绝不与配置示例一起提交 |
| `protocol` | `auto`、`anthropic`、`openai`、`openai-responses` 或 `gemini`；只描述入口能力 |
| `enabled` | false 时不参与路由 |
| `priority` | 非负整数，数字越小越优先；同级按数组顺序 |
| `stickyGroup` | 相同值的入口共享会话调度组；省略时使用自身 ID |
| `mappings` | 入口明确承接的模型；空数组不承接普通模型 |
| `keepAlive` | 可选出站连接复用，省略或 false 为关闭 |
| `userAgent` | 按协议的上游 UA 规则：`anthropic`、`openai`（Chat 与 Responses 共用）、`gemini`，每条含 `mode`（`auto`/`override`）和 `value` |
| `catalog` | 「获取模型」的展示缓存，不会自动开放模型 |

映射中的 `clientPattern` 支持精确名称和尾部 `*` 通配；精确匹配优先，通配按最长前缀。`upstreamModel` 为空表示同名。`thinking`、`context`、`effort` 和 `failoverTimeoutSeconds` 保存路由策略与兼容信息。协议一致的原生转发不会凭这些字段重写客户端正文或普通协议头，只有明确的模型映射才会替换可安全识别的模型字段；需要转成另一种协议时，这些字段参与目标请求的构造(例如 `effort` 映射到目标协议的推理档位)。


「获取模型」按明确的目录协议身份探测，在总期限和数量上限内合并去重；OpenAI/Responses 默认不附带 Anthropic 目录头。Anthropic 入口另尝试通用目录，避免 CPA 的 Claude 专用别名遮住 Gemini 原始 ID。显式 UA 设置仍被保留。刷新目录不会修改 mapping 或模型组，旧目录缓存需重新获取。

模型匹配和转发保留供应商前缀，例如 `anthropic/claude-opus-5`、`xai/grok-4.7`。`grok-*` 不会自动匹配 `xai/grok-*`，映射应填写完整模式。WebSearch / WebFetch 分流按模型名最后一段识别 Grok 家族，带前缀时仍要求 Responses 目标协议；普通聊天不会因此自动联网。客户端模型详情支持完整路径或将模型名里的 `/` 编码为 `%2F`，并按 Anthropic / Grok / OpenAI 客户端身份返回对应格式。

Auto/OpenAI/Responses 入口在目录成功后，还会以相同身份和凭据尝试 `client_version=cpa` 能力目录。此可选请求最多 3 秒，并受剩余目录探测时间约束；失败不丢弃已取得的模型 ID，也不从扩展结果新增模型。明确的不支持不能被另一份目录的支持声明覆盖。

工具搜索、网页搜索和服务等级按当前 Responses 路由候选取交集：任一有效路由未知或不支持，就不声明全局支持。原生候选优先；只有转换候选时，这些原生能力不声明支持。能力账本仅在进程内保存，目录刷新失败、入口连接信息或凭据改变后失效，重启后需重新发现。Codex 目录的 `supports_search_tool` 只表示工具搜索；`client_version=cpa` 额外返回 `cpa_capabilities.web_search`。普通 `/v1/models` 保持原有结构。能力发现不修改模型组授权，也不因入口支持 Live/Files 而虚构模型。

Responses 入站仅支持 HTTP/SSE，模型目录始终声明 `prefer_websockets=false`；WS 升级返回 426，不受上游能力或目录缓存影响。同协议的 Responses 请求保留原始正文与 SSE 数据，包括未知字段。跨协议必须通过严格转换检查：`client_metadata`、`compaction_trigger`、非标准 `incremental_tools`、Lite 控制项和外部 `encrypted_content` 等无目标等价物时，返回 HTTP 400 `unsupported_field`，附 `field`、`sourceFormat`、`targetFormat`，不请求上游。拒绝事件只记录字段路径和协议方向。Sumpter 自有 reasoning envelope 仍可按既有校验还原；不把外部密文当作自有推理回放。

### 模型目录与参数校准

在入口的模型映射中展开「目录参数」。例如请求别名为 `qwen4`，已确认部署的是 `qwen4-35b-a3b`，并且实例实际只开放 64K 窗口、纯文本输入，可在该条映射中填写：

```json
{
  "clientPattern": "qwen4",
  "upstreamModel": "qwen4",
  "metadataModel": "qwen4-35b-a3b",
  "metadataOverrides": { "contextWindow": 65536, "inputModalities": ["text"] }
}
```

`metadataModel` 只用于查参数，不改转发名。`metadataOverrides` 可单独指定 `contextWindow`、`maxContextWindow`、`maxOutputTokens`、`reasoningLevels`、`defaultReasoningLevel`、`inputModalities` 和 `outputModalities`。只覆盖窗口而不指定最大值时，两者相同。删除覆盖字段恢复自动匹配；覆盖不会修改实际部署、开通工具或新增授权模型。上游未列出不等于不可调用，不自动删除映射。

模型规格和客户端窗口分开计算。models.dev 的 `limit.context`、`limit.input` 分别对应总上下文、最大输入，普通 OpenAI 目录以 `context_length`、`max_input_tokens` 返回，缺失时不推算。最大输出优先使用实际入口，其次用 models.dev。Codex 的默认窗口和最大窗口优先用 Codex 模板，不把其他协议的输入上限当作默认窗口。推理档位合并 models.dev 的 `reasoning_options`（仅 effort）和 Codex 模板；不会把预算、开关或普通布尔值当成具体档位。模型基础及部署模态以 models.dev 为首选，受入口明确限制和目标协议支持范围约束。

Fast 和 Ultrafast 从 models.dev 的 `experimental.modes` 读取，未提供时回退到入口声明。只使用速度标识，不执行远端请求片段，也不主动选择付费档位。入口明确禁用或跨协议无法承接时不开放；目录可选不等于账号已获授权。定价优先 models.dev，LiteLLM 仅补充定价，不参与能力和窗口计算。

同一入口合并各协议目录和 CPA 扩展信息，缺失字段可补齐，明确拒绝不能由其他目录重新开启。手动设置默认只能补缺或收窄上游参数。确认上游声明有误时，可在映射中勾选「强制覆盖上游声明」（即在 `metadataOverrides` 中设 `"force": true`），不改变工具、速度或模型授权。声明高于实际能力可能导致请求失败。

目录先选择实际候选再合并：原生入口可用时排除仅能转换的候选，故障转移入口取共同档位和较小窗口。没有共同推理档位时不捏造 `none`。管理界面分别展示入口和 Responses 共同参数，以及造成收窄的入口。未知字段的兼容默认值不代表部署保证。CPA 仅缺少模板末尾 Persistent 的兼容补齐会标注「推断」，不是账号权限证明。

推理档位可使用 1–32 位英文字母、数字、点、下划线或短横线，首位为字母或数字。原生 OpenAI 请求支持透传新的 `reasoning.effort` 和 `service_tier`；新模型后缀只在目录确认且不与实际模型名冲突时解析。Fast 对应 `priority`，Ultrafast 对应 `ultrafast`，与推理档位独立。旧客户端仍按版本过滤。Chat 与 Responses 间可转换共有的 `priority`、`default`、`auto`、`flex`；没有明确等价表达的速度、Persistent 或未知推理档位会排除不兼容候选，全部不兼容时返回 400，不自动降级或请求加速。

`modelCatalog.refreshIntervalMinutes` 默认 180 分钟。自动刷新开启时，入口连接信息变化会触发该入口重新发现。公共目录与模板成功后至少间隔 3 小时，公共规格和定价共用下载，成功后至少间隔 12 小时，在下一个到期轮次更新。手动刷新可跳过间隔和入口自动刷新开关，但仍遵守 `remoteMetadataEnabled`。刷新失败时保留同一入口的历史参数，搜索和入口专属服务档位需重新确认，模型公开规格仍可用；连接或凭据变化后不复用原入口缓存。

## modelGroups

模型组把模型范围与入口绑定分开管理。组 `priority` 决定组顺序，绑定 `priority` 决定组内入口顺序。绑定的 `models` 省略或为 null 表示承接入口已添加的全部组内模型，空数组表示不承接，填写数组则进一步收紧范围。

`schedulingStrategy` 默认为 `priority`，可选 `randomSticky` 或 `roundRobinSticky`。随机和轮询只影响新会话；已有会话继续使用有效粘性归属。轮询游标在进程内维护，重启或重载后从配置顺序开始。

`bindings[].overrides` 只对当前绑定和模型覆盖上游模型名或入口优先级，不改变入口库的原始映射。实际开放范围是入口映射、组模型和绑定选择的交集。

## retry

Realtime/Live WebSocket 在 relay 阶段收到首条 Text/Binary 业务消息后开始空闲计时；收发任一方向的帧（包括 Ping/Pong）会重置计时，等待首条业务消息不受此配置限制。显式超时会关闭连接并记为 `stream_idle_timeout`；该设置不是推理总时长或写入截止。未配置时不新增默认截止，也不会主动注入心跳。大帧已进入 TCP 写入后不能被控制帧穿插；持续慢读仍受到网络背压约束。


| 字段 | 说明 |
| --- | --- |
| `responseTimeoutSeconds` | 单次上游首响应截止；null 不限制单次上游等待 |
| `streamIdleTimeoutSeconds` | HTTP 流两次输出之间、WebSocket 首条业务消息后的双向帧活动之间的最长空闲；null 不限制 |
| `maxStreamErrorRetries` | HTTP 200 Responses SSE 首个业务输出前（或完整缓冲终态前）的暂时性错误，当前入口额外重试次数；默认 0 |
| `failoverOnStreamError` | 上述重试耗尽后是否切换入口；默认 false |
| `max500Retries` | 当前入口收到 500 后的额外重试次数 |
| `failoverOn500` | 500 重试耗尽后是否切换入口 |
| `retryDelaySeconds` | 最终失败响应使用的 retry delay |
| `passThroughRetryDelay` | 是否透传 `Retry-After` / `retry_delay` |
| `sessionStickyRetries` | 粘性调度组遇到可重试故障时的额外尝试次数 |
| `maxDeferredRounds` | 可重试故障最多跨越的轮数；0 不限 |
| `maxRetryDurationSeconds` | 可重试故障的总时长；0 不限 |
| `retryRateLimitUntilAvailable` | 开启后整轮失败全部为 429/503 时持续退避重试且不透传，忽略轮数、时长与总尝试上限；默认关闭 |

客户端断开会取消上游请求和等待。有限的轮数或总时长通常比两个值都为 0 更容易排障。代理尽量返回最终实际的上游状态和错误内容；尚未产生上游响应时，才会返回本地访问、路由、配置或连接错误。

`retryRateLimitUntilAvailable` 默认关闭，轮数、时长与总尝试上限照常终止重试并返回最后状态；开启后，整轮失败全部为上游 429/503（限流或暂不可用）时持续指数退避重试且不把 429/503 透传给客户端，不受 `maxDeferredRounds`、`maxRetryDurationSeconds` 与 `requestPolicy.maxTotalAttempts` 限制，直到上游恢复或客户端断开。同一轮内已返回 429 的入口不会由 `sessionStickyRetries` 立即重复尝试，而是等本轮退避后的下一轮再访问；上游给出超过 5 分钟的 `Retry-After` 时仍按远期冷却快速失败；显式 `requestPolicy.responseWaitTimeoutSeconds` 仍可作为总等待截止返回本地 504。连接错误、5xx、凭据等非 429/503 失败或与它们混合出现的轮次仍按配置上限终止。

HTTP 头、Responses SSE 结构化错误和 WebSocket 握手错误共用 `Retry-After` 解析，支持数字和 HTTP-date，HTTP 还支持 `retry-after-ms`；HTTP 结构化额度错误可提供 Google RetryInfo。单次提示上限为 300 秒；无上游提示时指数退避基数最多 30 秒，再加入不超过 20% 且最多 1 秒的正向抖动（总等待仍不超过 300 秒）。若一次等待不能完整落在 `maxRetryDurationSeconds` 内，结束重试并保留最终实际响应，不缩短等待后提前请求上游；每次后续尝试前也检查预算。该预算不截断已经开始的正常响应。

`passThroughRetryDelay` 开启时，对外 HTTP `Retry-After` 和本地错误中的退避值同样最多 300 秒；关闭只隐藏这些提示，内部退避仍生效。原生 SSE/WebSocket 的业务错误正文保持原样，不为截断或隐藏退避信息重写业务帧。Ping/Pong 刷新 WebSocket 活动时间，但不计入业务消息数。

## Codex 请求观测

通用客户端身份、形态、代理角色及独立 `requestKind` 见 [客户端归因](client-attribution.md)。新增规则只对新请求生效，历史记录不重算。

Codex 归因使用独立的观测字段，不改变 featureRules 或出站请求构造。统计中的代理角色区分 Guardian、记忆任务和普通子代理；`request_kind` 区分预热、生成回合、上下文压缩和记忆提取，`turn` 也可能属于内部任务，需与角色一起看。

旧 Responses WebSocket 记录按历史连接口径保留，详情仍展示当时采集的逻辑 create 数和最近 64 条 turn/response 关联；新 Responses 请求通过 HTTP/SSE 逐请求结算。统计页的 Codex 逻辑请求数独立计算，不能与连接数相加。超过观测大小、明细淘汰、关联不明和旧连接缺少证据均明确标记，不猜测未记录的回合。`historyInitialization`、`analyticsEnabled` 和 MCP 来源数量只用于诊断，不参与授权、计费或路由。

## featureRules

内建规则 ID 为 `websearch`、`webfetch`、`classifier`，默认关闭。启用后可指定目标模型、协议、入口和 reasoning effort。规则识别 Claude Code 的独立子请求，不扫描主会话的全部历史。`endpointID` 固定入口时会绕过普通映射筛选；入口不可用时才回到候选序列。

## 迁移与保存

加载 v3–v6 时，程序先生成 0600 的 `config.before-schema-v7-时间.json`，再原子写入并复读校验。失败会保留旧文件。迁移不会读取或改写只存在的 `keys.json`；请人工建立 v7 配置。

WebUI 保存使用 generation-safe PUT，防止两个页面互相覆盖。手工编辑后，Linux 执行 `systemctl reload`，Compose 可在管理页重载或重启容器；管理监听和密码路径变化需要重启。配置目录和运行数据库不要让多个实例共享。

## 凭据边界

`endpoints[].apiKey` 只发给对应上游；`listener.authToken` 只用于客户端到 Sumpter；Linux `admin-password` 只用于管理页登录；`X-Sumpter-*` 项目归因头只在入站统计使用，转发上游前会剥离。诊断捕获可能含原始正文和 Header，默认关闭，导出前必须自行脱敏。

### HTTP 200 流内暂时性错误

`maxStreamErrorRetries` 与 `failoverOnStreamError` 独立于 HTTP 500、粘性重试和跨轮重试。启用后 Responses SSE 默认在前奏阶段（首个业务输出前）缓冲并按「初次 + 重试次数」重跑；同一请求内每个入口的流错误预算不会因跨轮或粘性重试重置。旧配置默认次数为 0、切换关闭，保持直接转发行为。

匹配 Responses SSE 终态中的结构化错误码：`rate_limit_exceeded`、`server_error`、`internal_server_error`、`overloaded_error`、`service_unavailable`、`slow_down`、`server_is_overloaded`。在终态前，上游 EOF、传输错误或配置的流空闲超时也进入该策略。参数错误、鉴权错误、余额或组织/项目额度耗尽、未知错误与 `response.incomplete` 不进入此策略。

开启后，Responses SSE 默认使用前奏保护（`prelude`）：在首个非生命周期事件前缓冲并在遇到断流、限流或服务器错误时丢弃重试，一旦开始产生业务输出即实时转发；若需支持吐出内容后的中途断流恢复，可在 `requestPolicy.streamProtection` 中改选 `complete` 完整缓冲到终态（会等待整条响应结束再交付，拉高首字延迟并使客户端实时流速率失效）。单流正文默认 16 MiB、8192 块，总回放缓冲默认 128 MiB；达到额度后恢复普通实时转发，此后的断流不重放。`requestPolicy` 可调整额度或设置缓冲时限，详见[请求策略](request-policy.md)。客户端断开会取消等待和上游请求。后台 Responses、Realtime、非 SSE 和压缩流不参与。重试耗尽后保留最后实际响应或返回明确的代理错误。每次失败保留真实上游状态及请求 ID。

例如可设置 `maxStreamErrorRetries: 2`、`failoverOnStreamError: true` 和 `maxRetryDurationSeconds: 60`。默认次数 0 且切换关闭，流错误重试关闭；0 不表示无限次数。


## 入站资源保护与诊断导出

requestPolicy.ingress 默认限制单请求及解压输出各 256 MiB、共享缓冲 1024 MiB、预处理并发 4、解压并发 2、读体空闲/总时限 30/300 秒；requestPolicy.websocket 默认帧与消息各 256 MiB、连接数 4、首个客户端业务消息期限 30 秒。两端请求策略面板可编辑，字段范围、动态降低额度和生命周期见[请求策略](request-policy.md#入站安全额度)。保持 schema v7，省略字段的旧配置使用这些默认值，不迁移数据库。

诊断导出的 maxParseMib 仅影响脱敏，默认 64，允许 1–256。JSON 限制单份正文，SSE 限制单个完整事件，累计流大小继续由捕获容量约束。脱敏副本的响应正文与处理状态在 redactedResponseBody（每次上游尝试）及 redactedClientBody（客户端输出），原始 Chunk 只带大小、时序和截断标记。解析失败、超限、捕获缺口、无效编码与不可还原的压缩数据都会明确省略，不退回原文。最多两个处理任务、四个等待任务，等待不超过 30 秒；繁忙返回 429。原始捕获和 raw 导出保持原样。规则不能识别所有自然语言机密，分享前需检查。

CSV 导出将事件、项目、会话中的危险文本字段加前置单引号，再做 CSV 引用和转义；数值保持原有表示。包含前导空白、控制字符与全角公式符号的危险文本同样处理。数据库与 JSONL 不受影响；程序交换建议使用 JSONL。CSV 防护不保证被表格软件再次编辑、保存后仍然存在。
