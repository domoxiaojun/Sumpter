export const DEFAULT_INGRESS = { maxBodyMib: 256, maxDecodedBodyMib: 256, maxBufferedMib: 1024, maxPreprocessing: 4, maxDecompressions: 2, bodyIdleTimeoutSeconds: 30, bodyReadTimeoutSeconds: 300 };
export const DEFAULT_WEBSOCKET = { maxFrameMib: 256, maxMessageMib: 256, maxConnections: 4, firstMessageTimeoutSeconds: 30 };
export const DEFAULT_LIMITS = { maxConcurrent: 0, maxQueued: 128, queueTimeoutSeconds: 30, requestsPerMinute: 0 };
export const DEFAULT_REQUEST_POLICY = { ingress: DEFAULT_INGRESS, websocket: DEFAULT_WEBSOCKET, maxTotalAttempts: 0, responseWaitTimeoutSeconds: 0, maxConsecutiveNoResponse: 3, noResponseCooldownSeconds: 300, streamProtection: 'prelude', streamBufferMib: 16, streamBufferChunks: 8192, streamBufferSeconds: 0, maxBufferedMib: 128, global: DEFAULT_LIMITS, endpoints: {} };

export function requestPolicy(value = {}) {
  const result = structuredClone({ ...DEFAULT_REQUEST_POLICY, ...value, ingress: { ...DEFAULT_INGRESS, ...value.ingress }, websocket: { ...DEFAULT_WEBSOCKET, ...value.websocket }, global: { ...DEFAULT_LIMITS, ...value.global } });
  for (const [id, endpoint] of Object.entries(result.endpoints)) result.endpoints[id] = { ...endpoint, limits: { ...DEFAULT_LIMITS, ...endpoint.limits }, models: { ...endpoint.models } };
  return result;
}

const COMPATIBILITY_KEYS = ['strictTools', 'grammarTools', 'developerRole', 'structuredOutput'];

function pruneCompatibilityMap(mapping = {}) {
  const next = {};
  for (const [model, profile] of Object.entries(mapping || {})) {
    const trimmed = String(model).trim();
    if (!trimmed || !profile || typeof profile !== 'object') continue;
    const cleanedProfile = {};
    for (const key of COMPATIBILITY_KEYS) {
      if (typeof profile[key] === 'boolean') {
        cleanedProfile[key] = profile[key];
      }
    }
    if (Object.keys(cleanedProfile).length > 0) {
      next[trimmed] = cleanedProfile;
    }
  }
  return next;
}

function isDefaultLimits(limits) {
  if (!limits || typeof limits !== 'object') return true;
  return Object.entries(DEFAULT_LIMITS).every(([key, def]) => (limits[key] ?? def) === def);
}

function isDefaultQuota(quota) {
  if (!quota || typeof quota !== 'object') return true;
  const models = Array.isArray(quota.allowedModels) ? quota.allowedModels.filter((item) => String(item ?? '').trim()) : [];
  return models.length === 0
    && (quota.requestsPerMinute ?? 0) === 0
    && (quota.requestsPerDay ?? 0) === 0
    && (quota.tokensPerDay ?? 0) === 0;
}

export function pruneEndpointPolicy(endpoint) {
  if (!endpoint || typeof endpoint !== 'object') return null;
  const limits = { ...DEFAULT_LIMITS, ...(endpoint.limits || {}) };
  const models = pruneCompatibilityMap(endpoint.models);
  const protocolModels = {};
  for (const [protocolKey, mapping] of Object.entries(endpoint.protocolModels || {})) {
    const cleaned = pruneCompatibilityMap(mapping);
    if (Object.keys(cleaned).length > 0) {
      protocolModels[protocolKey] = cleaned;
    }
  }
  const hasQuota = !isDefaultQuota(endpoint.quota);
  if (isDefaultLimits(limits) && !hasQuota && Object.keys(models).length === 0 && Object.keys(protocolModels).length === 0) {
    return null;
  }
  const result = { limits, models };
  if (hasQuota) {
    result.quota = structuredClone(endpoint.quota);
  }
  if (Object.keys(protocolModels).length > 0) {
    result.protocolModels = protocolModels;
  }
  return result;
}

export function pruneRequestPolicy(policy) {
  const next = structuredClone(policy);
  const endpoints = {};
  for (const [endpointID, endpoint] of Object.entries(next.endpoints || {})) {
    const cleaned = pruneEndpointPolicy(endpoint);
    if (cleaned) endpoints[endpointID] = cleaned;
  }
  next.endpoints = endpoints;
  return next;
}

