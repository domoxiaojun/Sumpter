import assert from 'node:assert/strict';
import test from 'node:test';
import { eventOutputSpeed, formatOutputTokensPerSecond } from '../src/utils/outputSpeed.js';

test('输出速度按一位小数显示，空值是破折号', () => {
  assert.equal(formatOutputTokensPerSecond(12.34), '12.3 tok/s');
  assert.equal(formatOutputTokensPerSecond(0), '0.0 tok/s');
  assert.equal(formatOutputTokensPerSecond(null), '—');
  assert.equal(formatOutputTokensPerSecond(undefined), '—');
});

test('单批输出优先显示上游平均（provider -> upstreamDuration -> durationMS），并排除零输出与说明观测细节', () => {
  const event = {
    kind: 'client',
    phase: 'completed',
    outcome: 'succeeded',
    durationMS: 16731,
    ttfbMS: 15315,
    upstreamDurationMS: 10000,
    streamTrace: { usage: { outputTokens: 434 }, providerResponseDurationMS: 9000 },
  };
  assert.equal(eventOutputSpeed(event).text, '上游平均 48.2 tok/s');

  const upstreamFallback = {
    ...event,
    streamTrace: { usage: { outputTokens: 400 } },
  };
  assert.equal(eventOutputSpeed(upstreamFallback).text, '上游平均 40.0 tok/s');

  const observed = eventOutputSpeed({
    ...event,
    outputTokensPerSecond: 75.7,
    streamTrace: {
      outputSpanMS: 2000,
      serverToolPauseMS: 1500,
      reasoningOutputObserved: false,
      usage: { outputTokens: 200, reasoningTokens: 50 },
    },
  });
  assert.equal(observed.text, '75.7 tok/s');
  assert.match(observed.help, /服务端工具等待/);
  assert.match(observed.help, /未流式输出的思考 Token/);

  const legacy = { ...event, upstreamDurationMS: undefined, streamTrace: undefined, usageSummary: { outputTokens: 434 } };
  assert.equal(eventOutputSpeed(legacy).text, '全程平均 25.9 tok/s');
  assert.equal(eventOutputSpeed({ ...legacy, usageSummary: { outputTokens: 0 } }), null);
  for (const fields of [{ phase: 'inFlight' }, { outcome: 'failed' }, { outcome: 'cancelled' }, { kind: 'upstream' },
    { requestPurpose: 'token_count' }, { requestMethod: 'GET' }, { transport: 'websocket' }, { usageSummary: {} }, { durationMS: 0 }]) {
    assert.equal(eventOutputSpeed({ ...legacy, ...fields }), null);
  }
});

test('进行中请求按实时滑窗阶段渲染 TPS 文案', () => {
  const inFlight = { kind: 'client', phase: 'inFlight', requestID: 'req-live' };
  assert.equal(eventOutputSpeed(inFlight, null), null);
  assert.equal(eventOutputSpeed(inFlight, { stage: 'waiting_first_output', outputTokens: 0, isEstimated: true }).text, '等待首字…');
  assert.equal(eventOutputSpeed(inFlight, { stage: 'server_tool', outputTokens: 12, isEstimated: true }).text, '工具执行中');
  assert.equal(
    eventOutputSpeed(inFlight, { stage: 'stalled', outputTokensPerSecond: 12.3, outputTokens: 40, isEstimated: true }).text,
    '停顿 · 12.3 tok/s',
  );
  assert.equal(
    eventOutputSpeed(inFlight, { stage: 'streaming', outputTokensPerSecond: 64.2, outputTokens: 80, isEstimated: true }).text,
    '实时 ≈ 64.2 tok/s',
  );
  assert.equal(
    eventOutputSpeed(inFlight, { stage: 'streaming', outputTokensPerSecond: 58.0, outputTokens: 80, isEstimated: false }).text,
    '实时 58.0 tok/s',
  );
  assert.equal(
    eventOutputSpeed(inFlight, { stage: 'streaming', cumulativeTokensPerSecond: 40.0, outputTokens: 12, isEstimated: true }).text,
    '实时 ≈ 40.0 tok/s',
  );
});
