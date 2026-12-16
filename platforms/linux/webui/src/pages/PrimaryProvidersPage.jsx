import { useEffect, useRef, useState } from 'react';
import {
  ChevronDown,
  ChevronRight,
  ChevronUp,
  Coins,
  GripVertical,
  Pencil,
  Plus,
  RefreshCw,
  Server,
  Trash2,
  Wrench,
} from 'lucide-react';
import { cn } from '../lib/utils.js';
import { useAppControls } from '../context/AppContext.jsx';
import { useUnsavedChanges } from '../hooks/useUnsavedChanges.js';
import { EffortChoice } from '../components/EffortChoice.jsx';
import { catalogEfforts, tierLabel, validEffort } from '../utils/catalogOptions.js';
import { DataTable } from '../components/DataTable.jsx';
import { PricingPanel } from '../components/AnalyticsV2Workspace.jsx';
import { QuickToggle } from '../components/QuickToggle.jsx';
import { StatusBadge } from '../components/StatusBadge.jsx';
import {
  api,
  formatCustomHeadersText,
  isValidProxyURL,
  isValidResolveIP,
  maskProxyURL,
  normalizeProxyURL,
  normalizeResolveIP,
  parseCustomHeadersText,
} from '../services/api.js';
import { Textarea } from '../components/ui/textarea.jsx';
import { UserAgentEditor } from '../components/UserAgentEditor.jsx';
import { normalizeUserAgentSettings, userAgentSummary } from '../utils/userAgent.js';
import { addEndpointModelsToGroups, addEndpointToLibrary } from '../utils/modelGroups.js';
import { clone, formatRetryMaxRounds, formatTimestamp } from '../utils/helpers.js';
import { ENDPOINT_PROTOCOL_MODES, endpointProtocolLabel, normalizeEndpointProtocol } from '../utils/protocols.js';
import { Badge } from '../components/ui/badge.jsx';
import { Button } from '../components/ui/button.jsx';
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '../components/ui/card.jsx';
import { Checkbox } from '../components/ui/checkbox.jsx';
import { Input } from '../components/ui/input.jsx';
import { Label } from '../components/ui/label.jsx';
import { NativeSelect } from '../components/ui/native-select.jsx';
import { PageHeader } from '../components/ui/page-header.jsx';

function endpointMappings(endpoint) {
  return endpoint?.modelMappings || endpoint?.mappings || [];
}

// Keep catalog IDs aligned with the Rust model-name parser before matching or
// persisting a mapping. Catalogs may expose reasoning/context suffixes; those
// are transport decorations, not distinct client IDs.
function cleanCatalogModel(model) {
  return String(model || '')
    .trim()
    .replace(/\[[^\]]*\]\s*$/, '')
    .replace(/\s*\(\s*(?:none|auto|minimal|low|medium|high|xhigh|max|ultra|persistent)\s*\)\s*$/i, '')
    .trim();
}

function readableCatalogModel(model) {
  return cleanCatalogModel(model);
}

function uniqueCatalogModels(values) {
  if (!Array.isArray(values)) return [];
  const seen = new Set();
  const result = [];
  for (const rawValue of values) {
    const model = readableCatalogModel(rawValue);
    const key = modelKey(model);
    if (!key || seen.has(key)) continue;
    seen.add(key);
    result.push(model);
  }
  return result;
}

function catalogModels(endpoint) {
  return uniqueCatalogModels(endpoint?.catalog?.models);
}

function modelKey(model) {
  return readableCatalogModel(model).toLowerCase();
}

function defaultCatalogContext(model) {
  return /opus|fable/i.test(String(model || '')) ? 'oneMillion' : 'passThrough';
}

function catalogTimestamp(value) {
  if (!value) return '';
  const formatted = formatTimestamp(value, { date: true });
  return formatted === '-' ? String(value) : formatted;
}

function mappingClient(mapping) {
  return String(mapping?.from ?? mapping?.clientPattern ?? '').trim();
}

function mappingUpstream(mapping) {
  return String(mapping?.to ?? mapping?.upstreamModel ?? '').trim();
}

function LocalToggle({ initial, label, title, ariaLabel, onChange }) {
  const [checked, setChecked] = useState(Boolean(initial));
  return (
    <QuickToggle
      checked={checked}
      onChange={(value) => {
        setChecked(value);
        onChange?.(value);
      }}
      label={typeof label === 'function' ? label(checked) : (label || (checked ? '已启用' : '已停用'))}
      title={title}
      ariaLabel={ariaLabel}
    />
  );
}

// Keep the retry_delay input and its pass-through switch in one stateful
// surface.  The modal itself stores draft values in a closure for the save
// action, but the input disabled state must still react immediately when the
// user flips the switch.
function RetryDelayControls({ initialSeconds, initialEnabled, onChange }) {
  const [seconds, setSeconds] = useState(initialSeconds ?? '');
  const [enabled, setEnabled] = useState(Boolean(initialEnabled));

  const update = (nextSeconds, nextEnabled) => {
    onChange?.({ seconds: nextSeconds, enabled: nextEnabled });
  };

  return (
    <>
      <div className="space-y-1.5">
        <Label htmlFor="provider-retry-delay" className="text-xs font-medium text-muted-foreground">
          retry_delay 秒数
        </Label>
        <Input
          id="provider-retry-delay"
          type="number"
          min="0.1"
          step="0.1"
          className="h-9 font-mono text-xs tabular-nums"
          value={seconds}
          placeholder="例如 2.5"
          disabled={!enabled}
          onChange={(event) => {
            const nextSeconds = event.target.value ? Number(event.target.value) : '';
            setSeconds(nextSeconds);
            update(nextSeconds, enabled);
          }}
        />
        <span className="block text-[11px] text-muted-foreground">
          填写秒数后，最终失败响应可返回 retry_delay 数字字段。
        </span>
      </div>

      <div className="space-y-1.5">
        <span className="block text-xs font-medium text-muted-foreground">透传 retry_delay</span>
        <LocalToggle
          initial={enabled}
          label={(checked) => (checked ? '已开启' : '已关闭')}
          title="控制最终失败响应是否带回 retry_delay 与 Retry-After"
          ariaLabel="透传 retry_delay 与 Retry-After"
          onChange={(nextEnabled) => {
            setEnabled(nextEnabled);
            update(seconds, nextEnabled);
          }}
        />
        <span className="block text-[11px] text-muted-foreground">
          关闭后即使填写秒数，也不会把 retry_delay 或 Retry-After 返回给客户端。
        </span>
      </div>
    </>
  );
}

const PROVIDER_DRAG_INTERACTIVE_SELECTOR = 'button,input,select,textarea,a,summary,[role="button"]';

function providerDropPosition(event) {
  const bounds = event.currentTarget.getBoundingClientRect();
  return event.clientY >= bounds.top + bounds.height / 2 ? 'after' : 'before';
}

/**
 * Build a native drag image from the complete table row.  A row clone keeps
 * the preview aligned with the destination row and makes it obvious that the
 * whole Provider record (not one cell) is being moved.
 */
function createProviderDragImage(sourceRow) {
  if (!sourceRow || typeof document === 'undefined') return null;
  const bounds = sourceRow.getBoundingClientRect();
  const cloneNode = sourceRow.cloneNode(true);
  cloneNode.removeAttribute('aria-selected');
  cloneNode.classList.add('provider-drag-preview-row');
  const preview = sourceRow.tagName === 'TR' ? document.createElement('table') : document.createElement('div');
  preview.className = `provider-drag-preview${sourceRow.tagName === 'TR' ? ' data-table' : ''}`;
  preview.style.width = `${Math.max(280, Math.round(bounds.width))}px`;
  preview.style.maxWidth = `${Math.max(280, Math.round(bounds.width))}px`;
  if (sourceRow.tagName === 'TR') {
    const body = document.createElement('tbody');
    body.appendChild(cloneNode);
    preview.appendChild(body);
  } else {
    preview.appendChild(cloneNode);
  }
  preview.style.position = 'fixed';
  preview.style.left = '-10000px';
  preview.style.top = '-10000px';
  document.body.appendChild(preview);
  return preview;
}

function CatalogModelPicker({ models, onChange }) {
  const [selected, setSelected] = useState(() => new Set(models));

  const update = (next) => {
    setSelected(next);
    onChange?.([...next]);
  };

  const toggle = (model) => {
    const next = new Set(selected);
    if (next.has(model)) next.delete(model);
    else next.add(model);
    update(next);
  };

  const toggleAll = () => {
    update(selected.size === models.length ? new Set() : new Set(models));
  };

  return (
    <div className="space-y-3.5">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <span className="text-xs text-muted-foreground">
          选择目录中尚未映射的模型；默认全选。共 {models.length} 个。
        </span>
        <Button type="button" variant="outline" size="xs" onClick={toggleAll}>
          {selected.size === models.length ? '取消全选' : '全选'}
        </Button>
      </div>
      <div className="grid max-h-72 gap-2 overflow-y-auto rounded-2xl border border-border/80 bg-muted/20 p-3.5 sm:grid-cols-2">
        {models.map((model) => (
          <label
            key={model}
            className="flex cursor-pointer items-center gap-2.5 rounded-xl border border-border/75 bg-card px-3 py-2 text-xs transition-colors hover:border-border hover:bg-accent/45"
          >
            <Checkbox
              checked={selected.has(model)}
              onChange={() => toggle(model)}
            />
            <span className="break-all font-mono text-xs text-foreground">{model}</span>
          </label>
        ))}
      </div>
      <span className="block text-[11px] leading-relaxed text-muted-foreground">
        将按入口协议和模型映射生成客户端模型名与上游模型名。
      </span>
    </div>
  );
}

const MAPPING_THINKING_OPTIONS = [['adaptive', '自适应'], ['passThrough', '透传'], ['disable', '禁用']];
const MAPPING_CONTEXT_OPTIONS = [['passThrough', '标准/透传'], ['oneMillion', '1M 上下文'], ['strip', '剥离 1M']];
const MAPPING_EDITABLE_FIELDS = ['metadataModel', 'metadataOverrides', 'from', 'to', 'clientPattern', 'upstreamModel', 'thinking', 'effort', 'context', 'failoverTimeoutSeconds'];

const parameterFields = [
  ['contextWindow', '默认窗口', 'number'], ['maxContextWindow', '最大窗口', 'number'], ['maxOutputTokens', '最大输出', 'number'],
  ['reasoningLevels', '推理档位', 'list'], ['defaultReasoningLevel', '默认档位', 'text'],
  ['inputModalities', '输入模态', 'list'], ['outputModalities', '输出模态', 'list'],
];

function metadataPatch(fields) {
  const metadataOverrides = {};
  for (const [key, , kind] of parameterFields) {
    const value = fields[key]?.trim().toLowerCase();
    if (!value) continue;
    metadataOverrides[key] = kind === 'number' ? Number(value) : kind === 'list' ? value.split(',').map((s) => s.trim()).filter(Boolean) : value;
  }
  if (fields.force === 'true' && Object.keys(metadataOverrides).length) metadataOverrides.force = true;
  return Object.keys(metadataOverrides).length ? { metadataOverrides } : {};
}

function CatalogParameters({ row, detail, patch }) {
  const reference = detail?.reference;
  return (
    <details className="col-span-full ml-11 text-xs text-muted-foreground">
      <summary className="cursor-pointer py-1 hover:text-foreground">
        目录参数 · {detail?.status || '待匹配'} · {detail?.canonical || row.metadataModel || '自动'}
        {detail && !Object.keys(detail.sources).length && ' · 使用兼容默认'}
        {!!detail?.conflicts.length && ` · ${new Set(detail.conflicts).size} 项差异`}
      </summary>
      <div className="my-2 space-y-3 rounded-lg border bg-muted/20 p-3">
        <p>下方显示已保存的入口参数，切换路由时取交集。留空自动，多值用英文逗号分隔。规范型号不改变请求名。</p>
        <div className="grid grid-cols-2 gap-3 xl:grid-cols-4">
          <label>规范型号<Input className="my-1 h-8" placeholder={detail?.canonical || '自动匹配'} value={row.metadataModel} onChange={(e) => patch({ metadataModel: e.target.value })} /></label>
          {parameterFields.map(([key, label, kind]) => (
            <label key={key} className="min-w-0 break-words">{label}
              <Input className="my-1 h-8" type={kind === 'number' ? 'number' : 'text'} placeholder="自动" value={row.parameters[key] ?? ''} onChange={(e) => patch({ parameters: { ...row.parameters, [key]: e.target.value } })} />
              {detail && <span className={detail.conflicts.includes(key) ? 'text-status-warning' : ''}>{String(detail.parameters[key] ?? '未知')} · {detail.sources[key] || '兼容默认'}</span>}
            </label>
          ))}
        </div>
        {detail && (
          <div className="space-y-1 break-words">
            <p>上游声明速度：{tierLabel(detail.serviceTiers)} · Responses 共同速度：{tierLabel(detail.effectiveTiers)}</p>
            {detail.effectiveParameters && <p>Codex / Responses：默认窗口 {detail.effectiveParameters.contextWindow} · 最大窗口 {detail.effectiveParameters.maxContextWindow} · 最大输出 {detail.effectiveParameters.maxOutputTokens} · 推理 {detail.effectiveEfforts?.join('、') ?? '未知'}{detail.effectiveEfforts?.length === 0 && '无共同档位'}</p>}
            {detail.routeNotes?.map((note, index) => <p className="text-status-warning" key={index}>{note}</p>)}
            {!!detail.conflicts.length && <p className="text-status-warning">来源差异：{detail.conflicts.join('、')}</p>}
          </div>
        )}
        <label className="flex items-center gap-2 text-foreground">
          <Checkbox checked={row.parameters.force === 'true'} onChange={(e) => patch({ parameters: { ...row.parameters, force: String(e.target.checked) } })} />
          强制覆盖上游声明（可能导致请求失败，不会开通权限）
        </label>
        {reference && (
          <div className="space-y-1 rounded-md border bg-background px-3 py-2">
            <strong className="text-foreground">{reference.source} · 模型规格</strong>
            <p>总上下文 {reference.spec.totalContext ?? '未知'} · 最大输入 {reference.spec.maxInputTokens ?? '未知'} · 最大输出 {reference.spec.parameters.maxOutputTokens ?? '未知'}</p>
            <p>输入 {String(reference.spec.parameters.inputModalities ?? '未知')} · 输出 {String(reference.spec.parameters.outputModalities ?? '未知')} · 推理 {reference.spec.parameters.reasoningLevels?.join('、') ?? (reference.spec.reasoning == null ? '未知' : reference.spec.reasoning ? '支持' : '不支持')}</p>
            <p>速度 {tierLabel(reference.spec.serviceTiers?.length ? reference.spec.serviceTiers : null)} · 公开规格不代表账号已开通，未自动启用加速。</p>
          </div>
        )}
        <Button type="button" variant="outline" size="sm" onClick={() => patch({ metadataModel: '', parameters: {} })}>恢复自动</Button>
      </div>
    </details>
  );
}

