import {
  cameraTrack,
  canvasSize,
  cropBox,
  defaultCamera,
  fitPicture,
  pictureStyle,
} from '../lib/framing';
import { FacecamControls, FacecamLayer, useCameraSource } from './Facecam';
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  ArrowLeft,
  Check,
  Clipboard,
  Download,
  Film,
  FolderOpen,
  Minus,
  Pencil,
  Play,
  Pause,
  X,
} from 'lucide-react';
import { useStudioStore } from '../store/useStudioStore';
import { parseClipTracks, shareEdit, shareTimeline } from '../lib/clipEdit';
import * as api from '../lib/tauri';
import {
  copyPreparedFile,
  preparedFileChanged,
  type PreparedFile,
  useClipExport,
} from '../lib/useClipExport';
import {
  discordPreset,
  discordSize,
  discordSizes as sizes,
  hasExcludedSpeech,
  rememberDiscordSize,
  sourcePreview,
} from '../lib/shareOptions';
import { formatClock, formatDuration } from '../lib/format';
import { pushEscapeLayer, popEscapeLayer } from '../lib/escapeStack';
import type { ClipEditPayload, ClipRecord } from '../types/ipc';

export function QuickShareHost() {
  const id = useStudioStore((s) => s.shareClipId);
  const clip = useStudioStore((s) =>
    s.shareClipId ? s.clips.find((c) => c.id === s.shareClipId) : undefined,
  );
  if (!id) return null;
  if (!clip)
    return (
      <button
        className="share-minimized button"
        onClick={() => useStudioStore.setState({ shareClipId: null, shareMinimized: false })}
      >
        Clip unavailable · Dismiss
      </button>
    );
  return <QuickShare key={id} clip={clip} />;
}

