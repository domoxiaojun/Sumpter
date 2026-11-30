import assert from 'node:assert/strict';
import test from 'node:test';
import { eventOutputSpeed, formatOutputTokensPerSecond } from '../src/utils/outputSpeed.js';

test('输出速度按一位小数显示，空值是破折号', () => {
  assert.equal(formatOutputTokensPerSecond(12.34), '12.3 tok/s');
  assert.equal(formatOutputTokensPerSecond(0), '0.0 tok/s');
  assert.equal(formatOutputTokensPerSecond(null), '—');
  assert.equal(formatOutputTokensPerSecond(undefined), '—');
});

test('单批输出优先显示上游平均，旧记录使用含等待的全程平均', () => {
  const event = { kind: 'client', phase: 'completed', outcome: 'succeeded', durationMS: 16731, ttfbMS: 15315,
    streamTrace: { usage: { outputTokens: 434 }, providerResponseDurationMS: 9000 } };
  assert.equal(eventOutputSpeed(event).text, '上游平均 48.2 tok/s');
  assert.equal(eventOutputSpeed({ ...event, outputTokensPerSecond: 75.7 }).text, '75.7 tok/s');
  const legacy = { ...event, streamTrace: undefined, usageSummary: { outputTokens: 434 } };
  assert.equal(eventOutputSpeed(legacy).text, '全程平均 25.9 tok/s');
  assert.equal(eventOutputSpeed({ ...legacy, usageSummary: { outputTokens: 0 } }).text, '全程平均 0.0 tok/s');
  for (const fields of [{ phase: 'inFlight' }, { outcome: 'failed' }, { outcome: 'cancelled' }, { kind: 'upstream' },
    { requestPurpose: 'token_count' }, { requestMethod: 'GET' }, { transport: 'websocket' }, { usageSummary: {} }, { durationMS: 0 }]) {
    assert.equal(eventOutputSpeed({ ...legacy, ...fields }), null);
  }
});
