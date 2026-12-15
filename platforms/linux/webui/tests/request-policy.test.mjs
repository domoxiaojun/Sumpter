import test from 'node:test';
import assert from 'node:assert/strict';
import { DEFAULT_LIMITS, pruneEndpointPolicy, pruneRequestPolicy, requestPolicy, traceReasons, validateRequestPolicy } from '../src/utils/requestPolicy.js';
import { isForbiddenCustomHeader, isValidProxyURL, maskProxyURL, normalizeCustomHeaders } from '../src/services/api.js';
import { mergeRuntimeEvent } from '../src/utils/runtimeEvents.js';
import { failureKindLabel, formatRetryMaxRounds } from '../src/utils/helpers.js';

test('入站与 WebSocket 额度采用安全默认值、深合并并拒绝非法组合', () => {
  const original = { ingress: { maxPreprocessing: 3 }, websocket: { maxConnections: 8 } };
  const draft = requestPolicy(original);
  assert.equal(draft.ingress.maxBodyMib, 256);
  assert.equal(draft.ingress.maxDecodedBodyMib, 256);
  assert.equal(draft.ingress.maxBufferedMib, 1024);
  assert.equal(draft.websocket.maxFrameMib, 256);
  assert.equal(draft.websocket.maxMessageMib, 256);
  assert.equal(draft.ingress.maxPreprocessing, 3);
  draft.websocket.maxConnections = 2;
  assert.equal(original.websocket.maxConnections, 8);
  assert.deepEqual(validateRequestPolicy(requestPolicy(JSON.parse(JSON.stringify(draft)))) , draft);
  for (const group of ['ingress', 'websocket']) {
    for (const key of Object.keys(draft[group])) {
      for (const invalid of [0, -1, 1.5, Infinity, NaN, '']) {
        const changed = requestPolicy(draft); changed[group][key] = invalid;
        assert.throws(() => validateRequestPolicy(changed), `${group}.${key}=${invalid}`);
      }
    }
  }
  for (const values of [{ ingress: { maxBufferedMib: 511 } }, { ingress: { bodyReadTimeoutSeconds: 29 } }, { websocket: { maxFrameMib: 257 } }]) {
    assert.throws(() => validateRequestPolicy(requestPolicy(values)));
  }
});

test('策略默认值启用连续无响应保护，合并局部设置并保留协议声明', () => {
  const source = { endpoints: { a: { limits: { maxConcurrent: 2 }, protocolModels: { 'openai-responses': { m: { strictTools: false } } } } } };
  const draft = requestPolicy(source);
  assert.equal(draft.streamProtection, 'prelude');
  assert.equal(validateRequestPolicy(requestPolicy({ streamProtection: 'complete' })).streamProtection, 'complete');
  assert.equal(draft.maxTotalAttempts, 0);
  assert.equal(draft.responseWaitTimeoutSeconds, 0);
  assert.equal(draft.maxConsecutiveNoResponse, 3);
  assert.equal(draft.noResponseCooldownSeconds, 300);
  assert.equal(draft.endpoints.a.limits.maxQueued, 128);
  assert.equal(draft.endpoints.a.protocolModels['openai-responses'].m.strictTools, false);
  draft.endpoints.a.protocolModels['openai-responses'].m.strictTools = true;
  assert.equal(source.endpoints.a.protocolModels['openai-responses'].m.strictTools, false);
  validateRequestPolicy(draft);
});

test('连续无响应保护允许显式关闭，拒绝越界设置并显示保护终态', () => {
  const disabled = requestPolicy({ maxConsecutiveNoResponse: 0, noResponseCooldownSeconds: 60 });
  validateRequestPolicy(disabled);
  assert.equal(disabled.maxConsecutiveNoResponse, 0);
  for (const [key, value] of [['maxConsecutiveNoResponse', -1], ['maxConsecutiveNoResponse', 101], ['maxConsecutiveNoResponse', 1.5], ['noResponseCooldownSeconds', 0], ['noResponseCooldownSeconds', 3601]]) {
    assert.throws(() => validateRequestPolicy({ ...disabled, [key]: value }));
  }
  assert.equal(failureKindLabel('no_response_retry_exhausted'), '连续未收到响应，已停止重试');
  assert.equal(traceReasons.no_response_retry_exhausted, '连续未收到响应，已停止向该入口重试');
});

test('策略拒绝空数字、非整数、越界值和未知流模式', () => {
  for (const [key, value] of [['streamBufferMib', ''], ['maxTotalAttempts', 1.5], ['responseWaitTimeoutSeconds', 86401], ['maxBufferedMib', 0], ['streamBufferSeconds', -1], ['streamProtection', 'guess']]) {
    assert.throws(() => validateRequestPolicy({ ...requestPolicy(), [key]: value }));
  }
  const draft = requestPolicy();
  draft.global.queueTimeoutSeconds = 301;
  assert.throws(() => validateRequestPolicy(draft));
});

test('请求列表投影不会覆盖详情中的路由时间线，完整事件仍可清除', () => {
  const previous = { id: 'r', changeSeq: 2, requestTrace: { steps: [{ action: 'queue', durationMs: 20 }], omitted: 0 } };
  assert.deepEqual(mergeRuntimeEvent(previous, { id: 'r', changeSeq: 3, detailsOmitted: true }).requestTrace, previous.requestTrace);
  assert.equal(mergeRuntimeEvent(previous, { id: 'r', changeSeq: 3, requestTrace: null }).requestTrace, null);
});

