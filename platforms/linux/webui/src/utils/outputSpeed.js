import { eventField, eventIsInFlight, eventOutcome, eventStreamTrace, formatDuration } from './helpers.js';
import { eventUsage } from './eventPresentation.js';

export function formatOutputTokensPerSecond(value) {
  const number = Number(value);
  if (value == null || value === '' || !Number.isFinite(number)) return '—';
  return `${number.toFixed(1)} tok/s`;
}

function liveEventOutputSpeed(liveStream) {
  if (!liveStream) return null;
  const stage = liveStream.stage;
  if (stage === 'waiting_first_output') {
    return {
      text: '等待首字…',
      help: '上游已建立响应，正在等待首个有效输出帧',
      live: true,
      stage,
    };
  }
  if (stage === 'server_tool') {
    return {
      text: '工具执行中',
      help: '上游正在执行服务端工具，工具耗时不计入有效输出速度',
      live: true,
      stage,
    };
  }
  if (stage === 'stalled') {
    const rate = liveStream.outputTokensPerSecond;
    const hasRate = rate != null && rate !== '' && Number.isFinite(Number(rate));
    return {
      text: hasRate ? `停顿 · ${formatOutputTokensPerSecond(rate)}` : '停顿中',
      help: '超过 2.5 秒未收到新输出帧（近 3 秒滑窗）',
      live: true,
      stage,
    };
  }
  const rate = liveStream.outputTokensPerSecond ?? liveStream.cumulativeTokensPerSecond;
  const hasRate = rate != null && rate !== '' && Number.isFinite(Number(rate));
  if (!hasRate) {
    return {
      text: '输出中…',
      help: '已收到首个输出帧，正在累计 3 秒滑窗速度样本',
      live: true,
      stage: stage || 'streaming',
    };
  }
  return {
    text: `${liveStream.isEstimated ? '实时 ≈ ' : '实时 '}${formatOutputTokensPerSecond(rate)}`,
    help: liveStream.isEstimated
      ? '近 3 秒滑窗实时输出速度（按文本启发式估算输出 Token，仅作参考）'
      : '近 3 秒滑窗实时输出速度（基于上游实时用量）',
    live: true,
    stage: stage || 'streaming',
  };
}

export function eventOutputSpeed(event, liveStream = null) {
  if (event?.kind !== 'client' || eventField(event, 'requestPurpose') === 'token_count') return null;
  if (eventIsInFlight(event)) {
    return liveEventOutputSpeed(liveStream);
  }
  if (eventOutcome(event) !== 'succeeded') return null;

  const trace = eventStreamTrace(event);
  const usage = eventUsage(event);
  const observed = eventField(event, 'outputTokensPerSecond');
  if (observed != null && observed !== '' && Number.isFinite(Number(observed)) && Number(observed) > 0) {
    const notes = ['按上游首批至末批有效输出的间隔估算'];
    const toolPauseMS = Number(eventField(trace, 'serverToolPauseMS'));
    if (Number.isFinite(toolPauseMS) && toolPauseMS > 0) {
      notes.push(`已扣除服务端工具等待 ${formatDuration(toolPauseMS)}`);
    }
    const reasoningTokens = Number(eventField(usage, 'reasoningTokens'));
    if (eventField(trace, 'reasoningOutputObserved') === false && Number.isFinite(reasoningTokens) && reasoningTokens > 0) {
      notes.push('已扣除未流式输出的思考 Token');
    }
    return { text: formatOutputTokensPerSecond(observed), help: notes.join('；') };
  }

  const output = usage?.outputTokens;
  const method = eventField(event, 'requestMethod');
  if (!Number.isFinite(output) || output <= 0 || event.transport === 'websocket' || (method && method !== 'POST')) return null;

  const providerMS = eventField(trace, 'providerResponseDurationMS');
  if (Number.isFinite(providerMS) && providerMS > 0) {
    return { text: `上游平均 ${formatOutputTokensPerSecond(output / (providerMS / 1000))}`, help: '输出 Token ÷ 上游从创建响应到完成的时长，包含首个输出前的等待' };
  }
  const upstreamMS = eventField(event, 'upstreamDurationMS', 'upstream_duration_ms');
  if (Number.isFinite(upstreamMS) && upstreamMS > 0) {
    return { text: `上游平均 ${formatOutputTokensPerSecond(output / (upstreamMS / 1000))}`, help: '输出 Token ÷ 末次上游尝试耗时，包含首个输出前的等待' };
  }
  const totalMS = eventField(event, 'durationMS');
  if (!Number.isFinite(totalMS) || totalMS <= 0) return null;
  return { text: `全程平均 ${formatOutputTokensPerSecond(output / (totalMS / 1000))}`, help: '输出 Token ÷ 代理记录的请求总耗时，包含等待和重试' };
}

export function outputSpeedDetail(requests) {
  if (requests == null || !Number.isFinite(Number(requests))) return '首字之后的生成速度';
  return `基于 ${Number(requests).toLocaleString('en-US')} 个可计速请求`;
}
