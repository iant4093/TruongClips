import React, { useEffect, useMemo, useRef, useState } from 'react';
import { listen } from '@tauri-apps/api/event';
import {
  ArrowLeft,
  Bookmark,
  Camera,
  Crop,
  Download,
  Image as ImageIcon,
  Repeat,
  Save,
  Scissors,
  Sparkles,
  Subtitles,
  Trash2,
  Volume2,
  VolumeX,
} from 'lucide-react';
import * as api from '../lib/tauri';
import { useStudioStore } from '../store/useStudioStore';
import type {
  BookmarkRecord,
  CaptionSegment,
  ClipEditPayload,
  ClipTrackMeta,
  CropPreset,
  ExportPreset,
  TrackEditSettings,
} from '../types/ipc';

function defaultEdit(durationMs: number, tracks: ClipTrackMeta[]): ClipEditPayload {
  return {
    trim_start_ms: 0,
    trim_end_ms: durationMs > 0 ? durationMs : null,
    middle_cuts: [],
    tracks: tracks.map((t) => ({
      track_index: t.index,
      volume: 1.0,
      muted: false,
      sync_offset_ms: 0,
      fade_in_ms: 0,
      fade_out_ms: 0,
      spot_mutes: [],
    })),
    crop: { preset: 'none', x: 0, y: 0, width: 1, height: 1, zoom: 1 },
    auto_normalize_lufs: null,
    ducking: {
      enabled: false,
      trigger_track_index: 3,
      target_track_index: 0,
      attenuation_db: -8,
    },
    hdr_to_sdr: false,
    burn_captions: false,
  };
}

function formatMs(ms: number): string {
  const s = Math.max(0, ms / 1000);
  const mins = Math.floor(s / 60);
  const rem = (s % 60).toFixed(1).padStart(4, '0');
  return `${mins}:${rem}`;
}

