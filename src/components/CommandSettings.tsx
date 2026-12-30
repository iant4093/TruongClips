import { useMemo, useState } from 'react';
import { ChevronDown, ChevronUp, Keyboard, Mic, Plus, Trash2, X } from 'lucide-react';
import { useStudioStore } from '../store/useStudioStore';
import { captureControl, previewCommand } from '../lib/tauri';
import { displayHotkey } from '../lib/format';
import type { AppConfig, CaptureCommand } from '../types/ipc';

const actions = {
  replay: 'Save replay',
  undo: 'Undo recent voice replay',
  bookmark: 'Add bookmark',
  start: 'Start recording',
  stop: 'Stop and save recording',
  mute: 'Mute microphone',
};
const template: CaptureCommand = {
  name: '',
  enabled: true,
  phrases: [''],
  shortcut: '',
  action: 'replay',
  before_secs: 30,
  after_secs: 0,
  offset_secs: 0,
  favorite: false,
  collection_id: null,
};
const examples: Partial<CaptureCommand>[] = [
  { name: 'Clip last 30 seconds', phrases: ['Clip last {duration}'] },
  {
    name: 'Clip 30 seconds ago',
    phrases: ['Clip {offset} ago'],
    before_secs: 15,
    after_secs: 15,
    offset_secs: 30,
  },
  { name: 'Undo', phrases: ['Scratch that', 'Delete that'], action: 'undo' },
  {
    name: 'Save the clutch',
    phrases: ['Save the clutch'],
    before_secs: 45,
    after_secs: 5,
    favorite: true,
  },
];

export function bindings(keys: AppConfig['hotkeys']) {
  return [
    keys.save_replay,
    keys.toggle_recording,
    keys.drop_bookmark,
    keys.toggle_privacy_mode,
    ...(keys.commands ?? []).filter((c) => c.enabled && c.shortcut).map((c) => c.shortcut),
  ].map((v) => v.trim().toLowerCase().split('+').sort().join('+'));
}

export function commandConflict(draft: AppConfig) {
  const normalize = (s: string) =>
    s
      .toLowerCase()
      .replace('{offset}', '{duration}')
      .replace(/\b(\d+)\s*(?:seconds?|secs?|s)\b/g, '$1 seconds')
      .replace(/\b(\d+)\s*(?:minutes?|mins?|m)\b/g, (_, n: string) => Number(n) * 60 + ' seconds')
      .match(/[\p{L}\p{N}]+/gu)
      ?.join(' ') ?? '';
  const seen = new Set([normalize(draft.ai.wake_word_phrase)]);
  for (const command of draft.hotkeys.commands ?? []) {
    if (!command.enabled) continue;
    for (const p of command.phrases) {
      const key = normalize(p);
      if (key && seen.has(key)) return 'Phrase already assigned · ' + p;
      seen.add(key);
    }
  }
  // The backend also checks spoken numbers and the full template grammar.
  for (const phrase of seen) {
    const variable = phrase.replace(/\b\d+ seconds\b/, 'duration');
    if (variable !== phrase && seen.has(variable))
      return 'Phrase also matches a time template · ' + phrase;
  }
  const keys = bindings(draft.hotkeys);
  return new Set(keys).size < keys.length ? 'That shortcut is already in use.' : '';
}

const warnings = {
  fallback: 'Fallback only',
  conflict: 'Conflict',
  unavailable: 'Unavailable',
};
export function ShortcutWarning({ status }: { status?: keyof typeof warnings | 'registered' }) {
  if (!status || status === 'registered') return null;
  return (
    <span
      className={'shortcut-state ' + status}
      title={
        status === 'fallback'
          ? 'Another app may own this shortcut. Use Test shortcuts to check it.'
          : 'Choose another shortcut or check keyboard permissions.'
      }
    >
      {warnings[status]}
    </span>
  );
}