test('请求策略剪枝会清理全未知与默认孤立入口条目，并保留有效声明', () => {
  const cleanedEndpoint = pruneEndpointPolicy({
    limits: { ...DEFAULT_LIMITS },
    models: { '*': { strictTools: null } },
    protocolModels: { openai: { 'gpt-5': { grammarTools: null } } },
  });
  assert.equal(cleanedEndpoint, null);

  const pruned = pruneRequestPolicy(requestPolicy({
    endpoints: {
      emptyOnly: { limits: { ...DEFAULT_LIMITS }, models: { '*': { strictTools: null } } },
      active: { limits: { maxConcurrent: 4 }, protocolModels: { openai: { '*': { strictTools: false, grammarTools: null }, empty: {} } } },
    },
  }));
  assert.equal(pruned.endpoints.emptyOnly, undefined);
  assert.equal(pruned.endpoints.active.limits.maxConcurrent, 4);
  assert.deepEqual(pruned.endpoints.active.protocolModels, { openai: { '*': { strictTools: false } } });
});

test('故障重试最大轮数 0 显示为不限，正数显示轮数', () => {
  assert.equal(formatRetryMaxRounds(0), '不限');
  assert.equal(formatRetryMaxRounds(undefined), '不限');
  assert.equal(formatRetryMaxRounds(3), '3 轮');
});

test('请求策略剪枝保留阶段 3B 入口 quota 与顶层治理字段', () => {
  const pruned = pruneRequestPolicy(requestPolicy({
    maxClientRetryAfterSeconds: 30,
    uploadStallTimeoutSeconds: 20,
    toolLoop: { maxConsecutiveIdenticalCalls: 3, maxConsecutiveSameTool: 6 },
    inboundTokens: { tok1: { allowedModels: ['claude-*'], requestsPerMinute: 10, requestsPerDay: 100, tokensPerDay: 50000 } },
    otlp: { enabled: true, endpoint: 'https://collector.invalid/v1/traces', headers: { Authorization: '__SUMPTER_REDACTED__' } },
    endpoints: {
      quotaOnly: {
        limits: { ...DEFAULT_LIMITS },
        quota: { allowedModels: ['gpt-5'], requestsPerMinute: 20, requestsPerDay: 200, tokensPerDay: 100000 },
        models: {},
      },
    },
  }));
  assert.equal(pruned.maxClientRetryAfterSeconds, 30);
  assert.equal(pruned.uploadStallTimeoutSeconds, 20);
  assert.equal(pruned.toolLoop.maxConsecutiveIdenticalCalls, 3);
  assert.deepEqual(pruned.inboundTokens.tok1.allowedModels, ['claude-*']);
  assert.equal(pruned.otlp.enabled, true);
  assert.deepEqual(pruned.endpoints.quotaOnly.quota, {
    allowedModels: ['gpt-5'],
    requestsPerMinute: 20,
    requestsPerDay: 200,
    tokensPerDay: 100000,
  });
});

test('代理脱敏处理密码中含 @ 且自定义头禁止覆写鉴权/非 ASCII 值', () => {
  assert.equal(maskProxyURL('http://user:p@ss@proxy.invalid:8080'), 'http://***@proxy.invalid:8080');
  assert.equal(isValidProxyURL('http://user:p@ss@proxy.invalid:8080'), false);
  assert.equal(isValidProxyURL('http://user:p%40ss@proxy.invalid:8080'), true);
  assert.equal(isValidProxyURL('http://proxy.invalid:8080?x=1'), false);
  assert.equal(isForbiddenCustomHeader('Authorization'), true);
  assert.equal(isForbiddenCustomHeader('x-api-key'), true);
  assert.equal(isForbiddenCustomHeader('Content-Type'), true);
  assert.equal(isForbiddenCustomHeader('Proxy-Authenticate'), true);
  assert.equal(isForbiddenCustomHeader('Sec-WebSocket-Protocol'), true);
  assert.equal(isForbiddenCustomHeader('X-Sumpter-Client'), true);
  assert.throws(() => normalizeCustomHeaders({ 'X-Team': '中文' }));
  assert.deepEqual(normalizeCustomHeaders({ 'X-Team': '__SUMPTER_REDACTED__' }), { 'X-Team': '__SUMPTER_REDACTED__' });
});

test('RoutingPage 显式导入 CardDescription 且自定义分流规则默认不强注入 websearch 并提供 Gemini 协议', async () => {
  const { readFileSync } = await import('node:fs');
  const routingSource = readFileSync(new URL('../src/pages/RoutingPage.jsx', import.meta.url), 'utf8');
  assert.match(routingSource, /import\s*\{[^}]*\bCardDescription\b[^}]*\}\s*from\s*'\.\.\/components\/ui\/card\.jsx'/);
  assert.match(routingSource, /match\.messagesContain/);

  const editorSource = readFileSync(new URL('../src/components/FeatureRuleEditor.jsx', import.meta.url), 'utf8');
  assert.match(editorSource, /requestKind:\s*rule\?\.match\?\.requestKind\s*\|\|\s*''/);
  assert.match(editorSource, /<option value="">不限请求用途<\/option>/);
  assert.match(editorSource, /<option value="gemini">Google Gemini<\/option>/);

  const providersSource = readFileSync(new URL('../src/pages/PrimaryProvidersPage.jsx', import.meta.url), 'utf8');
  assert.match(providersSource, /status:\s*'获取失败'[\s\S]*?attemptedAt:\s*new Date\(\)\.toISOString\(\)/);
});
