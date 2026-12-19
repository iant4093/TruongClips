import { describe, expect, it } from 'vitest';
import { pageKey, pageTarget } from '../src/lib/lastPage';

const has = (ids: string[]) => (id: string) => ids.includes(id);

describe('last page', () => {
  it('keeps the screen, not Settings', () => {
    expect(pageKey({ activeView: 'exports', libraryScope: 'all', selectedClipId: null })).toBe(
      'exports',
    );
    expect(
      pageKey({ activeView: 'settings', libraryScope: 'favorites', selectedClipId: 'a' }),
    ).toBeNull();
    expect(pageKey({ activeView: 'editor', libraryScope: 'all', selectedClipId: 'a' })).toBe(
      'editor:a',
    );
    expect(pageKey({ activeView: 'library', libraryScope: 'col:7', selectedClipId: null })).toBe(
      'library:col:7',
    );
  });

  it('opens Clips when the clip or collection is gone', () => {
    const exists = { clip: has(['a']), collection: has(['7']) };
    expect(pageTarget('editor:a', exists)).toEqual({ kind: 'editor', clipId: 'a' });
    expect(pageTarget('editor:b', exists)).toBeNull();
    expect(pageTarget('library:col:7', exists)).toEqual({ kind: 'library', scope: 'col:7' });
    expect(pageTarget('library:col:8', exists)).toBeNull();
    expect(pageTarget('trash', exists)).toEqual({ kind: 'view', view: 'trash' });
    expect(pageTarget('settings', exists)).toBeNull();
    expect(pageTarget(undefined, exists)).toBeNull();
  });
});