export function CommandSettings({
  draft,
  change,
  isMac,
  readKeys,
  unsaved,
  testPending = false,
}: {
  testPending?: boolean;
  draft: AppConfig;
  change: (cfg: AppConfig) => void;
  isMac: boolean;
  unsaved: boolean;
  readKeys: (e: KeyboardEvent, mac: boolean) => { combo?: string; error?: string } | null;
}) {
  const daemonStatus = useStudioStore((s) => s.daemonStatus);
  const savedKeys = useStudioStore((s) => s.config?.hotkeys.commands);
  const testingKeys = testPending || !!daemonStatus?.shortcut_test;
  const collections = useStudioStore((s) => s.collections);
  const refreshDaemon = useStudioStore((s) => s.refreshDaemon);
  const pushToast = useStudioStore((s) => s.pushToast);
  const [expanded, setExpanded] = useState<number | null>(null);
  const [armed, setArmed] = useState(false);
  const [test, setTest] = useState('');
  const [result, setResult] = useState('');
  const commands = draft.hotkeys.commands ?? [];
  const save = (commands: CaptureCommand[]) => {
    setResult('');
    change({ ...draft, hotkeys: { ...draft.hotkeys, commands } });
  };
  const edit = (index: number, patch: Partial<CaptureCommand>) =>
    save(commands.map((c, i) => (i === index ? { ...c, ...patch } : c)));
  const add = (preset: Partial<CaptureCommand> = {}) => {
    setArmed(false);
    setExpanded(commands.length);
    save([...commands, { ...template, ...preset }]);
  };
  const testStatus = daemonStatus?.voice_test;
  const testing = (testStatus?.[0] ?? 0) > 0;
  const level =
    testing && !daemonStatus?.privacy_mode_active ? daemonStatus?.voice_test_level : null;
  const conflict = useMemo(() => commandConflict(draft), [draft]);
  const micUnavailable = !draft.ai.wake_word_enabled
    ? 'Enable voice activation to test the microphone.'
    : !daemonStatus
      ? 'Start the capture service to test the microphone.'
      : daemonStatus.privacy_mode_active
        ? 'Unmute the microphone to test voice commands.'
        : daemonStatus.state !== 'recording_session' &&
            (!daemonStatus.replay_enabled || daemonStatus.replay_pause)
          ? 'Start recording or resume Instant Replay to test the microphone.'
          : '';
  const check = async () => {
    try {
      setResult(await previewCommand(draft, test));
    } catch (e) {
      setResult(String(e));
    }
  };
  const mic = async () => {
    try {
      await captureControl('test');
      await refreshDaemon();
    } catch (e) {
      pushToast('error', String(e));
    }
  };
  return (
    <section className="card command-settings">
      <div className="card-body stack-md">
        <div className="row-between">
          <strong>Custom commands</strong>
          <button className="button" disabled={commands.length >= 64} onClick={() => add()}>
            <Plus size={14} /> Add command
          </button>
        </div>
        <div className="muted">Shortcuts work even when voice activation is off.</div>
        <div className="v2-wrap">
          {examples.map((ex) => (
            <button
              key={ex.name}
              className="button button-quiet"
              disabled={
                commands.length >= 64 || commands.some((c) => c.phrases.includes(ex.phrases![0]))
              }
              onClick={() => add(ex)}
            >
              <Plus size={12} />
              {ex.name}
            </button>
          ))}
        </div>
        {commands.map((c, i) => {
          const open = expanded === i;
          const patch = (delta: Partial<CaptureCommand>) => edit(i, delta);
          const replacePhrase = (at: number, p: string) =>
            patch({ phrases: c.phrases.map((v, k) => (k === at ? p : v)) });
          return (
            <div className="custom-rule" key={i}>
              <div className="command-line">
                <input
                  className="toggle-switch"
                  type="checkbox"
                  aria-label={'Enable ' + (c.name || 'command')}
                  checked={c.enabled}
                  onChange={(e) => patch({ enabled: e.target.checked })}
                />
                <button
                  className="command-summary"
                  aria-expanded={open}
                  onClick={() => {
                    setExpanded(open ? null : i);
                    setArmed(false);
                  }}
                >
                  <strong>{c.name || 'New command'}</strong>
                  <span className="muted">
                    {actions[c.action]}
                    {c.phrases[0] ? ' · “' + c.phrases[0] + '”' : ''}
                    {c.shortcut ? ' · ' + displayHotkey(c.shortcut, isMac) : ''}
                  </span>
                  {c.enabled &&
                    c.shortcut &&
                    savedKeys?.[i]?.enabled &&
                    savedKeys[i].shortcut === c.shortcut && (
                      <ShortcutWarning status={daemonStatus?.shortcut_states?.[c.shortcut]} />
                    )}
                  {open ? <ChevronUp size={14} /> : <ChevronDown size={14} />}
                </button>
              </div>
              {open && (
                <div className="rule-fields stack-md">
                  <div className="v2-fields">
                    <label>
                      Name
                      <input
                        className="text-input"
                        maxLength={64}
                        value={c.name}
                        placeholder="Save the clutch"
                        onChange={(e) => patch({ name: e.target.value })}
                      />
                    </label>
                    <label>
                      Action
                      <select
                        className="text-input"
                        value={c.action}
                        onChange={(e) =>
                          patch({ action: e.target.value as CaptureCommand['action'] })
                        }
                      >
                        {Object.entries(actions).map(([value, label]) => (
                          <option key={value} value={value}>
                            {label}
                          </option>
                        ))}
                      </select>
                    </label>
                  </div>
                  <div className="stack">
                    {c.phrases.map((p, k) => (
                      <div className="command-line" key={k}>
                        <Mic size={14} />
                        <input
                          className="text-input"
                          aria-label={'Phrase ' + (k + 1)}
                          placeholder="What you say"
                          maxLength={64}
                          value={p}
                          onChange={(e) => replacePhrase(k, e.target.value)}
                        />
                        <button
                          className="icon-button"
                          aria-label="Remove phrase"
                          onClick={() => patch({ phrases: c.phrases.filter((_, n) => n !== k) })}
                        >
                          <X size={14} />
                        </button>
                      </div>
                    ))}
                    <div className="v2-wrap">
                      <button
                        className="button button-quiet"
                        disabled={c.phrases.length >= 12}
                        onClick={() => patch({ phrases: [...c.phrases, ''] })}
                      >
                        <Plus size={12} /> {c.phrases.length ? 'Add alias' : 'Add phrase'}
                      </button>
                      <button
                        disabled={testingKeys}
                        className={'hotkey-capture-btn ' + (armed ? 'is-recording' : '')}
                        onBlur={() => setArmed(false)}
                        onClick={() => setArmed(true)}
                        onKeyDown={(e) => {
                          if (!armed) return;
                          e.preventDefault();
                          e.stopPropagation();
                          if (e.key === 'Escape') {
                            setArmed(false);
                            return;
                          }
                          const r = readKeys(e.nativeEvent, isMac);
                          if (r?.combo) {
                            patch({ shortcut: r.combo });
                            setArmed(false);
                          }
                          if (r?.error) pushToast('error', r.error);
                        }}
                      >
                        <Keyboard size={14} />{' '}
                        {armed
                          ? 'Press keys…'
                          : c.shortcut
                            ? displayHotkey(c.shortcut, isMac)
                            : 'Assign shortcut'}
                      </button>
                      {c.shortcut && (
                        <button
                          className="icon-button"
                          disabled={testingKeys}
                          aria-label="Clear shortcut"
                          onClick={() => patch({ shortcut: '' })}
                        >
                          <X size={14} />
                        </button>
                      )}
                    </div>
                  </div>
                  {c.action === 'replay' && (
                    <>
                      <div className="muted">
                        Try “Clip last {'{duration}'}” or “Clip {'{offset}'} ago”. Spoken seconds or
                        minutes override Before or Look back. Fixed phrases and shortcuts use the
                        values below.
                      </div>
                      <div className="v2-fields">
                        {(['before_secs', 'after_secs', 'offset_secs'] as const).map((key, k) => (
                          <label key={key}>
                            {['Before (s)', 'After (s)', 'Look back (s)'][k]}
                            <input
                              className="text-input"
                              type="number"
                              min={k === 0 ? 1 : 0}
                              max={k === 1 ? 30 : 3600}
                              value={c[key] || ''}
                              placeholder="0"
                              onChange={(e) => patch({ [key]: Math.trunc(Number(e.target.value)) })}
                            />
                          </label>
                        ))}
                      </div>
                      <div className="muted">
                        {c.before_secs + c.after_secs}s total ·{' '}
                        {c.offset_secs ? c.offset_secs + 's ago' : 'at trigger'}
                        {c.after_secs > c.offset_secs
                          ? ' · waits ' + (c.after_secs - c.offset_secs) + 's'
                          : ''}
                        {c.before_secs + c.offset_secs > draft.buffer.duration_secs && (
                          <span className="warn-text"> · Exceeds the replay buffer</span>
                        )}
                      </div>
                      <div className="v2-wrap">
                        <label>
                          <input
                            type="checkbox"
                            checked={c.favorite}
                            onChange={(e) => patch({ favorite: e.target.checked })}
                          />{' '}
                          Favorite
                        </label>
                        <select
                          aria-label="Add to collection"
                          className="text-input"
                          value={c.collection_id ?? ''}
                          onChange={(e) => patch({ collection_id: e.target.value || null })}
                        >
                          <option value="">No collection</option>
                          {collections.map((col) => (
                            <option key={col.id} value={col.id}>
                              {col.name}
                            </option>
                          ))}
                        </select>
                      </div>
                    </>
                  )}
                  {c.action === 'undo' && (
                    <div className="muted">
                      Cancels only the latest voice replay or moves it to Recently Deleted. A new
                      save ends the undo window.
                    </div>
                  )}
                  {c.action === 'start' && (
                    <div className="muted">
                      Voice requires an active, unmuted replay buffer. A keyboard shortcut can start
                      a session with replay off.
                    </div>
                  )}
                  {c.action === 'mute' && (
                    <div className="muted">
                      Use the app or mic shortcut to unmute. Voice commands pause while muted.
                    </div>
                  )}
                  {c.action === 'bookmark' && (
                    <div className="muted">Your command name becomes the bookmark label.</div>
                  )}
                  <div className="row-between">
                    <button
                      className="button button-quiet"
                      onClick={() => {
                        save(commands.filter((_, k) => k !== i));
                        setExpanded(null);
                        setArmed(false);
                      }}
                    >
                      <Trash2 size={13} /> Remove
                    </button>
                    <button
                      className="button"
                      onClick={() => {
                        setExpanded(null);
                        setArmed(false);
                      }}
                    >
                      Collapse
                    </button>
                  </div>
                </div>
              )}
            </div>
          );
        })}
        {conflict && (
          <div role="alert" className="error-banner">
            {conflict}
          </div>
        )}
        <label className="row-between">
          Undo window
          <select
            className="text-input"
            value={draft.hotkeys.undo_seconds ?? 15}
            onChange={(e) =>
              change({
                ...draft,
                hotkeys: { ...draft.hotkeys, undo_seconds: Number(e.target.value) },
              })
            }
          >
            {[5, 10, 15, 20, 30, 60].map((v) => (
              <option key={v} value={v}>
                {v} seconds
              </option>
            ))}
          </select>
        </label>
        <div className="v2-divider" />
        <strong>Test a command</strong>
        <div className="command-line">
          <input
            aria-label="Test phrase"
            className="text-input"
            value={test}
            placeholder="Clip thirty seconds ago"
            onChange={(e) => {
              setTest(e.target.value);
              setResult('');
            }}
            onKeyDown={(e) => {
              if (e.key === 'Enter') void check();
            }}
          />
          <button className="button" disabled={!test.trim()} onClick={() => void check()}>
            Check phrase
          </button>
        </div>
        {result && <div role="status">{result}</div>}
        <div className="v2-wrap">
          <button
            className="button"
            disabled={testing || unsaved || Boolean(micUnavailable)}
            onClick={() => void mic()}
          >
            <Mic size={14} /> Test microphone
          </button>
          <span className="muted">
            {testing
              ? 'Test active · ' + Math.ceil((testStatus?.[0] ?? 0) / 1000) + 's left'
              : unsaved
                ? 'Save changes before a mic test.'
                : micUnavailable || 'Pauses voice commands for 12 seconds. No clips are saved.'}
          </span>
        </div>
        {level != null && (
          <div className="mic-test">
            <div
              role="meter"
              aria-label="Microphone input"
              aria-valuemin={0}
              aria-valuemax={100}
              aria-valuenow={level}
              className="mic-level"
            >
              <span style={{ transform: `scaleX(${level / 100})` }} />
            </div>
            <span className="muted">
              {level === 0 ? 'No input' : level < 40 ? 'Low input' : 'Mic active'}
            </span>
          </div>
        )}
        {!daemonStatus?.privacy_mode_active && testStatus?.[1] && (
          <div role="status">{testStatus[1]}</div>
        )}
      </div>
    </section>
  );
}
