/** 120 -> "2 min", 90 -> "90s". */
export function formatSeconds(secs: number): string {
  return secs >= 60 && secs % 60 === 0 ? `${secs / 60} min` : `${secs}s`;
}

/** Bytes as KB, MB or GB. */
export function formatBytes(bytes: number): string {
  if (bytes < 1024 ** 2) return `${(bytes / 1024).toFixed(0)} KB`;
  if (bytes < 1024 ** 3) return `${(bytes / 1024 ** 2).toFixed(1)} MB`;
  return `${(bytes / 1024 ** 3).toFixed(2)} GB`;
}

/** Uptime like "2h 5m" or "45s". */
export function formatUptime(secs: number): string {
  const h = Math.floor(secs / 3600);
  const m = Math.floor((secs % 3600) / 60);
  if (h > 0) return `${h}h ${m}m`;
  if (m > 0) return `${m}m`;
  return `${Math.max(0, Math.floor(secs))}s`;
}

const KEY_DISPLAY_LABELS: Record<string, string> = {
  Equal: '=',
  Minus: '-',
  BracketLeft: '[',
  BracketRight: ']',
  Backslash: '\\',
  Semicolon: ';',
  Quote: "'",
  Comma: ',',
  Period: '.',
  Slash: '/',
  Backquote: '`',
  Grave: '`',
  ArrowLeft: '←',
  ArrowUp: '↑',
  ArrowRight: '→',
  ArrowDown: '↓',
};

/** Shows a saved hotkey the way the keyboard labels it (Option on a Mac, `=` for Equal). */
export function displayHotkey(raw: string, isMac: boolean): string {
  return raw
    .split('+')
    .map((part) => {
      const tok = part.trim();
      if (isMac && tok === 'Alt') return 'Option';
      if (isMac && (tok === 'Meta' || tok === 'Cmd')) return 'Command';
      return KEY_DISPLAY_LABELS[tok] ?? tok;
    })
    .join('+');
}