export function validateRequestPolicy(value) {
  const check = (v, min, max, label) => { if (!Number.isInteger(v) || v < min || v > max) throw new Error(`${label}必须是 ${min}–${max} 的整数`); };
  for (const [key, max] of Object.entries({ maxBodyMib: 1024, maxDecodedBodyMib: 1024, maxBufferedMib: 16384, maxPreprocessing: 64, maxDecompressions: 64, bodyIdleTimeoutSeconds: 3600, bodyReadTimeoutSeconds: 86400 })) check(value.ingress?.[key], 1, max, `入站 ${key}`);
  for (const [key, max] of Object.entries({ maxFrameMib: 1024, maxMessageMib: 1024, maxConnections: 1024, firstMessageTimeoutSeconds: 3600 })) check(value.websocket?.[key], 1, max, `WebSocket ${key}`);
  if (value.ingress.maxBufferedMib < value.ingress.maxBodyMib + value.ingress.maxDecodedBodyMib) throw new Error('入站总缓冲必须容纳原始体上限与解压输出上限之和');
  if (value.ingress.bodyReadTimeoutSeconds < value.ingress.bodyIdleTimeoutSeconds) throw new Error('读体总时限不得小于空闲时限');
  if (value.websocket.maxFrameMib > value.websocket.maxMessageMib) throw new Error('WebSocket 帧上限不得超过消息上限');
  check(value.maxTotalAttempts, 0, 10000, '总尝试上限');
  check(value.responseWaitTimeoutSeconds, 0, 86400, '代理响应等待上限');
  check(value.maxConsecutiveNoResponse, 0, 100, '连续无响应上限');
  check(value.noResponseCooldownSeconds, 1, 3600, '相同请求拦截时长');
  check(value.streamBufferMib, 1, 256, '单流缓冲'); check(value.maxBufferedMib, 1, 4096, '总缓冲');
  check(value.streamBufferChunks, 16, 65536, '响应块上限'); check(value.streamBufferSeconds, 0, 3600, '缓冲时限');
  if (!['complete', 'prelude'].includes(value.streamProtection)) throw new Error('请选择有效的流式策略');
  for (const limits of [value.global, ...Object.values(value.endpoints).map(p => p.limits)]) {
    check(limits.maxConcurrent, 0, 10000, '并发上限'); check(limits.maxQueued, 0, 10000, '队列上限');
    check(limits.queueTimeoutSeconds, 1, 300, '排队时限'); check(limits.requestsPerMinute, 0, 1000000, '每分钟请求上限');
  }
  return value;
}

export const traceActions = { plan: '规划', candidate: '候选', affinity: '会话归属', rule: '分流规则', queue: '排队', attempt: '发送上游', headers: '响应头', buffer: '缓冲', failure: '失败分类', skip: '跳过', admission_rejected: '本地限流', retry_scheduled: '计划重试', retry_wait: '重试等待', stop: '停止', first_chunk: '首个响应块', complete: '完成' };
export const traceReasons = { configured_candidates: '按配置选择候选', native: '原生转发', translated: '协议转换', admitted: '获得发送名额', send: '开始发送', received: '已收到响应头', first_chunk_received: '已收到响应块', transport_error: '连接失败', terminal: '已收到终态', first_output: '开始实时转发', time_budget: '达到缓冲时限', global_buffer_budget: '达到总缓冲额度', chunk_budget: '达到响应块数上限', byte_budget: '达到单流缓冲额度', quota_exhausted: '额度耗尽', credential: '鉴权错误', model_unsupported: '模型不支持', model_not_allowed: '模型不在白名单', rate_limit: '暂时限流', rate_limit_exceeded: '每分钟限流超限', daily_request_quota_exceeded: '日请求配额超限', daily_token_quota_exceeded: '日 Token 配额超限', upstream_error: '上游错误', queue_full: '队列已满', queue_timeout: '排队超时', attempt_budget: '达到总尝试上限', response_wait_timeout: '代理响应等待达到上限', no_response_retry_exhausted: '连续未收到响应，已停止向该入口重试', backoff: '退避', wait_completed: '等待结束', same_group_capacity: '优先选择同组空闲入口', session_group: '从当前会话调度组开始', idle_timeout: '缓冲期间流空闲超时', missing_terminal: '上游未发送终态', retryable_terminal: '可重试的协议错误', failed: '失败', finished: '结束', cancelled: '已取消' };
