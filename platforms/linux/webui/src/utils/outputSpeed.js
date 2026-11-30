import { eventField, eventIsInFlight, eventOutcome, eventStreamTrace } from './helpers.js';
import { eventUsage } from './eventPresentation.js';

export function formatOutputTokensPerSecond(value) {
  const number = Number(value);
  if (value == null || value === '' || !Number.isFinite(number)) return '—';
  return `${number.toFixed(1)} tok/s`;
}

export function eventOutputSpeed(event) {
  if (event?.kind !== 'client' || eventIsInFlight(event) || eventOutcome(event) !== 'succeeded'
      || eventField(event, 'requestPurpose') === 'token_count') return null;

  const observed = eventField(event, 'outputTokensPerSecond');
  if (observed != null && observed !== '' && Number.isFinite(Number(observed)) && Number(observed) >= 0) {
    return { text: formatOutputTokensPerSecond(observed), help: '按上游首批至末批有效输出的间隔估算' };
  }
  const output = eventUsage(event)?.outputTokens;
  const method = eventField(event, 'requestMethod');
  if (!Number.isFinite(output) || output < 0 || event.transport === 'websocket' || (method && method !== 'POST')) return null;

  const providerMS = eventField(eventStreamTrace(event), 'providerResponseDurationMS');
  if (Number.isFinite(providerMS) && providerMS > 0) {
    return { text: `上游平均 ${formatOutputTokensPerSecond(output / (providerMS / 1000))}`, help: '输出 Token ÷ 上游从创建响应到完成的时长，包含首个输出前的等待' };
  }
  const totalMS = eventField(event, 'durationMS');
  if (!Number.isFinite(totalMS) || totalMS <= 0) return null;
  return { text: `全程平均 ${formatOutputTokensPerSecond(output / (totalMS / 1000))}`, help: '输出 Token ÷ 代理记录的请求总耗时，包含等待和重试' };
}

export function outputSpeedDetail(requests) {
  if (requests == null || !Number.isFinite(Number(requests))) return '首字之后的生成速度';
  return `基于 ${Number(requests).toLocaleString('en-US')} 个可计速请求`;
}