function mappingDraftRow(mapping, key) {
  return {
    _key: key,
    metadataModel: mapping?.metadataModel || '',
    parameters: Object.fromEntries(Object.entries(mapping?.metadataOverrides || {}).map(([k, v]) => [k, String(v)])),
    from: mappingClient(mapping),
    to: mappingUpstream(mapping),
    thinking: mapping?.thinking || 'passThrough',
    effort: mapping?.effort || 'auto',
    context: mapping?.context || 'passThrough',
    failoverTimeoutSeconds: mapping?.failoverTimeoutSeconds == null ? '' : String(mapping.failoverTimeoutSeconds),
    // 未来字段(如 capabilities)原样带回,避免就地编辑把它们丢掉。
    _extra: Object.fromEntries(Object.entries(mapping || {}).filter(([field]) => !MAPPING_EDITABLE_FIELDS.includes(field))),
  };
}

function mappingFromDraftRow(row) {
  const timeout = row.failoverTimeoutSeconds === '' ? null : Number(row.failoverTimeoutSeconds);
  return {
    ...row._extra,
    ...(row.metadataModel.trim() ? { metadataModel: row.metadataModel.trim() } : {}),
    ...metadataPatch(row.parameters),
    from: row.from.trim(),
    to: row.to.trim(),
    thinking: row.thinking,
    ...(row.thinking === 'adaptive' && row.effort !== 'auto' ? { effort: row.effort } : {}),
    context: row.context,
    ...(timeout == null ? {} : { failoverTimeoutSeconds: timeout }),
  };
}

// 入口的模型映射表:所有单元格就地编辑,勾选多行批量删除 / 批量改策略,改完一次保存。
// 此前每条映射都要点“编辑”进弹窗、再点“删除”确认;几十个模型一条条点太慢。
function EndpointMappingTable({ endpoint, configDoc, saveConfig, addToast, details }) {
  const baseline = JSON.stringify(endpointMappings(endpoint).map((mapping) => mappingFromDraftRow(mappingDraftRow(mapping, ''))));
  const keyRef = useRef(0);
  const nextKey = () => `m${keyRef.current += 1}`;
  const buildDraft = () => endpointMappings(endpoint).map((mapping) => mappingDraftRow(mapping, nextKey()));
  const [draft, setDraft] = useState(buildDraft);
  const [selected, setSelected] = useState(() => new Set());
  const [query, setQuery] = useState('');
  const [saving, setSaving] = useState(false);
  const focusKeyRef = useRef(null);
  const draftSource = useRef(configDoc);
  const [draftBaseline, setDraftBaseline] = useState(baseline);
  const endpointIDRef = useRef(endpoint?.id);
  const dirty = JSON.stringify(draft.map(mappingFromDraftRow)) !== draftBaseline;
  useUnsavedChanges(dirty, saving);

  // 同一入口收到外部刷新时保留脏草稿；保存以原始 generation 检测冲突。
  useEffect(() => {
    if (endpointIDRef.current !== endpoint?.id || !dirty) {
      endpointIDRef.current = endpoint?.id;
      draftSource.current = configDoc;
      setDraftBaseline(baseline);
      setDraft(buildDraft());
      setSelected(new Set());
    }
  }, [endpoint?.id, baseline, configDoc]); // eslint-disable-line react-hooks/exhaustive-deps

  useEffect(() => {
    if (!focusKeyRef.current) return;
    document.querySelector(`[data-mapping-key="${focusKeyRef.current}"] input[type="text"]`)?.focus();
    focusKeyRef.current = null;
  }, [draft.length]);

  const normalizedQuery = query.trim().toLowerCase();
  const visible = normalizedQuery
    ? draft.filter((row) => `${row.from} ${row.to}`.toLowerCase().includes(normalizedQuery))
    : draft;
  const duplicateKeys = new Set();
  const seen = new Map();
  for (const row of draft) {
    const key = modelKey(row.from);
    if (!key) continue;
    if (seen.has(key)) {
      duplicateKeys.add(row._key);
      duplicateKeys.add(seen.get(key));
    } else {
      seen.set(key, row._key);
    }
  }
  const rowError = (row) => {
    const p = metadataPatch(row.parameters).metadataOverrides || {};
    if ([p.contextWindow, p.maxContextWindow, p.maxOutputTokens].some((n) => n != null && (!Number.isInteger(n) || n <= 0 || n > 2147483647))) return '窗口及输出上限须为正整数';
    if ((row.effort && !validEffort(row.effort)) || p.reasoningLevels?.some((v) => !validEffort(v)) || (p.defaultReasoningLevel && !validEffort(p.defaultReasoningLevel))) return '推理档位须为 1–32 位字母、数字、点、横线或下划线';
    if (p.reasoningLevels && (!p.reasoningLevels.length || p.reasoningLevels.length > 32 || new Set(p.reasoningLevels).size !== p.reasoningLevels.length)) return '推理档位应为 1–32 个不重复的值';
    if (p.contextWindow > p.maxContextWindow) return '上下文不能大于最大上下文';
    if (p.defaultReasoningLevel && p.reasoningLevels && !p.reasoningLevels.includes(p.defaultReasoningLevel)) return '默认档位必须在推理档位内';
    if (!row.from.trim()) return '客户端模型不能为空';
    if (duplicateKeys.has(row._key)) return '与另一行的客户端模型重复';
    if (row.failoverTimeoutSeconds !== '' && !(Number(row.failoverTimeoutSeconds) > 0)) return '首响超时须留空或大于 0';
    return '';
  };
  const invalidCount = draft.filter((row) => rowError(row)).length;

  const update = (key, patch) => setDraft((rows) => rows.map((row) => (row._key === key ? { ...row, ...patch } : row)));
  const remove = (keys) => {
    setDraft((rows) => rows.filter((row) => !keys.has(row._key)));
    setSelected((prev) => {
      const next = new Set(prev);
      for (const key of keys) next.delete(key);
      return next;
    });
  };
  const addRow = () => {
    const key = nextKey();
    focusKeyRef.current = key;
    setDraft((rows) => [...rows, mappingDraftRow({ thinking: 'passThrough', context: 'passThrough' }, key)]);
  };
  const toggle = (key, checked) => setSelected((prev) => {
    const next = new Set(prev);
    if (checked) next.add(key);
    else next.delete(key);
    return next;
  });
  const allVisibleSelected = visible.length > 0 && visible.every((row) => selected.has(row._key));
  const toggleAll = (checked) => setSelected((prev) => {
    const next = new Set(prev);
    for (const row of visible) {
      if (checked) next.add(row._key);
      else next.delete(row._key);
    }
    return next;
  });
  const applyBulk = (patch) => {
    if (!selected.size) return;
    setDraft((rows) => rows.map((row) => (selected.has(row._key) ? { ...row, ...patch } : row)));
  };

  const discard = () => {
    draftSource.current = configDoc;
    setDraftBaseline(baseline);
    setDraft(buildDraft());
    setSelected(new Set());
  };
  const save = async () => {
    if (invalidCount) {
      addToast(`还有 ${invalidCount} 行映射不完整，请先修正`, 'warning');
      return;
    }
    setSaving(true);
    try {
      const mappings = draft.map(mappingFromDraftRow);
      const saved = await saveConfig((latestConfig) => {
        const target = latestConfig.endpoints?.find((item) => item.id === endpoint.id);
        if (!target) throw new Error('入口已不存在，请刷新页面');
        const existingKeys = new Set(endpointMappings(target).map((mapping) => modelKey(mappingClient(mapping))));
        target.modelMappings = mappings;
        delete target.mappings;
        addEndpointModelsToGroups(
          latestConfig,
          endpoint.id,
          mappings.filter((mapping) => !existingKeys.has(modelKey(mappingClient(mapping)))).map(mappingClient),
        );
        return latestConfig;
      }, {}, draftSource.current);
      draftSource.current = saved;
      setDraftBaseline(JSON.stringify(mappings));
      addToast(`已保存 ${mappings.length} 条模型映射`, 'success');
    } catch (error) {
      addToast(`保存映射失败：${error.message}`, 'error');
    } finally {
      setSaving(false);
    }
  };

  return (
    <section className="space-y-3 border-t pt-4" aria-label={`模型映射 · ${endpoint.name}`}>
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-2">
          <strong className="text-sm font-semibold text-foreground">模型映射 · {draft.length}</strong>
          {dirty && (
            <Badge variant="outline" className="border-status-warning/40 bg-status-warning/10 text-[11px] text-status-warning" role="status">
              未保存
            </Badge>
          )}
          {invalidCount > 0 && (
            <Badge variant="outline" className="border-status-critical/40 bg-status-critical/10 text-[11px] text-status-critical" role="status">
              {invalidCount} 行待修正
            </Badge>
          )}
        </div>
        <div className="flex flex-wrap items-center gap-2">
          {(draft.length > 6 || query) && (
            <Input
              className="h-8 w-44 text-xs"
              placeholder="筛选模型"
              aria-label="筛选模型映射"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
            />
          )}
          <Button type="button" variant="outline" size="sm" className="h-8 gap-1 px-2.5 text-xs" onClick={addRow}>
            <Plus className="size-3.5" />
            <span>添加一行</span>
          </Button>
          {dirty && (
            <Button type="button" variant="ghost" size="sm" className="h-8 px-2.5 text-xs" disabled={saving} onClick={discard}>
              放弃改动
            </Button>
          )}
          <Button type="button" size="sm" className="h-8 px-3 text-xs" disabled={!dirty || saving || invalidCount > 0} onClick={save}>
            {saving ? '保存中…' : '保存映射'}
          </Button>
        </div>
      </div>

      {selected.size > 0 && (
        <div
          className="mapping-bulk-bar flex flex-wrap items-center gap-2.5 rounded-2xl border border-primary/30 bg-primary/[0.08] px-3.5 py-2.5 text-xs"
          role="toolbar"
          aria-label="批量操作"
        >
          <span className="font-semibold text-foreground tabular-nums">已选 {selected.size} 行</span>
          <label className="flex items-center gap-1.5 text-muted-foreground">
            <span>Thinking</span>
            <NativeSelect
              size="sm"
              wrapperClassName="w-auto min-w-[112px]"
              value=""
              aria-label="批量设置 Thinking"
              onChange={(e) => { if (e.target.value) applyBulk({ thinking: e.target.value }); }}
            >
              <option value="">批量设置…</option>
              {MAPPING_THINKING_OPTIONS.map(([value, label]) => (
                <option key={value} value={value}>{label}</option>
              ))}
            </NativeSelect>
          </label>
          <label className="flex items-center gap-1.5 text-muted-foreground">
            <span>上下文</span>
            <NativeSelect
              size="sm"
              wrapperClassName="w-auto min-w-[116px]"
              value=""
              aria-label="批量设置上下文"
              onChange={(e) => { if (e.target.value) applyBulk({ context: e.target.value }); }}
            >
              <option value="">批量设置…</option>
              {MAPPING_CONTEXT_OPTIONS.map(([value, label]) => (
                <option key={value} value={value}>{label}</option>
              ))}
            </NativeSelect>
          </label>
          <Button
            type="button"
            variant="ghost"
            size="xs"
            onClick={() => applyBulk({ to: '' })}
            title="上游模型名留空即与客户端同名"
          >
            上游同名
          </Button>
          <Button
            type="button"
            variant="ghost"
            size="xs"
            className="text-destructive hover:bg-destructive/10 hover:text-destructive"
            onClick={() => remove(new Set(selected))}
          >
            <Trash2 className="size-3" />
            <span>删除选中</span>
          </Button>
          <Button type="button" variant="ghost" size="xs" onClick={() => setSelected(new Set())}>
            取消选择
          </Button>
        </div>
      )}

      {draft.length === 0 ? (
        <div className="rounded-2xl border border-dashed border-border/80 bg-muted/15 px-4 py-9 text-center text-xs text-muted-foreground">
          当前入口未配置任何模型映射；所有请求原样使用客户端模型名转发。点击「添加一行」或「从已知模型添加」开始。
        </div>
      ) : (
        <div className="overflow-x-auto rounded-2xl border border-border/80 bg-card shadow-2xs" role="table" aria-label="模型映射列表">
          <div className="min-w-[820px]">
            <div
              className="mapping-grid-head grid grid-cols-[36px_minmax(180px,1.2fr)_minmax(180px,1.2fr)_172px_132px_100px_40px] items-center gap-2 border-b border-border/75 bg-muted/55 px-3.5 py-2.5 text-[11px] font-semibold text-muted-foreground"
              role="row"
            >
              <span className="flex items-center justify-center">
                <Checkbox
                  aria-label="全选当前可见映射"
                  checked={allVisibleSelected}
                  onChange={(e) => toggleAll(e.target.checked)}
                />
              </span>
              <span>客户端模型</span>
              <span>上游模型</span>
              <span>Thinking</span>
              <span>上下文</span>
              <span>首响超时(s)</span>
              <span />
            </div>

            <div className="divide-y divide-border/65">
              {visible.map((row) => {
                const error = rowError(row);
                const detail = details.find((d) => d.endpointID === endpoint.id && d.clientPattern === row.from && d.upstream === (row.to || row.from));
                const levels = metadataPatch(row.parameters).metadataOverrides?.reasoningLevels ?? catalogEfforts(detail);
                return (
                  <div
                    key={row._key}
                    data-mapping-key={row._key}
                    role="row"
                    className={cn(
                      'mapping-grid-row grid grid-cols-[36px_minmax(180px,1.2fr)_minmax(180px,1.2fr)_172px_132px_100px_40px] items-center gap-2 px-3.5 py-2 transition-colors hover:bg-muted/30',
                      selected.has(row._key) && 'is-selected bg-primary/[0.06]',
                      error && 'is-invalid border-l-2 border-l-status-critical bg-status-critical/[0.06]',
                    )}
                    title={error || undefined}
                  >
                    <span className="flex items-center justify-center">
                      <Checkbox
                        aria-label={`选择映射 ${row.from || '(空)'}`}
                        checked={selected.has(row._key)}
                        onChange={(e) => toggle(row._key, e.target.checked)}
                      />
                    </span>
                    <span>
                      <Input
                        type="text"
                        className="h-8 font-mono text-xs"
                        aria-label="客户端模型"
                        placeholder="claude-opus-5 或 gpt-*"
                        value={row.from}
                        onChange={(e) => update(row._key, { from: e.target.value })}
                      />
                    </span>
                    <span>
                      <Input
                        type="text"
                        className="h-8 font-mono text-xs"
                        aria-label="上游模型"
                        placeholder="留空同名"
                        value={row.to}
                        onChange={(e) => update(row._key, { to: e.target.value })}
                      />
                    </span>
                    <span className="flex items-center gap-1">
                      <NativeSelect
                        size="sm"
                        wrapperClassName="flex-1"
                        aria-label="Thinking"
                        value={row.thinking}
                        onChange={(e) => update(row._key, { thinking: e.target.value })}
                      >
                        {MAPPING_THINKING_OPTIONS.map(([value, label]) => (
                          <option key={value} value={value}>{label}</option>
                        ))}
                      </NativeSelect>
                      {row.thinking === 'adaptive' && (
                        <EffortChoice compact label="思考级别" placeholder="自动" levels={levels?.filter((id) => id !== 'auto')} value={row.effort === 'auto' ? '' : row.effort} onChange={(value) => update(row._key, { effort: value || 'auto' })} />
                      )}
                    </span>
                    <span>
                      <NativeSelect
                        size="sm"
                        aria-label="上下文"
                        value={row.context}
                        onChange={(e) => update(row._key, { context: e.target.value })}
                      >
                        {MAPPING_CONTEXT_OPTIONS.map(([value, label]) => (
                          <option key={value} value={value}>{label}</option>
                        ))}
                      </NativeSelect>
                    </span>
                    <span>
                      <Input
                        className="h-8 font-mono text-xs tabular-nums"
                        type="number"
                        min="0.1"
                        step="0.1"
                        aria-label="映射级首响应超时(秒)"
                        placeholder="全局"
                        value={row.failoverTimeoutSeconds}
                        onChange={(e) => update(row._key, { failoverTimeoutSeconds: e.target.value })}
                      />
                    </span>
                    <span className="flex items-center justify-center">
                      <Button
                        type="button"
                        variant="ghost"
                        size="icon-sm"
                        className="size-7 text-muted-foreground hover:text-destructive"
                        title="删除此行"
                        aria-label={`删除映射 ${row.from || '(空)'}`}
                        onClick={() => remove(new Set([row._key]))}
                      >
                        <Trash2 className="size-3.5" />
                      </Button>
                    </span>
                    <CatalogParameters row={row} detail={detail} patch={(values) => update(row._key, values)} />
                  </div>
                );
              })}
              {visible.length === 0 && (
                <div className="px-4 py-8 text-center text-xs text-muted-foreground">
                  没有匹配「{query}」的映射。
                </div>
              )}
            </div>
          </div>
        </div>
      )}

      <p className="text-[11px] text-muted-foreground">
        改动只在点击「保存映射」后写入配置；精确模型名优先于 <code className="rounded bg-muted px-1 py-0.5 font-mono text-[10px]">prefix-*</code> 通配。首响超时留空时使用全局单次响应超时。
      </p>
    </section>
  );
}

