// The screen the window was on when it closed, so the next launch opens there. Settings isn't
// kept, and a clip or collection that's gone opens the Clips screen instead.
import type { LibraryScope, StudioView } from '../store/useStudioStore';
import { setLastPage } from './tauri';

export interface PageState {
  activeView: StudioView;
  libraryScope: LibraryScope;
  selectedClipId: string | null;
}

/** What to save for the screen shown now (null: open on Clips next time). */
export function pageKey(state: PageState): string | null {
  switch (state.activeView) {
    case 'library':
      return state.libraryScope === 'all' ? null : `library:${state.libraryScope}`;
    case 'editor':
      return state.selectedClipId ? `editor:${state.selectedClipId}` : null;
    case 'live':
    case 'exports':
    case 'trash':
      return state.activeView;
    default:
      return null;
  }
}

export type PageTarget =
  | { kind: 'library'; scope: LibraryScope }
  | { kind: 'editor'; clipId: string }
  | { kind: 'view'; view: 'live' | 'exports' | 'trash' };

/** Where to open, given the saved page and what still exists. */
export function pageTarget(
  saved: string | null | undefined,
  exists: { clip: (id: string) => boolean; collection: (id: string) => boolean },
): PageTarget | null {
  if (!saved) return null;
  if (saved === 'live' || saved === 'exports' || saved === 'trash') {
    return { kind: 'view', view: saved };
  }
  if (saved === 'library:favorites') return { kind: 'library', scope: 'favorites' };
  if (saved.startsWith('library:col:')) {
    const id = saved.slice('library:col:'.length);
    return id && exists.collection(id) ? { kind: 'library', scope: `col:${id}` } : null;
  }
  if (saved.startsWith('editor:')) {
    const id = saved.slice('editor:'.length);
    return id && exists.clip(id) ? { kind: 'editor', clipId: id } : null;
  }
  return null;
}

/** After a crash: open on the Clips screen next time instead of the page that crashed. */
export function forgetLastPage(): void {
  if (typeof window === 'undefined' || !('__TAURI_INTERNALS__' in window)) return;
  void setLastPage(null).catch(() => {});
}
