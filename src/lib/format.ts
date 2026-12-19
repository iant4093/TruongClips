// One way to show sizes, lengths of time and dates in every app, so "1.2 GB", "3m 05s" and
// "2h ago" read the same everywhere. Apps keep it at src/lib/format.ts and add their own
// wording-specific helpers below the shared ones.

const UNITS = ['KB', 'MB', 'GB', 'TB'] as const;

/** 512 B · 4.2 KB · 36.8 MB · 1.24 GB · 2.10 TB. A missing size reads "—". */
export function formatBytes(bytes: number | null | undefined): string {
  if (bytes == null || !Number.isFinite(bytes) || bytes < 0) return '—';
  if (bytes < 1024) return `${Math.round(bytes)} B`;
  let value = bytes / 1024;
  let unit = 0;
  while (value >= 1024 && unit < UNITS.length - 1) {
    value /= 1024;
    unit += 1;
  }
  const digits = value >= 100 ? 0 : value >= 10 ? 1 : unit >= 2 ? 2 : 1;
  return `${value.toFixed(digits)} ${UNITS[unit]}`;
}

/** A length of time in words: 450 ms · 42s · 3m 05s · 1h 04m · 2d 3h. */
export function formatDuration(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms) || ms < 0) return '—';
  if (ms < 1000) return `${Math.round(ms)} ms`;
  const totalSec = Math.round(ms / 1000);
  if (totalSec < 60) return `${totalSec}s`;
  const mins = Math.floor(totalSec / 60);
  const secs = totalSec % 60;
  if (mins < 60) return `${mins}m ${String(secs).padStart(2, '0')}s`;
  const hours = Math.floor(mins / 60);
  if (hours < 48) return `${hours}h ${String(mins % 60).padStart(2, '0')}m`;
  return `${Math.floor(hours / 24)}d ${hours % 24}h`;
}

/** A clock for media: 0:42 · 3:05 · 1:04:09. */
export function formatClock(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms) || ms < 0) return '0:00';
  const totalSec = Math.floor(ms / 1000);
  const hours = Math.floor(totalSec / 3600);
  const mins = Math.floor((totalSec % 3600) / 60);
  const secs = String(totalSec % 60).padStart(2, '0');
  return hours > 0 ? `${hours}:${String(mins).padStart(2, '0')}:${secs}` : `${mins}:${secs}`;
}

/** How long ago (or how soon): Just now · 5m ago · 3h ago · 2d ago · in 10m. Over a week, the date. */
export function formatRelativeTime(
  timestampMs: number | null | undefined,
  nowMs = Date.now(),
): string {
  if (timestampMs == null || !Number.isFinite(timestampMs) || timestampMs <= 0) return 'Never';
  const diff = nowMs - timestampMs;
  const future = diff < 0;
  const secs = Math.floor(Math.abs(diff) / 1000);
  if (secs < 60) return 'Just now';
  const say = (n: number, unit: string) => (future ? `in ${n}${unit}` : `${n}${unit} ago`);
  const mins = Math.floor(secs / 60);
  if (mins < 60) return say(mins, 'm');
  const hours = Math.floor(mins / 60);
  if (hours < 24) return say(hours, 'h');
  const days = Math.floor(hours / 24);
  if (days < 7) return say(days, 'd');
  return formatDate(timestampMs);
}

/** Dec 19, 2026 (the reader's own language and calendar). */
export function formatDate(timestampMs: number | null | undefined): string {
  if (timestampMs == null || !Number.isFinite(timestampMs) || timestampMs <= 0) return '—';
  return new Date(timestampMs).toLocaleDateString(undefined, {
    year: 'numeric',
    month: 'short',
    day: 'numeric',
  });
}

/** Dec 19, 2026, 3:05 PM (12- or 24-hour as the computer is set). */
export function formatDateTime(timestampMs: number | null | undefined): string {
  if (timestampMs == null || !Number.isFinite(timestampMs) || timestampMs <= 0) return '—';
  return new Date(timestampMs).toLocaleString(undefined, {
    year: 'numeric',
    month: 'short',
    day: 'numeric',
    hour: 'numeric',
    minute: '2-digit',
  });
}

/** 1 photo · 3 photos. */
export function plural(count: number, one: string, many = `${one}s`): string {
  return `${count.toLocaleString()} ${count === 1 ? one : many}`;
}

// TruongClips' own wording.

/** 120 -> "2 min", 90 -> "90s". */
export function formatSeconds(secs: number): string {
  return secs >= 60 && secs % 60 === 0 ? `${secs / 60} min` : `${secs}s`;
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
