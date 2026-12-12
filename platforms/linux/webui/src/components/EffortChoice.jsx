import { Input } from './ui/input.jsx';
import { NativeSelect } from './ui/native-select.jsx';

export function EffortChoice({ levels, value, onChange, label, placeholder, compact = false }) {
  const change = (event) => onChange(event.target.value);
  if (!levels) {
    return <Input aria-label={label} title="目录未提供档位，留空跟随原请求" className={compact ? 'h-8 w-24 text-xs' : ''} placeholder={placeholder} maxLength={32} value={value} onChange={change} />;
  }
  return (
    <NativeSelect aria-label={label} size={compact ? 'sm' : undefined} wrapperClassName={compact ? 'w-24 shrink-0' : undefined} value={value} onChange={change}>
      <option value="">{placeholder}</option>
      {value && !levels.includes(value) && <option value={value}>{value}（未列出）</option>}
      {levels.map((id) => <option key={id} value={id}>{id}</option>)}
    </NativeSelect>
  );
}
