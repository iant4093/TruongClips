import { useState } from 'react';

export function PixelField({
  group = 'Crop',
  name,
  value,
  onChange,
}: {
  group?: string;
  name: string;
  value: number;
  onChange: (v: number) => void;
}) {
  const [draft, setDraft] = useState<string | null>(null);
  return (
    <label>
      {name}
      <input
        type="number"
        aria-label={group + ' ' + name.toLowerCase()}
        min={0}
        step={2}
        value={draft ?? value}
        onChange={(e) => setDraft(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === 'Enter') e.currentTarget.blur();
          if (e.key === 'Escape') {
            e.preventDefault();
            e.stopPropagation();
            setDraft(null);
          }
        }}
        onBlur={() => {
          if (draft !== null && draft.trim() !== '' && Number.isFinite(+draft)) onChange(+draft);
          setDraft(null);
        }}
      />
    </label>
  );
}