function QuickShare({ clip }: { clip: ClipRecord }) {
  const dialog = useRef<HTMLDialogElement>(null);
  const openClipInEditor = useStudioStore((s) => s.openClipInEditor);
  const fallback = useStudioStore((s) => s.config?.export.discord_default_target_mb ?? 10);
  const [size, setSize] = useState(() => discordSize(fallback));
  const minimized = useStudioStore((s) => s.shareMinimized);
  const [positioning, setPositioning] = useState(false);
  const [edit, setEdit] = useState<ClipEditPayload | null>(null);
  const [from, setFrom] = useState(0);
  const [atEnd, setAtEnd] = useState(false);
  const [to, setTo] = useState(0);
  const [piece, setPiece] = useState('Full clip');
  const [busy, setBusy] = useState('');
  const [error, setError] = useState('');
  const [note, setNote] = useState('');
  const [prepared, setPrepared] = useState<(PreparedFile & { key: string }) | null>(null);
  const [playing, setPlaying] = useState(false);
  const [playingSource, setPlayingSource] = useState(false);
  const [hasCaptions, setHasCaptions] = useState(false);
  const [sourceFailed, setSourceFailed] = useState(false);
  const [copyAttempted, setCopyAttempted] = useState(false);
  const inFlight = useRef(false);
  const tracks = useMemo(() => parseClipTracks(clip.tracks_json), [clip.tracks_json]);
  const timeline = useMemo(
    () => (edit ? shareTimeline(edit, clip.duration_ms) : null),
    [edit, clip.duration_ms],
  );
  const length = timeline?.length ?? 0;
  const exporter = useClipExport();
  const percent =
    exporter.elapsedMs === null
      ? undefined
      : Math.min(99, Math.floor((exporter.elapsedMs * 100) / Math.max(1, to - from)));
  const preset = discordPreset(size);
  const key = JSON.stringify([clip.id, clip.file_size_bytes, preset, edit, from, to]);
  const file = prepared?.key === key ? prepared.path : null;
  const close = () => {
    if (!inFlight.current) useStudioStore.setState({ shareClipId: null, shareMinimized: false });
    else useStudioStore.setState({ shareMinimized: true });
  };
  const source = useRef<HTMLVideoElement>(null);
  const track = useMemo(() => cameraTrack(clip.health_json), [clip.health_json]);
  const camera = useCameraSource(clip.id, track, !!edit?.facecam?.visible);
  const sizePx = canvasSize(clip.width, clip.height);
  const box = edit ? cropBox(edit.crop, sizePx) : { x: 0, y: 0, ...sizePx };
  const changeCamera = (facecam: NonNullable<ClipEditPayload['facecam']>) => {
    if (!edit || inFlight.current) return;
    setEdit({ ...edit, facecam });
    setAtEnd(false);
    setPlaying(false);
    setNote('');
    setError('');
  };

  useLayoutEffect(() => {
    if (minimized) return;
    const el = dialog.current;
    const layer = pushEscapeLayer();
    el?.showModal();
    return () => {
      el?.close();
      popEscapeLayer(layer);
    };
  }, [minimized]);

  useEffect(() => {
    let stopped = false;
    const load = async () => {
      const [saved, captionsAvailable] = await Promise.all([
        api.getClipEdit(clip.id),
        api.hasCaptions(clip.id).catch(() => false),
      ]);
      if (stopped) return;
      const current = shareEdit(
        { duration_ms: clip.duration_ms, tracks_json: clip.tracks_json },
        tracks,
        saved,
      );
      setHasCaptions(!!captionsAvailable);
      if (!captionsAvailable || hasExcludedSpeech(current, tracks)) current.burn_captions = false;
      if (track) current.facecam ??= { ...defaultCamera };
      else delete current.facecam;
      const span = shareTimeline(current, clip.duration_ms);
      if (span.length < 200)
        throw new Error('This edit is too short. Check the trim in the editor.');
      setEdit(current);
      setTo(span.length);
    };
    void load().catch((e) => {
      if (!stopped) setError('Could not load the saved edit. ' + String(e));
    });
    return () => {
      stopped = true;
    };
  }, [clip.id, clip.duration_ms, clip.tracks_json, tracks, track]);

  const firstMs = timeline?.sourceAt(from) ?? 0;
  const cameraStart = (track?.offset_ms ?? 0) + (edit?.facecam?.sync_ms ?? 0);
  const cameraSample =
    timeline && track && edit?.facecam?.visible
      ? timeline.firstLayerFrame(from, to, cameraStart, cameraStart + track.duration_ms)
      : null;
  const sampleMs =
    atEnd && timeline
      ? timeline.sourceAt(Math.max(from, to - 1))
      : firstMs < cameraStart && cameraSample !== null
        ? cameraSample
        : firstMs;
  const sourceTime = sampleMs / 1000;
  const playable = !sourceFailed && edit && sourcePreview(edit, tracks, clip.is_hdr);
  const stopAt = (timeline?.sourceAt(to, true) ?? 0) / 1000;
  const pauseSource = () => {
    const video = source.current;
    if (video && !video.paused) video.pause();
  };
  // A quick preview never decodes hidden tracks or plays past the selection.
  useEffect(() => {
    if (!playingSource || minimized) return;
    const video = source.current;
    if (!video) return;
    let frame = 0;
    const check = () => {
      if (video.paused) return;
      if (video.currentTime >= stopAt || document.hidden) video.pause();
      else frame = requestAnimationFrame(check);
    };
    frame = requestAnimationFrame(check);
    return () => cancelAnimationFrame(frame);
  }, [playingSource, minimized, stopAt]);

  const playSource = async () => {
    const video = source.current;
    if (!video || !playable || busy) return;
    if (!video.paused) {
      video.pause();
      return;
    }
    if (
      video.currentTime * 1000 < firstMs ||
      video.currentTime >= stopAt - 0.04 ||
      Math.abs(video.currentTime - sourceTime) < 0.001
    )
      video.currentTime = firstMs / 1000;
    if (document.hidden) return;
    setAtEnd(false);
    video.muted = playable === 'silent';
    try {
      await video.play();
    } catch (e) {
      if ((e as Error).name !== 'AbortError') setSourceFailed(true);
    }
  };
  useEffect(() => {
    const video = source.current;
    if (video && !playing && !minimized && video.paused) video.currentTime = sourceTime;
  }, [sourceTime, minimized, playing]);

  const range = (a: number, b: number, label = 'Custom') => {
    setPlaying(false);
    pauseSource();
    setAtEnd(label === 'Custom' && a === from && b !== to);
    setFrom(a);
    setTo(b);
    setPiece(label);
    setNote('');
    setError('');
  };
  const setTrack = (index: number, include: boolean) => {
    if (!edit) return;
    pauseSource();
    setNote('');
    setError('');
    setPlaying(false);
    setEdit({
      ...edit,
      burn_captions: include && edit.burn_captions,
      tracks: edit.tracks.map((t) => {
        if (t.track_index === index) return { ...t, muted: !include };
        // An enabled composite would leak the voices just excluded from a stem.
        if (tracks.some((m) => m.index === t.track_index && m.role === 'mix'))
          return { ...t, muted: true };
        return t;
      }),
    });
  };
  const copy = async (ready: PreparedFile, revision?: number | null) => {
    setCopyAttempted(true);
    setBusy('Copying to clipboard');
    try {
      if (await copyPreparedFile(ready, revision)) setNote('Copied to clipboard');
      else setNote('Use Copy again to replace the current clipboard.');
    } catch (err) {
      if (preparedFileChanged(err)) {
        setPrepared(null);
        setPlaying(false);
        setError('The exported file changed or is missing. Copy for Discord creates a new one.');
        return;
      }
      setError('Clipboard unavailable. Try Copy again.');
    }
  };

  const run = async (mode: 'copy' | 'preview' | 'save') => {
    if (inFlight.current || !timeline || !edit) return;
    pauseSource();
    inFlight.current = true;
    setError('');
    setNote('');
    setPositioning(false);
    setBusy('Preparing export');
    let exported = false;
    try {
      const selection = timeline.range(from, to);
      if (file && prepared && mode !== 'save') {
        if (mode === 'copy') await copy(prepared);
        else setPlaying(true);
        return;
      }
      const revision = mode === 'copy' ? await api.clipboardRevision().catch(() => null) : null;
      const output =
        mode === 'save'
          ? await api.pickSavePath('Save a Discord copy', 'TruongClips-' + size + 'MB.mp4', [
              { name: 'MP4', extensions: ['mp4'] },
            ])
          : await api.discordCopyPath(clip.game_name);
      if (!output) return;
      setBusy('Exporting ' + formatDuration(to - from) + ' for Discord');
      exported = true;
      const ready = await exporter.run(clip.id, preset, output, selection, true);
      setPrepared({ ...ready, key });
      setCopyAttempted(false);
      if (mode === 'preview') {
        setPlaying(true);
      }
      if (mode === 'save') setNote('Copy saved.');
      if (mode === 'copy') await copy(ready, revision);
    } catch (e) {
      setError(String(e) === 'Canceled.' ? 'Export canceled.' : String(e));
    } finally {
      inFlight.current = false;
      setBusy('');
      if (exported) void useStudioStore.getState().refreshExports();
    }
  };
  const hasMix = tracks.length > 1 && tracks.some((t) => t.role === 'mix');
  const mixActive =
    hasMix &&
    edit?.tracks.some(
      (t) => !t.muted && tracks.some((m) => m.index === t.track_index && m.role === 'mix'),
    );
  if (minimized)
    return (
      <button
        className="button share-minimized"
        onClick={() => useStudioStore.setState({ shareMinimized: false })}
      >
        <Film size={14} /> Quick Share · {busy || error || note || clip.game_name}
      </button>
    );
  const ranges = [
    { name: 'Full clip', ms: length },
    ...(length > 15000 ? [{ name: 'Last 15s', ms: 15000 }] : []),
    ...(length > 30000 ? [{ name: 'Last 30s', ms: 30000 }] : []),
  ];
  const title = clip.title?.trim() || clip.game_name;
  const editCamera = (enabled: boolean) => {
    if (enabled) setPlaying(false);
    setPositioning(enabled);
  };
  return (
    <dialog
      className="share-dialog"
      ref={dialog}
      aria-labelledby="quick-share-title"
      onCancel={(e) => {
        e.preventDefault();
        if (positioning && !busy) setPositioning(false);
        else close();
      }}
      onPointerDown={(e) => {
        if (e.target !== e.currentTarget || e.button !== 0) return;
        const rect = e.currentTarget.getBoundingClientRect();
        if (
          e.clientX < rect.left ||
          e.clientX > rect.right ||
          e.clientY < rect.top ||
          e.clientY > rect.bottom
        ) {
          e.preventDefault();
          close();
        }
      }}
    >
      <header className="share-top">
        <h2 id="quick-share-title">Quick Share</h2>
        <button
          className="icon-button"
          title={busy ? 'Minimize' : 'Close'}
          aria-label={busy ? 'Minimize' : 'Close'}
          onClick={close}
        >
          {busy ? <Minus size={16} /> : <X size={16} />}
        </button>
      </header>
      <div className="share-content">
        {edit && timeline ? (
          <>
            <div className="share-media">
              <div className="share-preview">
                {playing && file ? (
                  <video
                    key={file}
                    controls
                    autoPlay
                    src={api.toAssetUrl(file)}
                    onError={() =>
                      setError('Cannot play this file here. Use Show file to open it.')
                    }
                  />
                ) : (
                  <div className="player-picture" style={fitPicture(box)}>
                    <video
                      style={pictureStyle(box, sizePx)}
                      ref={source}
                      muted={playable !== 'audio'}
                      onPlay={(e) => {
                        if (document.hidden) e.currentTarget.pause();
                        else setPlayingSource(true);
                      }}
                      onPause={() => setPlayingSource(false)}
                      onEnded={() => setPlayingSource(false)}
                      onError={() => setSourceFailed(true)}
                      playsInline
                      preload="metadata"
                      src={api.toAssetUrl(clip.file_path)}
                      onLoadedMetadata={(e) => {
                        e.currentTarget.currentTime = sourceTime;
                      }}
                    />
                    {edit.facecam?.visible && track && camera.url && (
                      <FacecamLayer
                        key={track.id}
                        track={track}
                        size={box}
                        editing={positioning}
                        onEdit={editCamera}
                        url={camera.url}
                        source={source}
                        value={edit.facecam}
                        onChange={changeCamera}
                        onError={camera.onError}
                        disabled={!!busy}
                      />
                    )}
                  </div>
                )}
              </div>
              <div className="share-caption">
                <div>
                  <strong className="path-label" title={title}>
                    {title}
                  </strong>
                  <div className="muted tabular">
                    {formatDuration(to - from)} · MP4{clip.is_hdr ? ' · HDR → SDR' : ''}
                  </div>
                </div>
                {!!playable && !playing && !file && (
                  <button
                    type="button"
                    className="button"
                    disabled={!!busy}
                    onClick={() => void playSource()}
                  >
                    {playingSource ? <Pause size={14} /> : <Play size={14} />}
                    {playingSource ? 'Pause' : 'Play'}
                  </button>
                )}
                <button
                  type="button"
                  className={playable && !playing && !file ? 'capture-link' : 'button'}
                  disabled={!!busy}
                  title={
                    playing
                      ? 'Return to the clip'
                      : file
                        ? 'Play the exported file'
                        : 'Render once and reuse for Discord'
                  }
                  onClick={() => {
                    if (playing) setPlaying(false);
                    else void run('preview');
                  }}
                >
                  {playing ? (
                    <ArrowLeft size={14} />
                  ) : !playable || file ? (
                    <Play size={14} />
                  ) : null}
                  {playing ? 'Back' : file ? 'Play export' : 'Preview export'}
                </button>
              </div>
              {!playing &&
                track &&
                edit.facecam?.visible &&
                (cameraSample === null ? (
                  <span className="muted">No facecam in this range.</span>
                ) : (
                  sampleMs - firstMs >= 1000 &&
                  !atEnd && <span className="muted">Showing the first facecam frame.</span>
                ))}
            </div>
            <fieldset disabled={!!busy} className="share-controls">
              <div className="share-option">
                <div className="row-between">
                  <strong id="share-range-title">Range</strong>
                  {piece !== 'Custom' && (
                    <span className="tabular muted">
                      {formatClock(from)} – {formatClock(to)}
                    </span>
                  )}
                </div>
                <div className="segmented-control" role="group" aria-labelledby="share-range-title">
                  {ranges.map(({ name, ms }) => (
                    <button
                      type="button"
                      className="button"
                      aria-pressed={piece === name}
                      key={name}
                      onClick={() => range(length - ms, length, name)}
                    >
                      {name}
                    </button>
                  ))}
                  <button
                    type="button"
                    className="button"
                    aria-pressed={piece === 'Custom'}
                    onClick={() => setPiece('Custom')}
                  >
                    Custom
                  </button>
                </div>
                {piece === 'Custom' && (
                  <div className="share-sliders">
                    <label>
                      Start
                      <input
                        className="studio-range"
                        type="range"
                        min={0}
                        max={length}
                        step={1}
                        value={from}
                        onChange={(e) => range(Math.min(to - 200, Number(e.target.value)), to)}
                      />
                      <span>{(from / 1000).toFixed(1)}s</span>
                    </label>
                    <label>
                      End
                      <input
                        className="studio-range"
                        type="range"
                        min={0}
                        max={length}
                        step={1}
                        value={to}
                        onChange={(e) => range(from, Math.max(from + 200, Number(e.target.value)))}
                      />
                      <span>{(to / 1000).toFixed(1)}s</span>
                    </label>
                  </div>
                )}
              </div>
              <div className="share-option">
                <strong id="share-size-title">Size limit</strong>
                <div className="segmented-control" aria-labelledby="share-size-title" role="group">
                  {sizes.map((n) => (
                    <button
                      type="button"
                      className="button"
                      key={n}
                      aria-pressed={size === n}
                      onClick={() => {
                        setSize(n);
                        setPlaying(false);
                        setNote('');
                        setError('');
                        rememberDiscordSize(n);
                      }}
                    >
                      {n} MB
                    </button>
                  ))}
                </div>
              </div>
              <div className="share-option">
                {tracks.length > 1 && <strong>Audio</strong>}
                {!tracks.length && <span className="muted">No audio</span>}
                {mixActive ? (
                  <label>
                    <input
                      type="checkbox"
                      checked
                      onChange={() => {
                        const mix = tracks.find((t) => t.role === 'mix');
                        if (mix) setTrack(mix.index, false);
                      }}
                    />
                    Combined audio <span className="muted">Uncheck to pick tracks</span>
                  </label>
                ) : (
                  <div className="share-audio">
                    {tracks
                      .filter((t) => !hasMix || t.role !== 'mix')
                      .map((t) => {
                        const item = edit.tracks.find((x) => x.track_index === t.index);
                        return (
                          <label key={t.index}>
                            <input
                              type="checkbox"
                              disabled={!item}
                              checked={!!item && !item.muted}
                              onChange={(e) => setTrack(t.index, e.target.checked)}
                            />
                            {tracks.length === 1 ? 'Combined audio' : t.label}
                          </label>
                        );
                      })}
                  </div>
                )}
                {hasCaptions && (
                  <>
                    <label>
                      <input
                        type="checkbox"
                        checked={edit.burn_captions}
                        onChange={(e) => {
                          pauseSource();
                          setPlaying(false);
                          setNote('');
                          setError('');
                          setEdit({ ...edit, burn_captions: e.target.checked });
                        }}
                      />
                      Include captions
                    </label>
                    {hasExcludedSpeech(edit, tracks) && (
                      <span className="muted">Captions may show words from muted audio.</span>
                    )}
                  </>
                )}
              </div>
              {track && edit.facecam && (
                <FacecamControls
                  size={box}
                  editing={positioning}
                  onEdit={editCamera}
                  compact
                  disabled={!!busy}
                  value={edit.facecam}
                  error={camera.error}
                  onChange={changeCamera}
                />
              )}
            </fieldset>
          </>
        ) : (
          !error && (
            <div role="status" className="share-loading muted">
              Loading clip…
            </div>
          )
        )}
      </div>
      <footer className="share-bottom">
        {busy ? (
          <div className="share-progress">
            <div className="row-between">
              <span role="status">
                {exporter.stopping
                  ? 'Canceling…'
                  : busy + (percent === undefined ? '' : ' · ' + percent + '%')}
              </span>
              {exporter.running && (
                <button
                  className="button"
                  disabled={exporter.stopping}
                  onClick={() => void exporter.cancel()}
                >
                  Cancel
                </button>
              )}
            </div>
            <progress aria-label="Preparing export" max={100} value={percent} />
          </div>
        ) : (
          <>
            {(error || note || file) && (
              <div className="share-feedback">
                {error ? (
                  <div role="alert" className="selectable">
                    {error}
                  </div>
                ) : (
                  note && (
                    <span role="status">
                      <Check size={14} /> {note}
                    </span>
                  )
                )}
                {file && (
                  <button
                    className="capture-link"
                    onClick={() => void api.revealInFolder(file).catch((e) => setError(String(e)))}
                  >
                    <FolderOpen size={13} /> Show file
                  </button>
                )}
              </div>
            )}
            <div className="share-actions">
              <button
                className="button button-quiet"
                onClick={() => {
                  close();
                  openClipInEditor(clip.id);
                }}
              >
                <Pencil size={13} /> Open editor
              </button>
              <button className="button" disabled={!edit} onClick={() => void run('save')}>
                <Download size={14} /> Save a copy
              </button>
              <button
                className="button button-primary"
                disabled={!edit}
                onClick={() => void run('copy')}
              >
                <Clipboard size={14} /> {file && copyAttempted ? 'Copy again' : 'Copy for Discord'}
              </button>
            </div>
          </>
        )}
      </footer>
    </dialog>
  );
}
