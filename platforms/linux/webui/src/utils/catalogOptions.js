// Undefined = no claim (allow a manual token); [] = explicitly no shared option.
export function catalogEfforts(detail, effective = false) {
  if (!detail) return undefined;
  if (effective) return detail.effectiveEfforts ?? undefined;
  return detail.sources?.reasoningLevels ? detail.parameters?.reasoningLevels : undefined;
}

export function tierLabel(tiers) {
  if (tiers == null) return '未知';
  return tiers.map((id) => ({ priority: 'Fast', ultrafast: 'Ultrafast' })[id] ?? id).join('、') || '无';
}

export const validEffort = (value) => /^[a-z0-9][a-z0-9_.-]{0,31}$/i.test(value);
