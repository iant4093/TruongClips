export type LibraryGroupBy = 'none' | 'day' | 'game';
export type LibrarySortBy = 'newest' | 'oldest' | 'longest' | 'shortest' | 'largest' | 'smallest';
export type LibraryDateFilter = 'any' | 'today' | '7d' | '30d';
export type LibraryLengthFilter = 'any' | 'short' | 'medium' | 'long';
export type LibraryFormatFilter = 'any' | 'landscape' | 'vertical' | 'hdr';

export interface SmartFilterPreset {
  id: string;
  name: string;
  game: string;
  collectionId: string;
  groupBy: LibraryGroupBy;
  sortBy: LibrarySortBy;
  dateFilter: LibraryDateFilter;
  lengthFilter: LibraryLengthFilter;
  formatFilter: LibraryFormatFilter;
  favoritesOnly: boolean;
  unwatchedOnly: boolean;
  query: string;
}

const STORAGE_KEY = 'truongclips:smartFilters';
const MAX_PRESETS = 20;

const VALID_GROUP: readonly LibraryGroupBy[] = ['none', 'day', 'game'];
const VALID_SORT: readonly LibrarySortBy[] = [
  'newest',
  'oldest',
  'longest',
  'shortest',
  'largest',
  'smallest',
];
const VALID_DATE: readonly LibraryDateFilter[] = ['any', 'today', '7d', '30d'];
const VALID_LENGTH: readonly LibraryLengthFilter[] = ['any', 'short', 'medium', 'long'];
const VALID_FORMAT: readonly LibraryFormatFilter[] = ['any', 'landscape', 'vertical', 'hdr'];

function pickValid<T extends string>(val: unknown, allowed: readonly T[], fallback: T): T {
  return typeof val === 'string' && (allowed as readonly string[]).includes(val)
    ? (val as T)
    : fallback;
}

export function loadSmartFilters(): SmartFilterPreset[] {
  try {
    const raw = window.localStorage.getItem(STORAGE_KEY);
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    const out: SmartFilterPreset[] = [];
    for (const item of parsed) {
      if (!item || typeof item !== 'object') continue;
      const obj = item as Record<string, unknown>;
      const id = typeof obj.id === 'string' && obj.id.trim() ? obj.id.trim().slice(0, 64) : '';
      const name =
        typeof obj.name === 'string' && obj.name.trim() ? obj.name.trim().slice(0, 60) : '';
      if (!id || !name) continue;
      out.push({
        id,
        name,
        game: typeof obj.game === 'string' && obj.game.trim() ? obj.game : 'ALL',
        collectionId:
          typeof obj.collectionId === 'string' && obj.collectionId.trim()
            ? obj.collectionId
            : 'ALL',
        groupBy: pickValid(obj.groupBy, VALID_GROUP, 'none'),
        sortBy: pickValid(obj.sortBy, VALID_SORT, 'newest'),
        dateFilter: pickValid(obj.dateFilter, VALID_DATE, 'any'),
        lengthFilter: pickValid(obj.lengthFilter, VALID_LENGTH, 'any'),
        formatFilter: pickValid(obj.formatFilter, VALID_FORMAT, 'any'),
        favoritesOnly: Boolean(obj.favoritesOnly),
        unwatchedOnly: Boolean(obj.unwatchedOnly),
        query: typeof obj.query === 'string' ? obj.query.slice(0, 120) : '',
      });
      if (out.length >= MAX_PRESETS) break;
    }
    return out;
  } catch {
    return [];
  }
}

export function saveSmartFilters(presets: SmartFilterPreset[]): void {
  try {
    window.localStorage.setItem(STORAGE_KEY, JSON.stringify(presets.slice(0, MAX_PRESETS)));
  } catch {
    // ignore storage errors
  }
}