function EndpointPricingEditor({ endpoint, config, onSaved }) {
  const { addToast } = useAppControls();
  const [pricing, setPricing] = useState(null);
  const [loading, setLoading] = useState(true);
  const [syncing, setSyncing] = useState(false);
  const [error, setError] = useState(null);

  const loadPricing = async () => {
    setLoading(true);
    setError(null);
    try {
      setPricing(await api.getRuntimePricing());
    } catch (nextError) {
      setError(nextError);
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    void loadPricing();
    // The modal is opened for one stable endpoint; do not refetch on each
    // parent config refresh while the user is editing a price draft.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [endpoint?.id]);

  const savePricing = async (payload) => {
    try {
      const value = await api.updateRuntimePricing(payload);
      setPricing((current) => ({
        ...(current || {}),
        revision: value.revision,
        currency: value.currency,
      }));
      onSaved?.(value);
      await loadPricing();
    } catch (nextError) {
      setError(nextError);
    }
  };

  const syncOfficialPricing = async () => {
    setSyncing(true);
    setError(null);
    try {
      const result = await api.syncRuntimePricing();
      await loadPricing();
      addToast?.(
        result?.changed
          ? `已同步并重算 ${result.modelCount || 0} 个官方模型最新标价`
          : `官方价格已是最新（共 ${result?.modelCount || 0} 个模型）`,
        'success',
      );
    } catch (nextError) {
      setError(nextError);
      await loadPricing();
    } finally {
      setSyncing(false);
    }
  };

  return (
    <PricingPanel
      pricing={pricing}
      config={config}
      endpointID={endpoint?.id || ''}
      loading={loading}
      syncingOfficial={syncing}
      error={error}
      onRetry={loadPricing}
      onSave={savePricing}
      onSyncOfficial={syncOfficialPricing}
    />
  );
}

export function PrimaryProvidersPage() {
  const { config, configDoc, secretStatus, saveConfig, openModal, addToast, canLeavePage } = useAppControls();
  const [selectedEndpointID, setSelectedEndpointID] = useState(null);
  const [fetchingModelEndpointIDs, setFetchingModelEndpointIDs] = useState(() => new Set());
  const [reorderingEndpointID, setReorderingEndpointID] = useState(null);
  const [stickyTTLDraft, setStickyTTLDraft] = useState('');
  const [savingStickyTTL, setSavingStickyTTL] = useState(false);
  const modelCatalog = config?.modelCatalog || {};
  const [catalogRefreshing, setCatalogRefreshing] = useState(false);
  const [catalogDetails, setCatalogDetails] = useState([]);
  useEffect(() => {
    const controller = new AbortController();
    if (!catalogRefreshing) api.getModelCatalogStatus({ signal: controller.signal }).then((status) => {
      if (!controller.signal.aborted) setCatalogDetails(status?.modelDetails || []);
    }).catch(() => { if (!controller.signal.aborted) setCatalogDetails([]); });
    return () => controller.abort();
  }, [configDoc, catalogRefreshing]);
  const activeDetails = catalogDetails.filter((d) => !['未启用', '通配映射'].includes(d.status));
  const [catalogIntervalDraft, setCatalogIntervalDraft] = useState(String(modelCatalog.refreshIntervalMinutes ?? 180));

  useEffect(() => {
    setCatalogIntervalDraft(String(modelCatalog.refreshIntervalMinutes ?? 180));
  }, [modelCatalog.refreshIntervalMinutes]);

  const updateModelCatalog = async (patch) => {
    try {
      await saveConfig((latestConfig) => ({
        ...latestConfig,
        modelCatalog: {
          autoRefresh: true,
          refreshOnStartup: true,
          refreshIntervalMinutes: 180,
          remoteMetadataEnabled: true,
          ...(latestConfig.modelCatalog || {}),
          ...patch,
        },
      }));
      addToast('模型目录设置已保存', 'success');
    } catch (error) {
      addToast(`保存模型目录设置失败：${error.message}`, 'error');
    }
  };

  const refreshModelCatalog = async () => {
    setCatalogRefreshing(true);
    try {
      await api.refreshModelCatalog();
      addToast('模型目录刷新已完成', 'success');
    } catch (error) {
      addToast(`模型目录刷新失败：${error.message}`, 'error');
    } finally {
      setCatalogRefreshing(false);
    }
  };

  const stickyTTLEffective = Number.isFinite(Number(config?.sessionStickyTtlHours))
    ? Number(config.sessionStickyTtlHours)
    : 72;
  useEffect(() => {
    setStickyTTLDraft(stickyTTLEffective === 0 ? '0' : String(stickyTTLEffective));
  }, [stickyTTLEffective]);

  // 会话粘性时长(小时):默认 72,0 = 永不过期(仍受条目上限约束)。
  const commitStickyTTL = async () => {
    const raw = String(stickyTTLDraft ?? '').trim();
    const value = raw === '' ? 72 : Number(raw);
    if (!Number.isFinite(value) || value < 0) {
      addToast('会话粘性时长必须是 ≥ 0 的小时数（0 表示永不过期）', 'warning');
      setStickyTTLDraft(String(stickyTTLEffective));
      return;
    }
    const next = value === Math.trunc(value) ? Math.trunc(value) : value;
    if (next === stickyTTLEffective) {
      setStickyTTLDraft(String(next));
      return;
    }
    setSavingStickyTTL(true);
    try {
      await saveConfig((latestConfig) => {
        latestConfig.sessionStickyTtlHours = next;
        return latestConfig;
      });
      setStickyTTLDraft(String(next));
      addToast(next > 0 ? `会话粘性时长已设为 ${next}h` : '会话粘性时长已设为永不过期', 'success');
    } catch (error) {
      addToast(`保存会话粘性时长失败：${error.message}`, 'error');
      setStickyTTLDraft(String(stickyTTLEffective));
    } finally {
      setSavingStickyTTL(false);
    }
  };

  const [providerDragState, setProviderDragState] = useState({
    sourceID: null,
    targetID: null,
    position: null,
  });
  const reorderTimerRef = useRef(null);
  const providerDragPreviewRef = useRef(null);
  const modelFetchAbortControllersRef = useRef(new Map());

  const clearProviderDrag = () => {
    setProviderDragState({ sourceID: null, targetID: null, position: null });
    if (providerDragPreviewRef.current?.parentNode) {
      providerDragPreviewRef.current.parentNode.removeChild(providerDragPreviewRef.current);
    }
    providerDragPreviewRef.current = null;
  };

  useEffect(() => () => {
    if (reorderTimerRef.current) window.clearTimeout(reorderTimerRef.current);
    for (const controller of modelFetchAbortControllersRef.current.values()) controller.abort();
    modelFetchAbortControllersRef.current.clear();
    if (providerDragPreviewRef.current?.parentNode) {
      providerDragPreviewRef.current.parentNode.removeChild(providerDragPreviewRef.current);
    }
  }, []);

  const endpoints = config?.endpoints || [];
  const retry = config?.retry || {};
  const selectedEndpoint = endpoints.find((e) => e.id === selectedEndpointID) || endpoints[0];
  const selectEndpoint = (id) => {
    if (id === selectedEndpoint?.id || canLeavePage()) setSelectedEndpointID(id);
  };
  const enabledEndpointCount = endpoints.filter((endpoint) => endpoint.enabled !== false).length;
  const mappedModelCount = endpoints.reduce((total, endpoint) => total + endpointMappings(endpoint).length, 0);
  const catalogModelCount = new Set(
    endpoints.flatMap((endpoint) => catalogModels(endpoint).map((model) => modelKey(model))),
  ).size;

  const setModelFetchState = (endpointID, fetching) => {
    setFetchingModelEndpointIDs((previous) => {
      const next = new Set(previous);
      if (fetching) next.add(endpointID);
      else next.delete(endpointID);
      return next;
    });
  };

  const cancelModelFetch = (endpointID) => {
    modelFetchAbortControllersRef.current.get(endpointID)?.abort();
  };

  const handleFetchModels = async (endpoint) => {
    if (!endpoint?.id || fetchingModelEndpointIDs.has(endpoint.id)
      || modelFetchAbortControllersRef.current.has(endpoint.id)) return;
    const controller = new AbortController();
    modelFetchAbortControllersRef.current.set(endpoint.id, controller);
    setModelFetchState(endpoint.id, true);
    try {
      const result = await api.fetchProviderModels(endpoint.id, { signal: controller.signal });
      const models = uniqueCatalogModels(result?.models);
      await saveConfig((latestConfig) => {
        const target = latestConfig.endpoints?.find((item) => item.id === endpoint.id);
        if (!target) throw new Error('入口已不存在，请刷新页面');
        const stamp = result?.updatedAt || new Date().toISOString();
        target.catalog = {
          ...(target.catalog || {}),
          models,
          source: result?.source || 'api',
          status: '已获取',
          error: '',
          attemptedAt: stamp,
          updatedAt: stamp,
        };
        return latestConfig;
      });
      addToast(`已获取 ${models.length} 个模型`, 'success');
    } catch (err) {
      if (err?.name === 'AbortError') return;
      const message = String(err?.message || err || '获取模型失败').slice(0, 300);
      try {
        await saveConfig((latestConfig) => {
          const target = latestConfig.endpoints?.find((item) => item.id === endpoint.id);
          if (!target) return latestConfig;
          target.catalog = {
            ...(target.catalog || {}),
            status: '获取失败',
            error: message,
            attemptedAt: new Date().toISOString(),
          };
          return latestConfig;
        });
      } catch {
        // 保留原始抓取错误；目录状态保存失败不应覆盖它。
      }
      addToast(`获取模型失败: ${message}`, 'error');
    } finally {
      modelFetchAbortControllersRef.current.delete(endpoint.id);
      setModelFetchState(endpoint.id, false);
    }
  };

  const openCatalogMappingEditor = (endpoint = selectedEndpoint) => {
    if (!endpoint) return;
    const mapped = new Set(endpointMappings(endpoint).map((mapping) => modelKey(mappingClient(mapping))));
    const unmapped = catalogModels(endpoint).filter((model, index, all) => {
      const key = modelKey(model);
      return key && !mapped.has(key) && all.findIndex((candidate) => modelKey(candidate) === key) === index;
    });
    if (!unmapped.length) {
      addToast('没有尚未映射的目录模型，请先获取模型或检查现有映射', 'info');
      return;
    }
    let selectedModels = [...unmapped];
    openModal({
      title: `从已知模型添加映射 · ${endpoint.name}`,
      maxWidth: '720px',
      content: (
        <CatalogModelPicker models={unmapped} onChange={(models) => { selectedModels = models; }} />
      ),
      actions: [
        { label: '取消', kind: 'ghost' },
        {
          label: '添加选中映射',
          kind: 'primary',
          onClick: async () => {
            if (!selectedModels.length) {
              addToast('至少选择一个模型', 'warning');
              return true;
            }
            const nextConfig = clone(config);
            const target = nextConfig.endpoints?.find((item) => item.id === endpoint.id);
            if (!target) {
              addToast('入口已不存在，请刷新页面', 'error');
              return true;
            }
            const existingMappings = endpointMappings(target);
            const existing = new Set(existingMappings.map((mapping) => modelKey(mappingClient(mapping))));
            target.modelMappings = [...existingMappings];
            for (const raw of selectedModels) {
              const client = readableCatalogModel(raw);
              const upstream = readableCatalogModel(raw);
              const key = modelKey(client);
              if (!client || existing.has(key)) continue;
              target.modelMappings.push({
                from: client,
                to: upstream,
                thinking: 'passThrough',
                context: defaultCatalogContext(client),
              });
              existing.add(key);
            }
            addEndpointModelsToGroups(
              nextConfig,
              endpoint.id,
              target.modelMappings.slice(existingMappings.length).map(mappingClient),
            );
            await saveConfig(nextConfig, {}, configDoc);
            addToast(`已添加 ${target.modelMappings.length - existingMappings.length} 条模型映射`, 'success');
            return false;
          },
        },
      ],
    });
  };

  // Toggle Endpoint Enable/Disable
  const handleToggleEndpoint = async (endpointId, enabled) => {
    try {
      const nextConfig = clone(config);
      const targetEp = nextConfig.endpoints.find((e) => e.id === endpointId);
      if (targetEp) {
        targetEp.enabled = enabled;
        await saveConfig(nextConfig, {}, configDoc);
        addToast(`入口「${targetEp.name}」已${enabled ? '启用' : '停用'}`, 'success');
      }
    } catch (err) {
      addToast(`操作失败: ${err.message}`, 'error');
    }
  };

  // Move Endpoint Up / Down
  const handleMoveEndpoint = async (index, direction) => {
    const newIndex = index + direction;
    if (newIndex < 0 || newIndex >= endpoints.length) return;
    try {
      const nextConfig = clone(config);
      const [moved] = nextConfig.endpoints.splice(index, 1);
      nextConfig.endpoints.splice(newIndex, 0, moved);
      await saveConfig(nextConfig, {}, configDoc);
      addToast('同优先级入口顺序已调整', 'success');
    } catch (err) {
      addToast(`调整失败: ${err.message}`, 'error');
    }
  };

  const handleReorderEndpoint = async (draggedID, targetID, placeAfter) => {
    if (reorderingEndpointID || draggedID === targetID) return;
    const orderedIDs = endpoints.map((endpoint) => endpoint.id);
    const sourceIndex = orderedIDs.indexOf(draggedID);
    const targetIndex = orderedIDs.indexOf(targetID);
    if (sourceIndex < 0 || targetIndex < 0) return;

    let insertionIndex = targetIndex + (placeAfter ? 1 : 0);
    if (sourceIndex < insertionIndex) insertionIndex -= 1;
    if (insertionIndex === sourceIndex) return;

    // Defer the write until the browser drag session has fully closed. This
    // keeps the visible table stable and avoids racing a row-selection update.
    setReorderingEndpointID(draggedID);
    if (reorderTimerRef.current) window.clearTimeout(reorderTimerRef.current);
    reorderTimerRef.current = window.setTimeout(async () => {
      reorderTimerRef.current = null;
      try {
        const nextConfig = clone(config);
        const [moved] = nextConfig.endpoints.splice(sourceIndex, 1);
        nextConfig.endpoints.splice(insertionIndex, 0, moved);
        await saveConfig(nextConfig, {}, configDoc);
        addToast('入口顺序已保存', 'success');
      } catch (err) {
        addToast(`入口顺序保存失败: ${err.message}`, 'error');
      } finally {
        setReorderingEndpointID(null);
      }
    }, 120);
  };

  const providerRowProps = (row) => {
    const isDragSource = providerDragState.sourceID === row.id;
    const isDropTarget = providerDragState.targetID === row.id && !isDragSource;
    const disabled = Boolean(reorderingEndpointID);
    const dropClass = isDropTarget && providerDragState.position
      ? ` provider-drop-${providerDragState.position}`
      : '';

    return {
      draggable: !disabled,
      className: `provider-draggable-row${isDragSource ? ' provider-row-dragging' : ''}${dropClass}${disabled ? ' provider-row-reordering' : ''}`,
      'aria-grabbed': isDragSource || undefined,
      title: disabled ? '正在保存入口顺序…' : `拖动入口「${row.name || row.id}」调整顺序`,
      onDragStart: (event) => {
        if (disabled) {
          event.preventDefault();
          return;
        }
        // Keep switches, buttons, links and fields as native controls. The
        // row remains draggable from its blank/read-only areas and from the
        // visible grip in the name cell.
        if (event.target.closest?.(PROVIDER_DRAG_INTERACTIVE_SELECTOR)) {
          event.preventDefault();
          return;
        }
        event.dataTransfer.effectAllowed = 'move';
        event.dataTransfer.setData('text/plain', row.id);
        const preview = createProviderDragImage(event.currentTarget);
        if (preview) {
          const bounds = event.currentTarget.getBoundingClientRect();
          const offsetX = Math.max(8, Math.min(bounds.width - 8, event.clientX - bounds.left));
          const offsetY = Math.max(8, Math.min(bounds.height - 8, event.clientY - bounds.top));
          event.dataTransfer.setDragImage(preview, offsetX, offsetY);
          providerDragPreviewRef.current = preview;
        }
        setProviderDragState({ sourceID: row.id, targetID: null, position: null });
      },
      onDragOver: (event) => {
        if (disabled || !providerDragState.sourceID) return;
        event.preventDefault();
        event.stopPropagation();
        if (providerDragState.sourceID === row.id) {
          setProviderDragState((current) => ({ ...current, targetID: null, position: null }));
          return;
        }
        event.dataTransfer.dropEffect = 'move';
        const position = providerDropPosition(event);
        setProviderDragState((current) => (
          current.targetID === row.id && current.position === position
            ? current
            : { ...current, targetID: row.id, position }
        ));
      },
      onDragLeave: (event) => {
        if (providerDragState.targetID !== row.id) return;
        const bounds = event.currentTarget.getBoundingClientRect();
        const inside = event.clientX >= bounds.left && event.clientX <= bounds.right
          && event.clientY >= bounds.top && event.clientY <= bounds.bottom;
        if (!inside) {
          setProviderDragState((current) => (
            current.targetID === row.id ? { ...current, targetID: null, position: null } : current
          ));
        }
      },
      onDrop: (event) => {
        if (disabled) return;
        event.preventDefault();
        event.stopPropagation();
        const draggedID = providerDragState.sourceID || event.dataTransfer.getData('text/plain');
        const position = providerDropPosition(event);
        clearProviderDrag();
        if (draggedID && draggedID !== row.id) {
          handleReorderEndpoint(draggedID, row.id, position === 'after');
        }
      },
      onDragEnd: clearProviderDrag,
    };
  };

  // Delete Endpoint
  const handleDeleteEndpoint = async (endpoint) => {
    if (!confirm(`确定删除上游入口「${endpoint.name}」及其映射规则吗？`)) return;
    try {
      const nextConfig = clone(config);
      nextConfig.endpoints = nextConfig.endpoints.filter((e) => e.id !== endpoint.id);
      await saveConfig(nextConfig, {}, configDoc);
      addToast('入口已删除', 'success');
    } catch (err) {
      addToast(`删除失败: ${err.message}`, 'error');
    }
  };

  // Open Global Retry Policy Editor Modal
  const openRetryEditor = () => {
    let responseTimeout = retry.responseTimeoutSeconds ?? '';
    let streamIdleTimeout = retry.streamIdleTimeoutSeconds ?? '';
    let stickyRetries = retry.sessionStickyRetries ?? 2;
    let maxRounds = retry.maxDeferredRounds ?? retry.crossRoundRetries ?? 0;
    let maxDuration = retry.maxRetryDurationSeconds ?? 0;
    let maxStreamErrorRetries = retry.maxStreamErrorRetries ?? 0;
    let failoverOnStreamError = retry.failoverOnStreamError ?? false;
    let max500Retries = retry.max500Retries ?? 0;
    let failoverOn500 = retry.failoverOn500 ?? true;
    let retryDelaySeconds = retry.retryDelaySeconds ?? '';
    let passThroughRetryDelay = retry.passThroughRetryDelay ?? true;
    let retryRateLimitUntilAvailable = retry.retryRateLimitUntilAvailable ?? false;

    openModal({
      title: '编辑全局转发与重试策略',
      maxWidth: '680px',
      content: (
        <div className="space-y-4">
          <p className="text-xs leading-relaxed text-muted-foreground">
            这些参数作用于所有 Provider 入口；可分别控制超时、HTTP 500 和流内错误处理、错误重试轮数，以及是否向客户端透传 retry_delay。
          </p>

          <div className="grid gap-3 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label htmlFor="provider-response-timeout" className="text-xs font-medium text-muted-foreground">
                单次上游首响应截止（秒）
              </Label>
              <Input
                id="provider-response-timeout"
                type="number"
                min="0.1"
                step="0.1"
                className="h-9 font-mono text-xs tabular-nums"
                defaultValue={responseTimeout}
                placeholder="留空由客户端决定"
                onChange={(e) => { responseTimeout = e.target.value ? Number(e.target.value) : null; }}
              />
              <span className="block text-[11px] text-muted-foreground">
                每次上游尝试从连接、TLS 握手到响应头的等待上限；超时后按重试策略继续，不是客户端请求总时限。
              </span>
            </div>

            <div className="space-y-1.5">
              <Label htmlFor="provider-stream-timeout" className="text-xs font-medium text-muted-foreground">
                流式空闲截止（秒）
              </Label>
              <Input
                id="provider-stream-timeout"
                type="number"
                min="0.1"
                step="0.1"
                className="h-9 font-mono text-xs tabular-nums"
                defaultValue={streamIdleTimeout}
                placeholder="留空允许无限空闲"
                onChange={(e) => { streamIdleTimeout = e.target.value ? Number(e.target.value) : null; }}
              />
              <span className="block text-[11px] text-muted-foreground">首响应后两次流式 chunk 间的最长间隔。</span>
            </div>
          </div>

          <div className="border-t pt-3 text-xs font-semibold text-foreground">HTTP 500 处理</div>

          <div className="grid gap-3 sm:grid-cols-2">
            <div className="space-y-1.5">
              <span className="block text-xs font-medium text-muted-foreground">500 失败后切换入口</span>
              <LocalToggle
                initial={failoverOn500}
                label={(checked) => (checked ? '已开启' : '已关闭')}
                title="控制 HTTP 500 重试耗尽后是否切换到下一个入口"
                ariaLabel="HTTP 500 失败后切换入口"
                onChange={(value) => { failoverOn500 = value; }}
              />
              <span className="block text-[11px] text-muted-foreground">
                开启：重试耗尽后继续下一个入口；关闭：在当前入口直接返回 500。
              </span>
            </div>

            <div className="space-y-1.5">
              <Label htmlFor="provider-500-retries" className="text-xs font-medium text-muted-foreground">
                入口内 500 重试
              </Label>
              <Input
                id="provider-500-retries"
                type="number"
                min="0"
                step="1"
                className="h-9 font-mono text-xs tabular-nums"
                defaultValue={max500Retries}
                onChange={(e) => { max500Retries = Number(e.target.value); }}
              />
              <span className="block text-[11px] text-muted-foreground">
                仅针对同一入口连续收到的 HTTP 500；0 表示不额外重试。
              </span>
            </div>

            <RetryDelayControls
              initialSeconds={retryDelaySeconds}
              initialEnabled={passThroughRetryDelay}
              onChange={({ seconds, enabled }) => {
                retryDelaySeconds = seconds;
                passThroughRetryDelay = enabled;
              }}
            />
          </div>

          <div className="border-t pt-3 text-xs font-semibold text-foreground">HTTP 200 流内错误处理</div>
          <div className="grid gap-3 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label htmlFor="stream-error-retries" className="text-xs font-medium text-muted-foreground">
                入口内流错误重试
              </Label>
              <Input
                id="stream-error-retries"
                type="number"
                min="0"
                step="1"
                className="h-9 font-mono text-xs tabular-nums"
                defaultValue={maxStreamErrorRetries}
                onChange={(e) => { maxStreamErrorRetries = Number(e.target.value); }}
              />
              <span className="block text-[11px] text-muted-foreground">
                仅在 Responses 流出现首个业务输出前缓冲并按此次数重试暂时性错误（默认前奏保护）；可在「安全 → 全客户端请求策略」中切换为完整缓冲以支持中途断流恢复。达到缓冲额度后恢复透传；0 表示关闭。
              </span>
            </div>
            <div className="space-y-1.5">
              <span className="block text-xs font-medium text-muted-foreground">流错误后切换入口</span>
              <LocalToggle
                initial={failoverOnStreamError}
                label={(checked) => (checked ? '已开启' : '已关闭')}
                title="控制流内暂时性错误重试耗尽后是否切换到下一个入口"
                ariaLabel="流内暂时性错误重试耗尽后切换入口"
                onChange={(value) => { failoverOnStreamError = value; }}
              />
              <span className="block text-[11px] text-muted-foreground">
                开启：重试耗尽后尝试下一个入口。已输出正文、推理或工具调用时不重试或切换。
              </span>
            </div>
          </div>

          <div className="grid gap-3 border-t pt-3 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label htmlFor="provider-sticky-retries" className="text-xs font-medium text-muted-foreground">
                粘性入口额外重试
              </Label>
              <Input
                id="provider-sticky-retries"
                type="number"
                min="0"
                step="1"
                className="h-9 font-mono text-xs tabular-nums"
                defaultValue={stickyRetries}
                onChange={(e) => { stickyRetries = Number(e.target.value); }}
              />
              <span className="block text-[11px] text-muted-foreground">
                设置 2 = 非 500 可重试故障后额外重试 2 次；全部遇到可重试故障才切换其它组，成功后立即改绑。
              </span>
            </div>

            <div className="space-y-1.5">
              <Label htmlFor="provider-retry-rounds" className="text-xs font-medium text-muted-foreground">
                故障重试最大轮数
              </Label>
              <Input
                id="provider-retry-rounds"
                type="number"
                min="0"
                step="1"
                className="h-9 font-mono text-xs tabular-nums"
                defaultValue={maxRounds}
                onChange={(e) => { maxRounds = Number(e.target.value); }}
              />
              <span className="block text-[11px] text-muted-foreground">0 表示不限制轮数。</span>
            </div>

            <div className="space-y-1.5">
              <Label htmlFor="provider-retry-time" className="text-xs font-medium text-muted-foreground">
                跨轮最长时长（秒）
              </Label>
              <Input
                id="provider-retry-time"
                type="number"
                min="0"
                step="0.1"
                className="h-9 font-mono text-xs tabular-nums"
                defaultValue={maxDuration}
                placeholder="0 表示不限总时长"
                onChange={(e) => { maxDuration = Number(e.target.value); }}
              />
              <span className="block text-[11px] text-muted-foreground">超时后停止重试并返回最后错误。</span>
            </div>

            <div className="space-y-1.5 sm:col-span-2">
              <span className="block text-xs font-medium text-muted-foreground">429/503 限流持续重试</span>
              <LocalToggle
                initial={retryRateLimitUntilAvailable}
                label={(checked) => (checked ? '已开启' : '已关闭')}
                title="开启后整轮失败全部为 429/503 时持续指数退避重试，不把 429/503 透传给客户端"
                ariaLabel="429/503 限流持续重试"
                onChange={(value) => { retryRateLimitUntilAvailable = value; }}
              />
              <span className="block text-[11px] text-muted-foreground">
                开启后整轮失败全部为 429/503 时持续指数退避重试且不透传，忽略故障重试最大轮数、跨轮最长时长和总尝试上限，直到上游恢复、客户端断开或达到请求策略的响应等待截止；同轮已 429 的入口不再被粘性重试立即重复命中。上游给出超过 5 分钟的 Retry-After 仍快速失败。
              </span>
            </div>
          </div>
        </div>
      ),
      actions: [
        { label: '取消', kind: 'ghost' },
        {
          label: '保存重试策略',
          kind: 'primary',
          onClick: async () => {
            const responseTimeoutNumber = responseTimeout == null || responseTimeout === '' ? null : Number(responseTimeout);
            const streamIdleTimeoutNumber = streamIdleTimeout == null || streamIdleTimeout === '' ? null : Number(streamIdleTimeout);
            const stickyRetriesNumber = Number(stickyRetries);
            const maxRoundsNumber = Number(maxRounds);
            const maxDurationNumber = Number(maxDuration);
            const maxStreamErrorRetriesNumber = Number(maxStreamErrorRetries);
            const max500RetriesNumber = Number(max500Retries);
            const retryDelaySecondsNumber = retryDelaySeconds == null || retryDelaySeconds === '' ? null : Number(retryDelaySeconds);
            if (
              (responseTimeoutNumber != null && (!Number.isFinite(responseTimeoutNumber) || responseTimeoutNumber <= 0))
              || (streamIdleTimeoutNumber != null && (!Number.isFinite(streamIdleTimeoutNumber) || streamIdleTimeoutNumber <= 0))
            ) {
              addToast('首响应截止和流式空闲截止必须留空或填写大于 0 的数字', 'warning');
              return true;
            }
            if (
              !Number.isSafeInteger(maxStreamErrorRetriesNumber) || maxStreamErrorRetriesNumber < 0
              || !Number.isInteger(max500RetriesNumber) || max500RetriesNumber < 0
              || (retryDelaySecondsNumber != null && (!Number.isFinite(retryDelaySecondsNumber) || retryDelaySecondsNumber <= 0))
              || !Number.isInteger(stickyRetriesNumber) || stickyRetriesNumber < 0
              || !Number.isInteger(maxRoundsNumber) || maxRoundsNumber < 0
              || !Number.isFinite(maxDurationNumber) || maxDurationNumber < 0
            ) {
              addToast('入口内 500／流错误重试、故障轮数和粘性重试必须是非负整数；retry_delay 秒数和超时必须大于 0', 'warning');
              return true;
            }
            const nextConfig = clone(config);
            nextConfig.retry = {
              ...(config.retry || {}),
              responseTimeoutSeconds: responseTimeoutNumber,
              streamIdleTimeoutSeconds: streamIdleTimeoutNumber,
              maxStreamErrorRetries: maxStreamErrorRetriesNumber,
              failoverOnStreamError,
              max500Retries: max500RetriesNumber,
              failoverOn500,
              retryDelaySeconds: retryDelaySecondsNumber,
              passThroughRetryDelay,
              retryRateLimitUntilAvailable,
              sessionStickyRetries: stickyRetriesNumber,
              maxDeferredRounds: maxRoundsNumber,
              maxRetryDurationSeconds: maxDurationNumber,
            };
            await saveConfig(nextConfig, {}, configDoc);
            return false;
          },
        },
      ],
    });
  };

  const openPricingEditor = (endpoint) => {
    if (!endpoint?.id) return;
    openModal({
      title: `成本价格 · ${endpoint.name || endpoint.id}`,
      maxWidth: '1120px',
      content: (
        <EndpointPricingEditor
          endpoint={endpoint}
          config={config}
          onSaved={(value) => addToast(`价格表已替换（${value?.priceCount ?? 0} 条）`, 'success')}
        />
      ),
      actions: [{ label: '关闭', kind: 'ghost' }],
    });
  };

  // Open Edit Endpoint Modal with Advanced Settings & Mappings
  const openEndpointEditor = async (endpoint = null) => {
    const isNew = !endpoint;
    let endpointID = endpoint?.id || '';
    let name = endpoint?.name || '';
    let baseURL = endpoint?.baseURL || '';
    let proxyURL = endpoint?.proxyURL || '';
    let customHeadersText = formatCustomHeadersText(endpoint?.customHeaders);
    let resolveIP = endpoint?.resolveIP || '';
    let protocol = normalizeEndpointProtocol(endpoint?.protocol, 'auto');
    let userAgent = {
      anthropic: { mode: endpoint?.userAgent?.anthropic?.mode || 'auto', value: endpoint?.userAgent?.anthropic?.value || '' },
      openai: { mode: endpoint?.userAgent?.openai?.mode || 'auto', value: endpoint?.userAgent?.openai?.value || '' },
      gemini: { mode: endpoint?.userAgent?.gemini?.mode || 'auto', value: endpoint?.userAgent?.gemini?.value || '' },
    };
    let apiKey = '';
    let priority = endpoint?.priority ?? 0;
    let enabled = endpoint?.enabled !== false;
    // 新入口默认开启；编辑已有入口时严格保留其显式配置（缺省旧配置仍为关闭）。
    let keepAlive = isNew ? true : endpoint?.keepAlive === true;
    let livePassthrough = Array.isArray(endpoint?.capabilities) && endpoint.capabilities.includes('live');
    let stickyGroup = endpoint?.stickyGroup || '';
    const modelMappings = clone(endpointMappings(endpoint));
    let apiKeyTouched = false;

    const existingSecretStatus = secretStatus?.endpoints?.[endpoint?.id];
    let fetchedKey = '';
    if (!isNew && endpoint?.id) {
      try {
        const res = await api.getEndpointSecret(endpoint.id);
        if (res?.apiKey) fetchedKey = res.apiKey;
      } catch {
        // ignore
      }
    }

    openModal({
      title: isNew ? '添加 Provider 入口' : `编辑入口 · ${endpoint.name}`,
      maxWidth: '680px',
      content: (
        <div className="space-y-4">
          {isNew && (
            <p className="rounded-lg border bg-muted/30 px-3 py-2 text-xs text-muted-foreground">
              新入口仅加入入口库；请到模型组手动添加入口并选择承接范围。
            </p>
          )}
          <div className="grid gap-3 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label htmlFor="provider-id" className="text-xs font-medium text-muted-foreground">
                入口 ID {isNew ? '' : '(只读)'}
              </Label>
              {isNew ? (
                <Input
                  id="provider-id"
                  type="text"
                  className="h-9 font-mono text-xs"
                  defaultValue=""
                  placeholder="留空则自动生成"
                  onChange={(e) => { endpointID = e.target.value; }}
                />
              ) : (
                <Input
                  id="provider-id"
                  type="text"
                  className="h-9 bg-muted/40 font-mono text-xs"
                  value={endpointID}
                  readOnly
                  aria-readonly="true"
                />
              )}
              <span className="block text-[11px] text-muted-foreground">
                只允许字母、数字、点、下划线和连字符；保存后不可修改。
              </span>
            </div>

            <div className="space-y-1.5">
              <span className="block text-xs font-medium text-muted-foreground">入口状态</span>
              <LocalToggle
                initial={enabled}
                onChange={(value) => { enabled = value; }}
                label={(value) => (value ? '已启用' : '已停用')}
                title="切换入口是否参与调度"
                ariaLabel="切换入口是否参与调度"
              />
            </div>
          </div>

          <div className="space-y-1.5">
            <Label htmlFor="provider-name" className="text-xs font-medium text-muted-foreground">
              入口名称 *
            </Label>
            <Input
              id="provider-name"
              type="text"
              className="h-9 text-xs"
              defaultValue={name}
              placeholder="如：Anthropic 官方直连"
              onChange={(e) => { name = e.target.value; }}
            />
          </div>

          <div className="space-y-1.5">
            <Label htmlFor="provider-api-url" className="text-xs font-medium text-muted-foreground">
              API 地址 *
            </Label>
            <Input
              id="provider-api-url"
              type="text"
              className="h-9 font-mono text-xs"
              defaultValue={baseURL}
              placeholder="https://api.anthropic.com"
              onChange={(e) => { baseURL = e.target.value; }}
            />
          </div>

          <div className="space-y-1.5">
            <Label htmlFor="provider-resolve-ip" className="text-xs font-medium text-muted-foreground">
              指定解析 IP
            </Label>
            <Input
              id="provider-resolve-ip"
              type="text"
              className="h-9 font-mono text-xs"
              defaultValue={resolveIP}
              placeholder="留空使用系统 DNS，如 203.0.113.10 或 2001:db8::10"
              onChange={(e) => { resolveIP = e.target.value; }}
            />
            <span className="block text-[11px] text-muted-foreground">
              连接固定地址，Host、HTTPS SNI、证书校验和 WebSocket 握手仍使用 API 地址中的域名。
            </span>
          </div>

          <div className="space-y-1.5">
            <Label htmlFor="provider-proxy-url" className="text-xs font-medium text-muted-foreground">
              出站代理 URL
            </Label>
            <Input
              id="provider-proxy-url"
              type="text"
              className="h-9 font-mono text-xs"
              defaultValue={proxyURL}
              placeholder="留空直连，支持 http://、https://、socks5://、socks5h://"
              onChange={(e) => { proxyURL = e.target.value; }}
            />
            <span className="block text-[11px] text-muted-foreground">
              用于该入口 HTTP/SSE、WebSocket 与模型目录探测流量；已保存凭据以 *** 脱敏展示，不修改即保留原凭据。
            </span>
          </div>

          <div className="space-y-1.5">
            <Label htmlFor="provider-custom-headers" className="text-xs font-medium text-muted-foreground">
              自定义请求头
            </Label>
            <Textarea
              id="provider-custom-headers"
              rows={3}
              className="font-mono text-xs"
              defaultValue={customHeadersText}
              placeholder={'每行一条，如 X-Org-Id: team-a；留空不额外注入'}
              onChange={(e) => { customHeadersText = e.target.value; }}
            />
            <span className="block text-[11px] text-muted-foreground">
              按 Key: Value 每行填写一条，禁止覆盖 Host、Authorization、x-api-key、Content-Type 等传输或鉴权头；保留 __SUMPTER_REDACTED__ 占位符即保持原值。
            </span>
          </div>

          <div className="space-y-1.5">
            <Label htmlFor="provider-api-key" className="text-xs font-medium text-muted-foreground">
              API Key 密钥
            </Label>
            <Input
              id="provider-api-key"
              type="password"
              className="h-9 font-mono text-xs"
              defaultValue={fetchedKey}
              placeholder={existingSecretStatus?.configured ? `已保存 (尾号 ${existingSecretStatus.last4}) · 输入以替换` : '输入上游 API Key'}
              onChange={(e) => { apiKey = e.target.value; apiKeyTouched = true; }}
            />
            <span className="block text-[11px] text-muted-foreground">编辑时清空再保存，会移除该入口已保存的 Key。</span>
          </div>

          <div className="space-y-1.5">
            <Label htmlFor="provider-protocol" className="text-xs font-medium text-muted-foreground">
              入口协议
            </Label>
            <NativeSelect
              id="provider-protocol"
              defaultValue={protocol}
              onChange={(e) => { protocol = normalizeEndpointProtocol(e.target.value, 'auto'); }}
            >
              {ENDPOINT_PROTOCOL_MODES.map((option) => (
                <option key={option.value} value={option.value}>{option.label}</option>
              ))}
            </NativeSelect>
            <span className="block text-[11px] text-muted-foreground">
              自动（四协议）会按入站路径选择对应的原生协议；固定协议用于强制指定上游格式。
            </span>
          </div>

          <UserAgentEditor initialValue={userAgent} onChange={(value) => { userAgent = value; }} />

          <div className="grid gap-3 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label htmlFor="provider-priority" className="text-xs font-medium text-muted-foreground">
                调度优先级 (Priority)
              </Label>
              <Input
                id="provider-priority"
                type="number"
                className="h-9 font-mono text-xs tabular-nums"
                defaultValue={priority}
                onChange={(e) => { priority = Number(e.target.value); }}
              />
              <span className="block text-[11px] text-muted-foreground">数值越小越优先调度。</span>
            </div>

            <div className="space-y-1.5">
              <Label htmlFor="provider-sticky-group" className="text-xs font-medium text-muted-foreground">
                粘性分组
              </Label>
              <Input
                id="provider-sticky-group"
                type="text"
                className="h-9 font-mono text-xs"
                defaultValue={stickyGroup}
                placeholder="留空 = 入口独立分组"
                onChange={(e) => { stickyGroup = e.target.value; }}
              />
              <span className="block text-[11px] text-muted-foreground">
                同一中转站多账号填相同分组可共享会话粘性（组内优先级须一致）；或填各自入口 ID 作为独立分组，均可消除共用 API 地址提示。
              </span>
            </div>
          </div>

          <div className="grid gap-3 sm:grid-cols-2">
            <div className="space-y-1.5">
              <span className="block text-xs font-medium text-muted-foreground">连接复用</span>
              <LocalToggle
                initial={keepAlive}
                onChange={(value) => { keepAlive = value; }}
                label={(value) => (value ? '启用连接复用' : '每请求新建连接')}
                ariaLabel="切换连接复用（Keep-Alive）"
              />
              <span className="block text-[11px] text-muted-foreground">
                新入口默认启用；可按入口关闭。启用后复用出站连接，可减少 TCP/TLS 握手开销。
              </span>
            </div>
            <div className="space-y-1.5">
              <span className="block text-xs font-medium text-muted-foreground">原生能力</span>
              <LocalToggle
                initial={livePassthrough}
                onChange={(value) => { livePassthrough = value; }}
                label={(value) => (value ? 'Live / Realtime 透传' : '未声明 Live')}
                ariaLabel="切换 Live / Realtime 原样透传"
              />
              <span className="block text-[11px] text-muted-foreground">
                只声明入口路由能力，不把上游未公开的语音模型加入模型列表。
              </span>
            </div>
          </div>

          {!isNew && endpoint && (
            <div className="space-y-1.5 rounded-xl border bg-muted/20 p-3">
              <span className="block text-xs font-medium text-foreground">成本价格</span>
              <div className="flex flex-wrap items-center gap-3">
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  className="h-8 gap-1.5 px-2.5 text-xs"
                  onClick={() => openPricingEditor(endpoint)}
                >
                  <Coins className="size-3.5" />
                  <span>编辑此入口价格</span>
                </Button>
                <span className="text-[11px] text-muted-foreground">
                  按入口维护输入、输出和缓存价格；未设置专属价格时回退到全局价格。
                </span>
              </div>
            </div>
          )}
        </div>
      ),
      actions: [
        { label: '取消', kind: 'ghost' },
        {
          label: '保存入口配置',
          kind: 'primary',
          onClick: async () => {
            if (!name.trim() || !baseURL.trim()) {
              addToast('请填写完整的入口名称与 API 地址', 'warning');
              return true;
            }
            const normalizedID = endpointID.trim() || `endpoint-${Date.now().toString(36)}`;
            if (!/^[A-Za-z0-9._-]+$/.test(normalizedID)) {
              addToast('入口 ID 只能包含字母、数字、点、下划线和连字符', 'warning');
              return true;
            }
            if (!Number.isInteger(Number(priority)) || Number(priority) < 0) {
              addToast('调度优先级必须是非负整数', 'warning');
              return true;
            }
            try {
              const parsed = new URL(baseURL.trim());
              if (!['http:', 'https:'].includes(parsed.protocol) || !parsed.hostname
                || parsed.username || parsed.password || parsed.search || parsed.hash) {
                throw new Error('invalid base url');
              }
            } catch {
              addToast('API 地址必须是无凭据、query 和 fragment 的有效 http/https 地址', 'warning');
              return true;
            }
            resolveIP = normalizeResolveIP(resolveIP);
            if (resolveIP && !isValidResolveIP(resolveIP)) {
              addToast('指定解析 IP 必须是合法的 IPv4 或 IPv6 地址', 'warning');
              return true;
            }
            proxyURL = normalizeProxyURL(proxyURL);
            if (proxyURL && !isValidProxyURL(proxyURL)) {
              addToast('出站代理 URL 仅支持 http://、https://、socks5:// 或 socks5h:// 有效地址', 'warning');
              return true;
            }
            let customHeaders = {};
            try {
              customHeaders = parseCustomHeadersText(customHeadersText);
            } catch (error) {
              addToast(error.message, 'warning');
              return true;
            }

            const nextConfig = clone(config);
            const secretUpdates = {};

            try {
              userAgent = normalizeUserAgentSettings(userAgent);
            } catch (error) {
              addToast(error.message, 'warning');
              return true;
            }

            if (isNew) {
              const newId = normalizedID;
              if (nextConfig.endpoints.some((item) => item.id === newId)) {
                addToast(`入口 ID 已存在: ${newId}`, 'warning');
                return true;
              }
              addEndpointToLibrary(nextConfig, {
                id: newId,
                name: name.trim(),
                baseURL: baseURL.trim(),
                ...(proxyURL ? { proxyURL } : {}),
                ...(Object.keys(customHeaders).length > 0 ? { customHeaders } : {}),
                ...(resolveIP ? { resolveIP } : {}),
                protocol: normalizeEndpointProtocol(protocol, 'auto'),
                capabilities: livePassthrough ? ['live'] : [],
                userAgent,
                priority: Number(priority),
                stickyGroup: stickyGroup.trim() || null,
                keepAlive,
                enabled,
                modelMappings,
              });
              if (apiKey.trim()) secretUpdates[newId] = apiKey.trim();
            } else {
              const target = nextConfig.endpoints.find((e) => e.id === endpoint.id);
              if (target) {
                target.name = name.trim();
                target.baseURL = baseURL.trim();
                if (proxyURL) target.proxyURL = proxyURL;
                else delete target.proxyURL;
                if (Object.keys(customHeaders).length > 0) target.customHeaders = customHeaders;
                else delete target.customHeaders;
                if (resolveIP) target.resolveIP = resolveIP;
                else delete target.resolveIP;
                target.protocol = normalizeEndpointProtocol(protocol, 'auto');
                target.capabilities = [
                  ...(Array.isArray(target.capabilities) ? target.capabilities.filter((capability) => capability !== 'live') : []),
                  ...(livePassthrough ? ['live'] : []),
                ];
                target.userAgent = userAgent;
                target.priority = Number(priority);
                target.enabled = enabled;
                target.keepAlive = keepAlive;
                target.stickyGroup = stickyGroup.trim() || null;
                target.modelMappings = modelMappings;
                if (apiKeyTouched) secretUpdates[endpoint.id] = apiKey.trim();
              }
            }

            await saveConfig(nextConfig, secretUpdates, configDoc);
            return false;
          },
        },
      ],
    });
  };

  const endpointColumns = [
    {
      title: '状态',
      width: '66px',
      render: (row) => (
        <QuickToggle
          checked={row.enabled}
          onChange={(val) => handleToggleEndpoint(row.id, val)}
          title={row.enabled ? '点击停用' : '点击启用'}
          ariaLabel={`${row.name || row.id}：${row.enabled ? '停用入口' : '启用入口'}`}
        />
      ),
    },
    {
      title: '入口名称',
      width: '180px',
      minWidth: '154px',
      render: (row) => (
        <span className="provider-reorder-cell flex items-start gap-2">
          <span className="mt-0.5 text-muted-foreground/70" aria-hidden="true">
            <GripVertical className="size-4" />
          </span>
          <span className="flex min-w-0 flex-col gap-0.5">
            <strong className="truncate text-xs font-semibold text-foreground">{row.name}</strong>
            <small className="truncate font-mono text-[11px] text-muted-foreground">{row.id}</small>
            <small className="truncate text-[10px] text-muted-foreground" title={userAgentSummary(row.userAgent)}>
              UA：{userAgentSummary(row.userAgent)}
            </small>
            {row.stickyGroup && (
              <small className="truncate font-mono text-[10px] text-muted-foreground" title={`粘性分组：${row.stickyGroup}`}>
                粘性分组：{row.stickyGroup}
              </small>
            )}
          </span>
        </span>
      ),
    },
    {
      title: '优先级',
      width: '64px',
      render: (row) => (
        <span className="font-mono text-xs font-bold text-primary tabular-nums">
          {row.priority ?? 0}
        </span>
      ),
    },
    {
      title: '协议',
      width: '96px',
      render: (row) => (
        <span className="text-xs text-muted-foreground">
          {endpointProtocolLabel(row.protocol)}
        </span>
      ),
    },
    {
      title: '固定解析',
      width: '104px',
      render: (row) => (
        <span className="font-mono text-xs text-muted-foreground" title={row.resolveIP || '使用系统 DNS'}>
          {row.resolveIP || '系统 DNS'}
        </span>
      ),
    },
    {
      title: '映射',
      width: '64px',
      render: (row) => (
        <span className="font-mono text-xs font-medium text-primary tabular-nums">
          {endpointMappings(row).length} 条
        </span>
      ),
    },
    {
      title: '模型目录',
      width: '118px',
      render: (row) => {
        const models = catalogModels(row);
        const catStatus = row.catalog?.status;
        return (
          <div className="flex flex-col gap-0.5">
            <span className={cn('text-xs', catStatus === '获取失败' ? 'text-status-critical' : 'text-muted-foreground')}>
              {catStatus || '未获取'}{models.length ? ` · ${models.length} 个` : ''}
            </span>
            {row.catalog?.updatedAt && (
              <span className="text-[10px] text-muted-foreground tabular-nums">
                {catalogTimestamp(row.catalog.updatedAt)}
              </span>
            )}
          </div>
        );
      },
    },
    {
      title: '操作',
      type: 'action',
      align: 'right',
      width: '248px',
      minWidth: '248px',
      render: (row, idx) => (
        <div className="provider-row-actions flex flex-nowrap items-center justify-end gap-1 whitespace-nowrap">
          <Button
            type="button"
            variant="ghost"
            size="icon-sm"
            className="size-7"
            disabled={idx === 0}
            onClick={(e) => { e.stopPropagation(); handleMoveEndpoint(idx, -1); }}
            title="上移同优先级入口顺序"
            aria-label={`上移入口「${row.name || row.id}」`}
          >
            <ChevronUp className="size-3.5" />
          </Button>
          <Button
            type="button"
            variant="ghost"
            size="icon-sm"
            className="size-7"
            disabled={idx === endpoints.length - 1}
            onClick={(e) => { e.stopPropagation(); handleMoveEndpoint(idx, 1); }}
            title="下移同优先级入口顺序"
            aria-label={`下移入口「${row.name || row.id}」`}
          >
            <ChevronDown className="size-3.5" />
          </Button>
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="h-7 gap-1 px-2 text-xs"
            onClick={(e) => { e.stopPropagation(); openEndpointEditor(row); }}
            aria-label={`编辑入口「${row.name || row.id}」`}
            title={`编辑入口「${row.name || row.id}」`}
          >
            <Pencil className="size-3" />
            <span>编辑</span>
          </Button>
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="h-7 gap-1 px-2 text-xs"
            onClick={(e) => {
              e.stopPropagation();
              if (fetchingModelEndpointIDs.has(row.id)) cancelModelFetch(row.id);
              else void handleFetchModels(row);
            }}
            aria-label={`${fetchingModelEndpointIDs.has(row.id) ? '取消获取' : '获取'}入口「${row.name || row.id}」的模型`}
            title={`${fetchingModelEndpointIDs.has(row.id) ? '取消获取' : '获取'}入口「${row.name || row.id}」的模型`}
          >
            <RefreshCw className={cn('size-3', fetchingModelEndpointIDs.has(row.id) && 'animate-spin')} />
            <span>{fetchingModelEndpointIDs.has(row.id) ? '取消获取（读取中…）' : '获取模型'}</span>
          </Button>
          <Button
            type="button"
            variant="destructive"
            size="icon-sm"
            className="size-7"
            onClick={(e) => { e.stopPropagation(); handleDeleteEndpoint(row); }}
            aria-label={`删除入口「${row.name || row.id}」`}
            title={`删除入口「${row.name || row.id}」`}
          >
            <Trash2 className="size-3.5" />
          </Button>
        </div>
      ),
    },
  ];

  return (
    <div className="space-y-6">
      <PageHeader
        icon={Server}
        title={<span>入口库</span>}
        description="统一维护上游地址、密钥和原始映射，供多个模型组复用。"
        actions={(
          <>
            <Button type="button" variant="outline" size="sm" onClick={openRetryEditor}>
              <Wrench className="size-3.5" />
              <span>编辑重试策略</span>
            </Button>
            <Button type="button" size="sm" onClick={() => openEndpointEditor(null)}>
              <Plus className="size-3.5" />
              <span>添加入口通道</span>
            </Button>
          </>
        )}
      />

      {/* Top Overview Cards */}
      <div className="stagger-cards grid gap-4 lg:grid-cols-3">
        {/* Explicit Mapping Card */}
        <Card className="flex flex-col justify-between">
          <CardHeader className="flex flex-row items-center justify-between gap-2 space-y-0 border-b border-border/70">
            <CardTitle className="text-sm font-semibold">入口模型映射与入口概览</CardTitle>
            <StatusBadge text="按入口生效" kind="good" />
          </CardHeader>
          <CardContent className="space-y-3.5 text-xs">
            <p className="leading-relaxed text-muted-foreground">
              每个入口都必须在“模型映射”中声明客户端模型、上游模型、Thinking 和上下文策略。
              精确模型名优先于 <code className="rounded-md bg-muted px-1.5 py-0.5 font-mono text-[10px]">prefix-*</code> 通配映射；点击入口后即可编辑。
            </p>
            <span className="block text-[11px] leading-relaxed text-muted-foreground">
              模型组决定承接范围与组内入口优先级；这里的优先级用于旧配置和新增默认组。原始映射的模型参数继续继承。
            </span>
            <div className="grid grid-cols-3 gap-2 pt-1" aria-label="Provider 入口概览">
              <div className="rounded-xl bg-muted/45 px-3 py-2">
                <span className="block text-[11px] text-muted-foreground">入口总数</span>
                <strong className="mt-0.5 block font-mono text-sm font-semibold text-foreground tabular-nums">{endpoints.length}</strong>
              </div>
              <div className="rounded-xl bg-muted/45 px-3 py-2">
                <span className="block text-[11px] text-muted-foreground">已启用</span>
                <strong className="mt-0.5 block font-mono text-sm font-semibold text-status-good tabular-nums">{enabledEndpointCount}</strong>
              </div>
              <div className="rounded-xl bg-muted/45 px-3 py-2">
                <span className="block text-[11px] text-muted-foreground">未启用</span>
                <strong className="mt-0.5 block font-mono text-sm font-semibold text-foreground tabular-nums">
                  {Math.max(0, endpoints.length - enabledEndpointCount)}
                </strong>
              </div>
              <div className="rounded-xl bg-muted/45 px-3 py-2">
                <span className="block text-[11px] text-muted-foreground">模型映射</span>
                <strong className="mt-0.5 block font-mono text-sm font-semibold text-primary tabular-nums">{mappedModelCount} 条</strong>
              </div>
              <div className="col-span-2 rounded-xl bg-muted/45 px-3 py-2">
                <span className="block text-[11px] text-muted-foreground">目录模型（去重）</span>
                <strong className="mt-0.5 block font-mono text-sm font-semibold text-foreground tabular-nums">
                  {catalogModelCount ? `${catalogModelCount} 个` : '尚未获取'}
                </strong>
              </div>
            </div>
          </CardContent>
        </Card>

        {/* Global Retry Policy Card */}
        <Card>
          <CardHeader className="flex flex-row items-center justify-between gap-2 space-y-0 border-b border-border/70">
            <CardTitle className="text-sm font-semibold">全局超时与重试参数摘要</CardTitle>
            <StatusBadge text="生效中" kind="good" />
          </CardHeader>
          <CardContent>
            <div className="grid grid-cols-2 gap-2 text-xs">
              <div className="rounded-xl bg-muted/40 px-3 py-2"><span className="block text-[11px] text-muted-foreground">首响应截止</span><strong className="mt-0.5 block font-mono text-foreground tabular-nums">{retry.responseTimeoutSeconds ? `${retry.responseTimeoutSeconds}s` : '由客户端决定'}</strong></div>
              <div className="rounded-xl bg-muted/40 px-3 py-2"><span className="block text-[11px] text-muted-foreground">流式空闲截止</span><strong className="mt-0.5 block font-mono text-foreground tabular-nums">{retry.streamIdleTimeoutSeconds ? `${retry.streamIdleTimeoutSeconds}s` : '无限空闲'}</strong></div>
              <div className="rounded-xl bg-muted/40 px-3 py-2"><span className="block text-[11px] text-muted-foreground">500 失败后切换入口</span><strong className="mt-0.5 block text-foreground">{(retry.failoverOn500 ?? true) ? '开启' : '关闭'}</strong></div>
              <div className="rounded-xl bg-muted/40 px-3 py-2"><span className="block text-[11px] text-muted-foreground">入口内流错误重试</span><strong className="mt-0.5 block font-mono text-foreground tabular-nums">{retry.maxStreamErrorRetries ?? 0} 次</strong></div>
              <div className="rounded-xl bg-muted/40 px-3 py-2"><span className="block text-[11px] text-muted-foreground">流错误后切换入口</span><strong className="mt-0.5 block text-foreground">{(retry.failoverOnStreamError ?? false) ? '开启' : '关闭'}</strong></div>
              <div className="rounded-xl bg-muted/40 px-3 py-2"><span className="block text-[11px] text-muted-foreground">入口内 500 重试</span><strong className="mt-0.5 block font-mono text-foreground tabular-nums">{retry.max500Retries ?? 0} 次</strong></div>
              <div className="rounded-xl bg-muted/40 px-3 py-2"><span className="block text-[11px] text-muted-foreground">retry_delay 透传</span><strong className="mt-0.5 block font-mono text-foreground">{(retry.passThroughRetryDelay ?? true) ? (retry.retryDelaySeconds ? `${retry.retryDelaySeconds}s` : '未配置') : '关闭'}</strong></div>
              <div className="rounded-xl bg-muted/40 px-3 py-2"><span className="block text-[11px] text-muted-foreground">429/503 限流持续重试</span><strong className="mt-0.5 block text-foreground">{(retry.retryRateLimitUntilAvailable ?? false) ? '开启' : '关闭'}</strong></div>
              <div className="rounded-xl bg-muted/40 px-3 py-2"><span className="block text-[11px] text-muted-foreground">粘性入口重试</span><strong className="mt-0.5 block font-mono text-foreground tabular-nums">{retry.sessionStickyRetries ?? 2} 次</strong></div>
              <div className="rounded-xl bg-muted/40 px-3 py-2"><span className="block text-[11px] text-muted-foreground">会话粘性时长</span><strong className="mt-0.5 block font-mono text-foreground tabular-nums">{stickyTTLEffective > 0 ? `${stickyTTLEffective}h` : '永不过期'}</strong></div>
              <div className="rounded-xl bg-muted/40 px-3 py-2"><span className="block text-[11px] text-muted-foreground">故障重试最大轮数</span><strong className="mt-0.5 block font-mono text-foreground tabular-nums">{formatRetryMaxRounds(retry.maxDeferredRounds ?? retry.crossRoundRetries ?? 0)}</strong></div>
              <div className="col-span-2 rounded-xl bg-muted/40 px-3 py-2"><span className="block text-[11px] text-muted-foreground">跨轮最长时长</span><strong className="mt-0.5 block font-mono text-foreground tabular-nums">{retry.maxRetryDurationSeconds ? `${retry.maxRetryDurationSeconds}s` : '不限时长'}</strong></div>
            </div>
          </CardContent>
        </Card>

        {/* Auto Catalog Card */}
        <Card className="flex flex-col justify-between">
          <CardHeader className="flex flex-row items-center justify-between gap-2 space-y-0 border-b border-border/70">
            <div>
              <CardTitle className="text-sm font-semibold">自动模型目录</CardTitle>
              {activeDetails.length > 0 && <p className="mt-1 text-xs text-muted-foreground">映射参数覆盖 {activeDetails.filter((d) => Object.keys(d.sources).length).length}/{activeDetails.length} · 上游未列出 {activeDetails.filter((d) => d.status === '上游未列出').length}</p>}
            </div>
            <StatusBadge
              text={modelCatalog.autoRefresh === false ? '已停用' : '已启用'}
              kind={modelCatalog.autoRefresh === false ? 'muted' : 'good'}
            />
          </CardHeader>
          <CardContent className="flex flex-1 flex-col justify-between gap-4">
            <div className="space-y-2.5 text-xs">
              <div className="flex items-center justify-between gap-2 rounded-xl bg-muted/40 px-3.5 py-2.5">
                <span className="text-muted-foreground">Provider 自动刷新</span>
                <QuickToggle
                  checked={modelCatalog.autoRefresh !== false}
                  onChange={(checked) => void updateModelCatalog({ autoRefresh: checked })}
                  label={modelCatalog.autoRefresh === false ? '关闭' : '开启'}
                  ariaLabel="切换 Provider 模型目录自动刷新"
                />
              </div>
              <div className="flex items-center justify-between gap-2 rounded-xl bg-muted/40 px-3.5 py-2.5">
                <span className="text-muted-foreground">启动时刷新</span>
                <QuickToggle
                  checked={modelCatalog.refreshOnStartup !== false}
                  onChange={(checked) => void updateModelCatalog({ refreshOnStartup: checked })}
                  label={modelCatalog.refreshOnStartup === false ? '关闭' : '开启'}
                  ariaLabel="切换启动时刷新模型目录"
                />
              </div>
              <div className="flex items-center justify-between gap-2 rounded-xl bg-muted/40 px-3.5 py-2.5">
                <span className="text-muted-foreground">公共元数据</span>
                <QuickToggle
                  checked={modelCatalog.remoteMetadataEnabled !== false}
                  onChange={(checked) => void updateModelCatalog({ remoteMetadataEnabled: checked })}
                  label={modelCatalog.remoteMetadataEnabled === false ? '关闭' : '开启'}
                  ariaLabel="切换公共模型元数据刷新"
                />
              </div>
              <label className="flex items-center justify-between gap-2 rounded-xl bg-muted/40 px-3.5 py-2">
                <span className="text-muted-foreground">刷新周期（分钟）</span>
                <Input
                  className="h-7 w-24 text-right font-mono text-xs tabular-nums"
                  type="number"
                  min="15"
                  max="1440"
                  step="15"
                  value={catalogIntervalDraft}
                  onChange={(event) => setCatalogIntervalDraft(event.target.value)}
                  onBlur={() => {
                    const value = Math.min(1440, Math.max(15, Number(catalogIntervalDraft) || 180));
                    setCatalogIntervalDraft(String(value));
                    void updateModelCatalog({ refreshIntervalMinutes: value });
                  }}
                />
              </label>
            </div>
            <Button
              type="button"
              variant="outline"
              size="sm"
              className="w-full gap-1.5"
              disabled={catalogRefreshing}
              onClick={() => void refreshModelCatalog()}
            >
              <RefreshCw className={cn('size-3.5', catalogRefreshing && 'animate-spin')} />
              <span>{catalogRefreshing ? '刷新中…' : '立即刷新目录'}</span>
            </Button>
          </CardContent>
        </Card>
      </div>

      {/* Endpoints Table */}
      <Card className="gap-0 overflow-hidden py-0">
        <CardHeader className="flex flex-col gap-3 border-b border-border/75 py-4 sm:flex-row sm:items-center sm:justify-between">
          <div className="space-y-1">
            <CardTitle className="text-base font-semibold">上游通道入口列表 ({endpoints.length})</CardTitle>
            <CardDescription className="text-xs">
              调度优先按 Priority 数值（小者优先），同级按列表顺序。点击行查看详细映射；拖动整行可调整入口顺序，目标行上/下半区会显示插入位置。
            </CardDescription>
          </div>
          <div className="flex shrink-0 items-center gap-2 rounded-xl border border-border/80 bg-muted/35 px-3 py-1.5 text-xs text-muted-foreground">
            <label
              htmlFor="provider-sticky-ttl"
              title="同一会话粘在同一入口组的时长；超时后新请求按入口库顺序重新选择。0 表示永不过期。"
            >
              会话粘性时长
            </label>
            <Input
              id="provider-sticky-ttl"
              className="h-7 w-16 bg-card/90 text-right font-mono text-xs tabular-nums"
              type="number"
              min="0"
              step="1"
              value={stickyTTLDraft}
              disabled={savingStickyTTL}
              onChange={(event) => setStickyTTLDraft(event.target.value)}
              onBlur={commitStickyTTL}
              onKeyDown={(event) => {
                if (event.key === 'Enter') {
                  event.preventDefault();
                  event.currentTarget.blur();
                }
              }}
              aria-label="会话粘性时长（小时）"
            />
            <span>h</span>
          </div>
        </CardHeader>

        <div>
          <div className="provider-desktop-table hidden md:block">
            <DataTable
              columns={endpointColumns}
              data={endpoints}
              keyField="id"
              getRowProps={providerRowProps}
              tableMinWidth="880px"
              onRowClick={(row) => selectEndpoint(row.id)}
              activeRowKey={selectedEndpoint?.id}
              emptyText="当前暂无 Provider 入口"
              ariaLabel="上游 Provider 入口"
            />
          </div>

          <div className="provider-mobile-list space-y-3 p-4 md:hidden" role="list" aria-label="上游 Provider 入口">
            {endpoints.length === 0 ? (
              <div className="py-10 text-center text-xs text-muted-foreground">当前暂无 Provider 入口</div>
            ) : endpoints.map((endpoint, idx) => {
              const models = catalogModels(endpoint);
              const selected = selectedEndpoint?.id === endpoint.id;
              const dragProps = providerRowProps(endpoint);
              return (
                <article
                  {...dragProps}
                  key={endpoint.id}
                  className={cn(
                    dragProps.className,
                    'space-y-3 rounded-2xl border border-border/80 bg-card p-4 shadow-2xs transition-all',
                    selected && 'border-primary/50 bg-primary/[0.06]',
                  )}
                  role="listitem"
                >
                  <div className="flex items-start justify-between gap-2">
                    <div className="flex min-w-0 items-start gap-2">
                      <span className="mt-0.5 text-muted-foreground" aria-hidden="true">
                        <GripVertical className="size-4" />
                      </span>
                      <div className="min-w-0">
                        <strong className="block truncate text-xs font-semibold text-foreground">
                          {endpoint.name || endpoint.id}
                        </strong>
                        <small className="block truncate font-mono text-[11px] text-muted-foreground">{endpoint.id}</small>
                      </div>
                    </div>
                    <QuickToggle
                      checked={endpoint.enabled}
                      onChange={(value) => handleToggleEndpoint(endpoint.id, value)}
                      title={endpoint.enabled ? '点击停用' : '点击启用'}
                      ariaLabel={`${endpoint.name || endpoint.id}：${endpoint.enabled ? '停用入口' : '启用入口'}`}
                    />
                  </div>

                  <dl className="grid grid-cols-2 gap-2 rounded-xl bg-muted/40 p-3 text-xs">
                    <div>
                      <dt className="text-[11px] text-muted-foreground">优先级</dt>
                      <dd className="font-mono font-semibold text-primary tabular-nums">{endpoint.priority ?? 0}</dd>
                    </div>
                    <div>
                      <dt className="text-[11px] text-muted-foreground">协议</dt>
                      <dd>{endpointProtocolLabel(endpoint.protocol)}</dd>
                    </div>
                    <div>
                      <dt className="text-[11px] text-muted-foreground">模型映射</dt>
                      <dd className="font-mono tabular-nums">{endpointMappings(endpoint).length} 条</dd>
                    </div>
                    <div>
                      <dt className="text-[11px] text-muted-foreground">UA</dt>
                      <dd className="truncate">{userAgentSummary(endpoint.userAgent)}</dd>
                    </div>
                    <div>
                      <dt className="text-[11px] text-muted-foreground">解析 IP</dt>
                      <dd className="font-mono">{endpoint.resolveIP || '系统 DNS'}</dd>
                    </div>
                    <div>
                      <dt className="text-[11px] text-muted-foreground">出站代理</dt>
                      <dd className="truncate font-mono">{endpoint.proxyURL ? maskProxyURL(endpoint.proxyURL) : '直连'}</dd>
                    </div>
                    <div>
                      <dt className="text-[11px] text-muted-foreground">自定义请求头</dt>
                      <dd className="font-mono">{Object.keys(endpoint.customHeaders || {}).length ? `已配置 ${Object.keys(endpoint.customHeaders).length} 项` : '无'}</dd>
                    </div>
                    <div>
                      <dt className="text-[11px] text-muted-foreground">模型目录</dt>
                      <dd className={endpoint.catalog?.status === '获取失败' ? 'text-status-critical' : undefined}>
                        {endpoint.catalog?.status || '未获取'}{models.length ? ` · ${models.length} 个` : ''}
                      </dd>
                    </div>
                    <div className="col-span-2">
                      <dt className="text-[11px] text-muted-foreground">粘性分组</dt>
                      <dd className="truncate font-mono">{endpoint.stickyGroup || '独立分组'}</dd>
                    </div>
                  </dl>

                  <div className="provider-mobile-primary-actions flex flex-wrap gap-2">
                    <Button
                      type="button"
                      variant={selected ? 'default' : 'outline'}
                      size="xs"
                      onClick={() => {
                        selectEndpoint(endpoint.id);
                        window.requestAnimationFrame(() => document.getElementById('provider-endpoint-inspector')?.scrollIntoView({ block: 'start' }));
                      }}
                    >
                      <Server className="size-3.5" />
                      <span>{selected ? '正在查看' : '查看详情'}</span>
                    </Button>
                    <Button
                      type="button"
                      variant="outline"
                      size="xs"
                      onClick={() => openEndpointEditor(endpoint)}
                    >
                      <Pencil className="size-3.5" />
                      <span>编辑</span>
                    </Button>
                  </div>

                  <details className="group rounded-xl border border-border/75 bg-muted/20 p-2.5">
                    <summary className="flex cursor-pointer list-none items-center justify-between text-xs font-medium text-muted-foreground select-none">
                      <span>排序、模型与删除</span>
                      <ChevronRight className="size-3.5 transition-transform duration-150 group-open:rotate-90" />
                    </summary>
                    <div className="mt-2.5 flex flex-wrap gap-1.5">
                      <Button
                        type="button"
                        variant="outline"
                        size="xs"
                        disabled={idx === 0}
                        onClick={() => handleMoveEndpoint(idx, -1)}
                      >
                        <ChevronUp className="size-3.5" />
                        <span>上移</span>
                      </Button>
                      <Button
                        type="button"
                        variant="outline"
                        size="xs"
                        disabled={idx === endpoints.length - 1}
                        onClick={() => handleMoveEndpoint(idx, 1)}
                      >
                        <ChevronDown className="size-3.5" />
                        <span>下移</span>
                      </Button>
                      <Button
                        type="button"
                        variant="outline"
                        size="xs"
                        onClick={() => {
                          if (fetchingModelEndpointIDs.has(endpoint.id)) cancelModelFetch(endpoint.id);
                          else void handleFetchModels(endpoint);
                        }}
                      >
                        <RefreshCw className="size-3.5" />
                        <span>{fetchingModelEndpointIDs.has(endpoint.id) ? '取消获取（读取中…）' : '获取模型'}</span>
                      </Button>
                      <Button
                        type="button"
                        variant="destructive"
                        size="xs"
                        onClick={() => handleDeleteEndpoint(endpoint)}
                        aria-label={`删除入口「${endpoint.name || endpoint.id}」`}
                      >
                        <Trash2 className="size-3.5" />
                        <span>删除</span>
                      </Button>
                    </div>
                  </details>
                </article>
              );
            })}
          </div>
        </div>
      </Card>

      {/* Selected Endpoint Inspector & Full Model Mappings */}
      {selectedEndpoint && (
        <Card id="provider-endpoint-inspector">
          <CardHeader className="flex flex-row flex-wrap items-center justify-between gap-3 space-y-0 border-b border-border/75">
            <div className="flex flex-wrap items-center gap-2.5">
              <CardTitle className="text-base font-semibold">入口详情 · {selectedEndpoint.name}</CardTitle>
              <StatusBadge text={selectedEndpoint.enabled ? '已就绪' : '已停用'} kind={selectedEndpoint.enabled ? 'good' : 'muted'} />
            </div>

            <div className="flex flex-wrap items-center gap-2">
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={() => {
                  if (fetchingModelEndpointIDs.has(selectedEndpoint.id)) cancelModelFetch(selectedEndpoint.id);
                  else void handleFetchModels(selectedEndpoint);
                }}
              >
                <RefreshCw className={cn('size-3.5', fetchingModelEndpointIDs.has(selectedEndpoint.id) && 'animate-spin')} />
                <span>{fetchingModelEndpointIDs.has(selectedEndpoint.id) ? '取消获取（读取中…）' : '获取模型'}</span>
              </Button>
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={() => openEndpointEditor(selectedEndpoint)}
              >
                <Pencil className="size-3.5" />
                <span>编辑通道设置</span>
              </Button>
            </div>
          </CardHeader>

          <CardContent className="space-y-5">
            <div className="grid gap-2.5 text-xs sm:grid-cols-2 lg:grid-cols-4">
              <div className="rounded-xl bg-muted/45 px-3.5 py-2.5"><span className="block text-[11px] text-muted-foreground">入口 ID</span><span className="mt-0.5 block break-all font-mono font-medium text-foreground">{selectedEndpoint.id}</span></div>
              <div className="rounded-xl bg-muted/45 px-3.5 py-2.5"><span className="block text-[11px] text-muted-foreground">API 地址</span><span className="mt-0.5 block break-all font-mono font-medium text-foreground">{selectedEndpoint.baseURL}</span></div>
              <div className="rounded-xl bg-muted/45 px-3.5 py-2.5"><span className="block text-[11px] text-muted-foreground">指定解析 IP</span><span className="mt-0.5 block font-mono font-medium text-foreground">{selectedEndpoint.resolveIP || '系统 DNS'}</span></div>
              <div className="rounded-xl bg-muted/45 px-3.5 py-2.5"><span className="block text-[11px] text-muted-foreground">出站代理</span><span className="mt-0.5 block truncate font-mono font-medium text-foreground" title={selectedEndpoint.proxyURL ? maskProxyURL(selectedEndpoint.proxyURL) : '直连'}>{selectedEndpoint.proxyURL ? maskProxyURL(selectedEndpoint.proxyURL) : '直连'}</span></div>
              <div className="rounded-xl bg-muted/45 px-3.5 py-2.5"><span className="block text-[11px] text-muted-foreground">自定义请求头</span><span className="mt-0.5 block font-mono font-medium text-foreground">{Object.keys(selectedEndpoint.customHeaders || {}).length ? `已配置 ${Object.keys(selectedEndpoint.customHeaders).length} 项` : '无'}</span></div>
              <div className="rounded-xl bg-muted/45 px-3.5 py-2.5">
                <span className="block text-[11px] text-muted-foreground">API Key</span>
                <span className={cn('mt-0.5 block font-mono font-medium', secretStatus?.endpoints?.[selectedEndpoint.id]?.configured ? 'text-status-good' : 'text-status-warning')}>
                  {secretStatus?.endpoints?.[selectedEndpoint.id]?.configured
                    ? `已配置 · 尾号 ${secretStatus.endpoints[selectedEndpoint.id].last4 || '****'}`
                    : '未配置'}
                </span>
              </div>
              <div className="rounded-xl bg-muted/45 px-3.5 py-2.5"><span className="block text-[11px] text-muted-foreground">入口协议</span><span className="mt-0.5 block font-mono font-medium text-foreground">{endpointProtocolLabel(selectedEndpoint.protocol)}</span></div>
              <div className="rounded-xl bg-muted/45 px-3.5 py-2.5"><span className="block text-[11px] text-muted-foreground">粘性分组</span><span className="mt-0.5 block font-mono font-medium text-foreground">{selectedEndpoint.stickyGroup || '独立分组'}</span></div>
              <div className="rounded-xl bg-muted/45 px-3.5 py-2.5"><span className="block text-[11px] text-muted-foreground">连接复用</span><span className="mt-0.5 block font-mono font-medium text-foreground">{selectedEndpoint.keepAlive ? '开启' : '关闭'}</span></div>
              <div className="rounded-xl bg-muted/45 px-3.5 py-2.5"><span className="block text-[11px] text-muted-foreground">UA</span><span className="mt-0.5 block text-foreground">{userAgentSummary(selectedEndpoint.userAgent)}</span></div>
            </div>

            <div className="flex flex-col gap-3 rounded-2xl border border-border/80 bg-muted/20 p-4 sm:flex-row sm:items-start sm:justify-between">
              <div className="min-w-0 flex-1 space-y-1.5">
                <div className="flex flex-wrap items-center gap-2 text-xs font-semibold text-foreground">
                  <span>模型目录 · {catalogModels(selectedEndpoint).length} 个</span>
                  {selectedEndpoint.catalog?.status && (
                    <Badge
                      variant={selectedEndpoint.catalog.status === '获取失败' ? 'destructive' : 'success'}
                      className="text-[10px]"
                    >
                      {selectedEndpoint.catalog.status}
                    </Badge>
                  )}
                </div>
                <div className="text-[11px] text-muted-foreground">
                  {selectedEndpoint.catalog?.updatedAt ? `更新于 ${catalogTimestamp(selectedEndpoint.catalog.updatedAt)}` : '尚未获取该入口的模型目录'}
                  {selectedEndpoint.catalog?.source ? (
                    <span> · 来源 <span className="break-all font-mono">{selectedEndpoint.catalog.source}</span></span>
                  ) : null}
                </div>
                {selectedEndpoint.catalog?.error && (
                  <div role="alert" className="break-all text-xs text-status-critical">
                    {selectedEndpoint.catalog.error}
                  </div>
                )}
                {catalogModels(selectedEndpoint).length > 0 && (
                  <div className="flex flex-wrap gap-1.5 pt-1">
                    {catalogModels(selectedEndpoint).map((model) => (
                      <Badge key={model} variant="outline" className="bg-card font-mono text-[11px] font-normal">
                        {readableCatalogModel(model)}
                      </Badge>
                    ))}
                  </div>
                )}
              </div>
              <Button
                type="button"
                variant="outline"
                size="sm"
                className="shrink-0"
                disabled={!catalogModels(selectedEndpoint).length}
                onClick={() => openCatalogMappingEditor(selectedEndpoint)}
              >
                <Plus className="size-3.5" />
                <span>从已知模型添加</span>
              </Button>
            </div>

            <EndpointMappingTable details={catalogDetails} endpoint={selectedEndpoint} configDoc={configDoc} saveConfig={saveConfig} addToast={addToast} />
          </CardContent>
        </Card>
      )}
    </div>
  );
}