export const EditorView: React.FC = () => {
  const {
    clips,
    selectedClipId,
    whisperModels,
    config,
    setActiveView,
    refreshLibrary,
    pushToast,
  } = useStudioStore();

  const clip = useMemo(
    () => clips.find((c) => c.id === selectedClipId) ?? clips[0] ?? null,
    [clips, selectedClipId],
  );

  const tracks = useMemo<ClipTrackMeta[]>(() => {
    if (!clip) return [];
    try {
      const parsed = JSON.parse(clip.tracks_json) as ClipTrackMeta[];
      if (Array.isArray(parsed) && parsed.length > 0) return parsed;
    } catch {
      // fallback
    }
    return [
      {
        index: 0,
        role: 'game',
        label: 'Game Audio',
        codec: 'aac',
        sample_rate_hz: 48000,
        channels: 2,
      },
    ];
  }, [clip]);

  const videoRef = useRef<HTMLVideoElement | null>(null);
  const [currentMs, setCurrentMs] = useState(0);
  const [abLoop, setAbLoop] = useState(false);
  const [edit, setEdit] = useState<ClipEditPayload>(() =>
    defaultEdit(clip?.duration_ms ?? 0, tracks),
  );
  const [bookmarks, setBookmarks] = useState<BookmarkRecord[]>([]);
  const [bookmarkNote, setBookmarkNote] = useState('');
  const [captions, setCaptions] = useState<CaptionSegment[]>([]);
  const [selectedWhisperModel, setSelectedWhisperModel] = useState(
    config?.ai.whisper_model ?? 'small.en',
  );
  const [whisperDlPct, setWhisperDlPct] = useState<number | null>(null);
  const [waveform, setWaveform] = useState<number[]>([]);
  const [exportPreset, setExportPreset] = useState<ExportPreset>('discord10_mb');
  const [busyAction, setBusyAction] = useState<string | null>(null);

  useEffect(() => {
    if (!api.isTauriRuntime()) return;
    let unlisten: (() => void) | undefined;
    void listen<{ model_id: string; downloaded: number; total: number | null }>(
      'whisper-download-progress',
      (ev) => {
        if (ev.payload.total && ev.payload.total > 0) {
          setWhisperDlPct(Math.min(100, Math.round((ev.payload.downloaded / ev.payload.total) * 100)));
        }
      },
    ).then((fn) => {
      unlisten = fn;
    });
    return () => {
      unlisten?.();
    };
  }, []);

  // Sync primary track volume/mute live to the video preview element
  useEffect(() => {
    const v = videoRef.current;
    if (!v || edit.tracks.length === 0) return;
    const active = edit.tracks.filter((t) => !t.muted);
    if (active.length === 0) {
      v.muted = true;
    } else {
      v.muted = false;
      const avgVol = active.reduce((acc, t) => acc + t.volume, 0) / active.length;
      v.volume = Math.min(1, Math.max(0, avgVol));
    }
  }, [edit.tracks]);

  useEffect(() => {
    if (!clip) return;
    const base = defaultEdit(clip.duration_ms, tracks);
    setEdit(base);
    if (!api.isTauriRuntime()) return;

    void Promise.all([
      api.getClipEdit(clip.id).catch(() => null),
      api.listBookmarks(clip.id).catch(() => []),
      api.getTranscript(clip.id).catch(() => null),
      api.extractWaveform(clip.file_path, 0, 120).catch(() => []),
    ]).then(([savedEdit, bms, tr, peaks]) => {
      if (savedEdit) {
        try {
          const parsedTracks = JSON.parse(savedEdit.track_settings_json) as {
            tracks?: TrackEditSettings[];
            auto_normalize_lufs?: number | null;
            ducking?: ClipEditPayload['ducking'];
            hdr_to_sdr?: boolean;
            burn_captions?: boolean;
          };
          setEdit({
            trim_start_ms: savedEdit.trim_start_ms,
            trim_end_ms: savedEdit.trim_end_ms,
            middle_cuts: JSON.parse(savedEdit.middle_cuts_json),
            tracks: parsedTracks.tracks ?? base.tracks,
            crop: JSON.parse(savedEdit.crop_json),
            auto_normalize_lufs: parsedTracks.auto_normalize_lufs ?? null,
            ducking: parsedTracks.ducking ?? base.ducking,
            hdr_to_sdr: parsedTracks.hdr_to_sdr ?? false,
            burn_captions: parsedTracks.burn_captions ?? false,
          });
        } catch {
          setEdit(base);
        }
      }
      setBookmarks(bms);
      if (tr) {
        try {
          setCaptions(JSON.parse(tr.segments_json));
        } catch {
          setCaptions([]);
        }
      } else {
        setCaptions([]);
      }
      setWaveform(peaks);
    });
  }, [clip, tracks]);

  if (!clip) {
    return (
      <div className="view-content">
        <div className="empty-state">
          <Scissors size={28} />
          <div className="empty-state-title">Select a clip to edit</div>
          <div className="empty-state-description">
            Choose any clip from your Library to open the non-destructive multi-track timeline
            studio.
          </div>
          <button
            type="button"
            className="button button-primary"
            style={{ marginTop: 14 }}
            onClick={() => setActiveView('library')}
          >
            Back to Library
          </button>
        </div>
      </div>
    );
  }

  const maxDurationMs = Math.max(clip.duration_ms, 1000);
  const trimEnd = edit.trim_end_ms ?? maxDurationMs;

  const seekTo = (ms: number) => {
    setCurrentMs(ms);
    if (videoRef.current) {
      videoRef.current.currentTime = ms / 1000;
    }
  };

  const handleTimeUpdate = () => {
    const v = videoRef.current;
    if (!v) return;
    const ms = Math.round(v.currentTime * 1000);
    setCurrentMs(ms);
    // Skip middle cuts during preview
    for (const cut of edit.middle_cuts) {
      if (ms >= cut.start_ms && ms < cut.end_ms) {
        v.currentTime = cut.end_ms / 1000;
        return;
      }
    }
    if (abLoop && ms >= trimEnd) {
      v.currentTime = edit.trim_start_ms / 1000;
    }
  };

  const handleSaveNonDestructive = async () => {
    setBusyAction('saving');
    try {
      await api.saveClipEdit(clip.id, edit);
      pushToast('success', 'Non-destructive edits saved to SQLite (zero duplicate files).');
    } catch (err) {
      pushToast('error', String(err));
    } finally {
      setBusyAction(null);
    }
  };

  const handleAddBookmark = async () => {
    const note = bookmarkNote.trim() || `Moment at ${formatMs(currentMs)}`;
    try {
      const bm = await api.addBookmark(clip.id, currentMs, note);
      setBookmarks((prev) => [...prev, bm].sort((a, b) => a.timestamp_ms - b.timestamp_ms));
      setBookmarkNote('');
      pushToast('success', 'Bookmark saved and indexed in FTS5 search.');
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handleDeleteBookmark = async (id: string) => {
    try {
      await api.deleteBookmark(id);
      setBookmarks((prev) => prev.filter((b) => b.id !== id));
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handleAddMiddleCut = () => {
    const start = currentMs;
    const end = Math.min(trimEnd, currentMs + 2500);
    if (end <= start) return;
    setEdit((prev) => ({
      ...prev,
      middle_cuts: [...prev.middle_cuts, { start_ms: start, end_ms: end }],
    }));
  };

  const handleGrabFrame = async () => {
    const out = await api.pickSavePath('Save Lossless Frame Grab', `${clip.game_name}_frame.png`);
    if (!out) return;
    setBusyAction('grab');
    try {
      await api.grabFrame(clip.file_path, currentMs, out);
      pushToast('success', `Saved lossless frame grab to ${out}`);
    } catch (err) {
      pushToast('error', String(err));
    } finally {
      setBusyAction(null);
    }
  };

  const handleSetCoverFrame = async () => {
    try {
      await api.setCoverFrame(clip.id, currentMs);
      pushToast('success', `Custom cover frame set at ${formatMs(currentMs)}.`);
      await refreshLibrary();
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handleReplaceOriginal = async () => {
    setBusyAction('replace');
    try {
      const msg = await api.replaceOriginalLosslessTrim(
        clip.id,
        edit,
        config?.export.smart_cut_default ?? true,
      );
      pushToast('success', msg);
      await refreshLibrary();
    } catch (err) {
      pushToast('error', String(err));
    } finally {
      setBusyAction(null);
    }
  };

  const handleExport = async () => {
    const ext =
      exportPreset === 'gif'
        ? 'gif'
        : exportPreset === 'animated_webp'
          ? 'webp'
          : exportPreset === 'audio_mp3'
            ? 'mp3'
            : exportPreset === 'audio_wav'
              ? 'wav'
              : 'mp4';
    const out = await api.pickSavePath(
      'Export Edited Clip',
      `${clip.game_name}_${exportPreset}.${ext}`,
    );
    if (!out) return;
    setBusyAction('export');
    try {
      await api.enqueueAndRunExport(clip.id, exportPreset, out, edit);
      pushToast('success', `Export completed: ${out}`);
      await refreshLibrary();
    } catch (err) {
      pushToast('error', `Export failed: ${String(err)}`);
    } finally {
      setBusyAction(null);
    }
  };

  const handleDownloadWhisperModel = async () => {
    setBusyAction('whisper-dl');
    setWhisperDlPct(0);
    try {
      await api.downloadWhisperModel(selectedWhisperModel);
      pushToast('success', `Downloaded Whisper model '${selectedWhisperModel}' locally.`);
      await useStudioStore.getState().hydrate();
    } catch (err) {
      pushToast('error', `Model download failed: ${String(err)}`);
    } finally {
      setBusyAction(null);
      setWhisperDlPct(null);
    }
  };

  const handleGenerateCaptions = async () => {
    setBusyAction('whisper');
    try {
      const segs = await api.generateCaptions(clip.id, 0, selectedWhisperModel);
      setCaptions(segs);
      pushToast('success', `Generated ${segs.length} editable Whisper captions.`);
    } catch (err) {
      pushToast('error', String(err));
    } finally {
      setBusyAction(null);
    }
  };

  const handleSaveCaptions = async () => {
    try {
      await api.saveTranscript(clip.id, captions);
      pushToast('success', 'Captions saved and indexed for FTS5 search.');
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const updateTrack = (idx: number, patch: Partial<TrackEditSettings>) => {
    setEdit((prev) => ({
      ...prev,
      tracks: prev.tracks.map((t) => (t.track_index === idx ? { ...t, ...patch } : t)),
    }));
  };

  const cropPresets: Array<{ id: CropPreset; label: string }> = [
    { id: 'none', label: 'Original 16:9' },
    { id: 'zoom16x9', label: 'Zoom 16:9' },
    { id: 'vertical9x16_center', label: '9:16 Center' },
    { id: 'vertical9x16_left', label: '9:16 Left' },
    { id: 'vertical9x16_right', label: '9:16 Right' },
  ];

  return (
    <div className="view-content">
      <div className="view-header">
        <div className="row" style={{ gap: 10 }}>
          <button
            type="button"
            className="button button-quiet"
            onClick={() => setActiveView('library')}
          >
            <ArrowLeft size={14} /> Library
          </button>
          <div>
            <h2>{clip.game_name}</h2>
            <div className="view-subtitle mono">{clip.file_path}</div>
          </div>
        </div>
        <div className="view-actions">
          <button
            type="button"
            className="button"
            disabled={busyAction !== null}
            onClick={() => void handleGrabFrame()}
          >
            <Camera size={14} /> Frame Grab
          </button>
          <button type="button" className="button" onClick={() => void handleSetCoverFrame()}>
            <ImageIcon size={14} /> Set Cover
          </button>
          <button
            type="button"
            className="button"
            disabled={busyAction !== null}
            onClick={() => void handleReplaceOriginal()}
          >
            <Scissors size={14} /> Replace Original (Smart Cut)
          </button>
          <button
            type="button"
            className="button button-primary"
            disabled={busyAction !== null}
            onClick={() => void handleSaveNonDestructive()}
          >
            <Save size={14} /> Save Edits
          </button>
        </div>
      </div>

      {/* Video Stage */}
      <div className="card" style={{ marginBottom: 14 }}>
        <div
          style={{
            position: 'relative',
            background: 'var(--surface-stage)',
            aspectRatio: '16 / 9',
            maxHeight: 420,
            margin: '0 auto',
            display: 'flex',
            alignItems: 'center',
            justifyContent: 'center',
          }}
        >
          <video
            ref={videoRef}
            src={api.toAssetUrl(clip.file_path)}
            controls
            onTimeUpdate={handleTimeUpdate}
            style={{ width: '100%', height: '100%', objectFit: 'contain' }}
          />
          {edit.crop.preset.startsWith('vertical9x16') && (
            <div
              style={{
                position: 'absolute',
                top: 0,
                bottom: 0,
                width: '31.6%',
                left:
                  edit.crop.preset === 'vertical9x16_left'
                    ? '0%'
                    : edit.crop.preset === 'vertical9x16_right'
                      ? '68.4%'
                      : '34.2%',
                border: '2px dashed #ededed',
                pointerEvents: 'none',
              }}
            />
          )}
        </div>

        {/* Non-Destructive Timeline & Waveform */}
        <div className="card-body stack-md">
          <div className="row-between">
            <div className="row" style={{ gap: 8 }}>
              <span className="badge tabular">Playhead {formatMs(currentMs)}</span>
              <span className="badge tabular">
                Trim {formatMs(edit.trim_start_ms)} – {formatMs(trimEnd)}
              </span>
              <span className="badge tabular">{edit.middle_cuts.length} middle-cuts</span>
            </div>
            <div className="row" style={{ gap: 6 }}>
              <button
                type="button"
                className={`button ${abLoop ? 'button-primary' : ''}`}
                onClick={() => setAbLoop((v) => !v)}
              >
                <Repeat size={13} /> A/B Loop
              </button>
              <button type="button" className="button" onClick={handleAddMiddleCut}>
                <Scissors size={13} /> Snip 2.5s Dead Air
              </button>
            </div>
          </div>

          {/* Visual Waveform Bar */}
          <div
            style={{
              display: 'flex',
              alignItems: 'flex-end',
              gap: 2,
              height: 44,
              padding: '4px 6px',
              background: '#181818',
              borderRadius: 6,
              border: '1px solid var(--border-subtle)',
            }}
          >
            {(waveform.length > 0 ? waveform : Array.from({ length: 80 }, () => 0.25)).map(
              (amp, i) => (
                <div
                  key={i}
                  style={{
                    flex: 1,
                    height: `${Math.max(10, Math.round(amp * 100))}%`,
                    background: '#7b7b7b',
                    borderRadius: 1,
                  }}
                />
              ),
            )}
          </div>

          <div className="grid-2">
            <label className="settings-field" style={{ marginBottom: 0 }}>
              <span>Trim Start ({formatMs(edit.trim_start_ms)})</span>
              <input
                type="range"
                min={0}
                max={Math.max(0, trimEnd - 250)}
                step={50}
                value={edit.trim_start_ms}
                onChange={(e) => {
                  const val = Number(e.target.value);
                  setEdit((prev) => ({ ...prev, trim_start_ms: val }));
                  seekTo(val);
                }}
              />
            </label>
            <label className="settings-field" style={{ marginBottom: 0 }}>
              <span>Trim End ({formatMs(trimEnd)})</span>
              <input
                type="range"
                min={edit.trim_start_ms + 250}
                max={maxDurationMs}
                step={50}
                value={trimEnd}
                onChange={(e) =>
                  setEdit((prev) => ({ ...prev, trim_end_ms: Number(e.target.value) }))
                }
              />
            </label>
          </div>
        </div>
      </div>

      {/* Multi-Track Mixer + Crop/Export Grid */}
      <div className="grid-2" style={{ marginBottom: 14 }}>
        <div className="card">
          <div className="card-body stack-md">
            <div className="row-between">
              <strong>Multi-Track Audio Mixer</strong>
              <label className="row muted" style={{ gap: 6, cursor: 'pointer' }}>
                <input
                  type="checkbox"
                  checked={edit.auto_normalize_lufs !== null}
                  onChange={(e) =>
                    setEdit((prev) => ({
                      ...prev,
                      auto_normalize_lufs: e.target.checked ? -14.0 : null,
                    }))
                  }
                />
                Normalize -14 LUFS
              </label>
            </div>

            {edit.tracks.map((trk) => {
              const meta = tracks.find((t) => t.index === trk.track_index);
              return (
                <div
                  key={trk.track_index}
                  className="panel"
                  style={{ padding: 10, background: '#1c1c1c' }}
                >
                  <div className="row-between" style={{ marginBottom: 6 }}>
                    <span style={{ fontWeight: 500 }}>
                      {meta?.label ?? `Track ${trk.track_index + 1}`}
                    </span>
                    <div className="row" style={{ gap: 6 }}>
                      <span className="muted tabular">{Math.round(trk.volume * 100)}%</span>
                      <button
                        type="button"
                        className="icon-button"
                        onClick={() => updateTrack(trk.track_index, { muted: !trk.muted })}
                        aria-label="Mute track"
                      >
                        {trk.muted ? <VolumeX size={13} /> : <Volume2 size={13} />}
                      </button>
                    </div>
                  </div>
                  <input
                    type="range"
                    min={0}
                    max={2}
                    step={0.05}
                    value={trk.volume}
                    style={{ width: '100%' }}
                    onChange={(e) =>
                      updateTrack(trk.track_index, { volume: Number(e.target.value) })
                    }
                  />
                  <div className="row-between muted" style={{ marginTop: 6, fontSize: 11 }}>
                    <label className="row" style={{ gap: 4 }}>
                      Sync Nudge (ms):
                      <input
                        type="number"
                        className="text-input"
                        style={{ width: 72, minHeight: 24, padding: '2px 6px', fontSize: 11 }}
                        value={trk.sync_offset_ms}
                        onChange={(e) =>
                          updateTrack(trk.track_index, { sync_offset_ms: Number(e.target.value) })
                        }
                      />
                    </label>
                    <button
                      type="button"
                      className="button button-quiet"
                      style={{ minHeight: 24, padding: '2px 8px', fontSize: 11 }}
                      onClick={() =>
                        updateTrack(trk.track_index, {
                          spot_mutes: [
                            ...trk.spot_mutes,
                            { start_ms: currentMs, end_ms: currentMs + 1500 },
                          ],
                        })
                      }
                    >
                      Spot-Mute 1.5s ({trk.spot_mutes.length})
                    </button>
                  </div>
                </div>
              );
            })}

            <label className="toggle-row" style={{ marginBottom: 0 }}>
              <div>
                <div>Audio Ducking (Mic → Game)</div>
                <div className="toggle-description">Attenuate game audio by -8 dB while talking</div>
              </div>
              <input
                type="checkbox"
                className="toggle-switch"
                checked={edit.ducking.enabled}
                onChange={(e) =>
                  setEdit((prev) => ({
                    ...prev,
                    ducking: { ...prev.ducking, enabled: e.target.checked },
                  }))
                }
              />
            </label>
          </div>
        </div>

        <div className="card">
          <div className="card-body stack-md">
            <div className="row" style={{ gap: 6 }}>
              <Crop size={14} />
              <strong>Crop Presets &amp; Fast Export</strong>
            </div>

            <div className="segmented-control">
              {cropPresets.map((p) => (
                <button
                  key={p.id}
                  type="button"
                  className="button"
                  aria-pressed={edit.crop.preset === p.id}
                  onClick={() =>
                    setEdit((prev) => ({
                      ...prev,
                      crop: { ...prev.crop, preset: p.id },
                    }))
                  }
                >
                  {p.label}
                </button>
              ))}
            </div>

            <label className="toggle-row" style={{ marginBottom: 0 }}>
              <div>
                <div>One-Click HDR-to-SDR Tonemapping</div>
                <div className="toggle-description">Hable PQ/HLG → Rec.709 for Discord &amp; web</div>
              </div>
              <input
                type="checkbox"
                className="toggle-switch"
                checked={edit.hdr_to_sdr}
                onChange={(e) => setEdit((prev) => ({ ...prev, hdr_to_sdr: e.target.checked }))}
              />
            </label>

            <label className="toggle-row" style={{ marginBottom: 0 }}>
              <div>
                <div>Burn Editable Captions into Export</div>
                <div className="toggle-description">Renders Whisper SRT captions onto video</div>
              </div>
              <input
                type="checkbox"
                className="toggle-switch"
                checked={edit.burn_captions}
                onChange={(e) =>
                  setEdit((prev) => ({ ...prev, burn_captions: e.target.checked }))
                }
              />
            </label>

            <div className="settings-field" style={{ marginBottom: 0 }}>
              <span>Export Preset (AV1-First Discord + Soundboard + GIF)</span>
              <div className="segmented-control">
                {(
                  [
                    ['discord10_mb', 'Discord 10 MB'],
                    ['discord25_mb', '25 MB'],
                    ['discord50_mb', '50 MB'],
                    ['gif', 'GIF'],
                    ['animated_webp', 'WebP'],
                    ['audio_mp3', 'MP3'],
                    ['audio_wav', 'WAV'],
                  ] as Array<[ExportPreset, string]>
                ).map(([id, label]) => (
                  <button
                    key={id}
                    type="button"
                    className="button"
                    aria-pressed={exportPreset === id}
                    onClick={() => setExportPreset(id)}
                  >
                    {label}
                  </button>
                ))}
              </div>
            </div>

            <button
              type="button"
              className="button button-primary"
              disabled={busyAction !== null}
              onClick={() => void handleExport()}
            >
              <Download size={14} /> {busyAction === 'export' ? 'Exporting…' : 'Export Clip'}
            </button>
          </div>
        </div>
      </div>

      {/* Bookmarks & Offline Whisper Captions */}
      <div className="grid-2">
        <div className="card">
          <div className="card-body stack-md">
            <div className="row" style={{ gap: 6 }}>
              <Bookmark size={14} />
              <strong>Timestamp Bookmarks ({bookmarks.length})</strong>
            </div>
            <div className="row" style={{ gap: 6 }}>
              <input
                type="text"
                className="text-input"
                placeholder={`Add note at ${formatMs(currentMs)}…`}
                value={bookmarkNote}
                onChange={(e) => setBookmarkNote(e.target.value)}
              />
              <button type="button" className="button" onClick={() => void handleAddBookmark()}>
                Add
              </button>
            </div>
            <div className="stack">
              {bookmarks.map((bm) => (
                <div key={bm.id} className="row-between" style={{ padding: '4px 0' }}>
                  <button
                    type="button"
                    className="button button-quiet"
                    onClick={() => seekTo(bm.timestamp_ms)}
                  >
                    <span className="badge tabular">{formatMs(bm.timestamp_ms)}</span>
                    <span>{bm.note}</span>
                  </button>
                  <button
                    type="button"
                    className="icon-button"
                    onClick={() => void handleDeleteBookmark(bm.id)}
                  >
                    <Trash2 size={12} />
                  </button>
                </div>
              ))}
            </div>
          </div>
        </div>

        <div className="card">
          <div className="card-body stack-md">
            <div className="row-between">
              <div className="row" style={{ gap: 6 }}>
                <Subtitles size={14} />
                <strong>Offline Whisper Captions</strong>
              </div>
              <div className="row" style={{ gap: 6 }}>
                <select
                  className="text-input"
                  style={{ width: 150, minHeight: 28, padding: '2px 6px', fontSize: 12 }}
                  value={selectedWhisperModel}
                  onChange={(e) => setSelectedWhisperModel(e.target.value)}
                >
                  {(whisperModels.length > 0
                    ? whisperModels
                    : [{ id: 'small.en', label: 'Small (EN)', installed: false }]
                  ).map((m) => (
                    <option key={m.id} value={m.id}>
                      {m.id}
                      {'installed' in m && m.installed ? ' ✓' : ''}
                    </option>
                  ))}
                </select>
                {!whisperModels.find((m) => m.id === selectedWhisperModel)?.installed && (
                  <button
                    type="button"
                    className="button"
                    disabled={busyAction !== null}
                    onClick={() => void handleDownloadWhisperModel()}
                  >
                    <Download size={13} />{' '}
                    {whisperDlPct !== null ? `${whisperDlPct}%` : 'Download'}
                  </button>
                )}
                <button
                  type="button"
                  className="button button-primary"
                  disabled={busyAction !== null}
                  onClick={() => void handleGenerateCaptions()}
                >
                  <Sparkles size={13} />{' '}
                  {busyAction === 'whisper' ? 'Transcribing…' : 'Generate'}
                </button>
              </div>
            </div>

            {captions.length === 0 ? (
              <div className="muted">
                On-demand local Whisper transcription runs only when clicked. Captions are editable,
                burnable on export, and indexed in FTS5.
              </div>
            ) : (
              <div className="stack">
                {captions.map((seg, i) => (
                  <div key={seg.id} className="row" style={{ gap: 6 }}>
                    <span className="badge tabular">{formatMs(seg.start_ms)}</span>
                    <input
                      type="text"
                      className="text-input"
                      value={seg.text}
                      onChange={(e) => {
                        const text = e.target.value;
                        setCaptions((prev) =>
                          prev.map((item, idx) => (idx === i ? { ...item, text } : item)),
                        );
                      }}
                    />
                  </div>
                ))}
                <button type="button" className="button" onClick={() => void handleSaveCaptions()}>
                  Save Edited Captions
                </button>
              </div>
            )}
          </div>
        </div>
      </div>
    </div>
  );
};
