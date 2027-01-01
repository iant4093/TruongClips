//! Stream the first visible waveform bars while the audio preview is
//! being made. Store only complete peaks beside the existing audio cache.
use super::*;
use std::sync::Arc;

const BARS: usize = 480;
type Sink = Arc<dyn Fn(Vec<f32>) + Send + Sync>;

#[derive(Clone)]
pub(super) struct Progress {
    samples: usize,
    last: Option<Instant>,
    report: Sink,
    pub(super) use_mp4_header: bool,
}

impl Progress {
    pub(super) fn update(&mut self, cells: &[f32], stride: usize) {
        if self.samples == 0
            || self
                .last
                .is_some_and(|t| t.elapsed() < Duration::from_millis(250))
        {
            return;
        }
        let expected = self.samples.div_ceil(stride);
        // A single bar can sit under the playhead. Paint a visible group
        // on the first update, waiting at most another half second of PCM.
        let one = expected.div_ceil(BARS);
        let first = (4 * one).min(2000usize.div_ceil(stride)).max(one);
        if cells.len() >= expected || cells.len() < first {
            return;
        }
        (self.report)(waveform_buckets(cells, expected, BARS));
        self.last = Some(Instant::now());
    }
}

pub(super) struct Preview {
    path: PathBuf,
    samples: usize,
    report: Sink,
    pub(super) ready: bool,
    scan: Option<(u16, u128)>,
}

impl Preview {
    // Only the native playback session can issue a reader. Construct a
    // loopback address from numbers, never from a caller-supplied URL.
    pub(super) fn stream_args(&self, args: &[String]) -> Option<Vec<String>> {
        let (port, id) = self.scan?;
        let mut streamed = if args.is_empty() {
            vec![
                "-v".to_string(),
                "error".into(),
                "-nostats".into(),
                "-i".into(),
                String::new(),
            ]
        } else {
            args.to_vec()
        };
        let pos = streamed.iter().position(|arg| arg == "-i")?;
        streamed.splice(
            pos..pos + 2,
            [
                "-protocol_whitelist".into(),
                "http,tcp".into(),
                "-http_proxy".into(),
                String::new(),
                "-f".into(),
                "mov".into(),
                "-i".into(),
                format!("http://127.0.0.1:{port}/{id:032x}"),
            ],
        );
        Some(streamed)
    }

    fn cached(path: &Path) -> Option<Vec<f32>> {
        if !fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
            return None;
        }
        let mut bytes = Vec::new();
        fs::File::open(path)
            .ok()?
            .take((4 * BARS + 1) as u64)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() != 4 * BARS {
            return None;
        }
        let peaks: Vec<_> = bytes
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        peaks
            .iter()
            .all(|x| (0.0..=1.0).contains(x))
            .then_some(peaks)
    }

    pub(super) fn extract(
        &mut self,
        input: &Path,
        stems: &[String],
        cancel: Option<&AtomicBool>,
    ) -> Result<(), MediaError> {
        let progress = Progress {
            samples: self.samples,
            last: None,
            report: self.report.clone(),
            use_mp4_header: input
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4")),
        };
        let run =
            |args: &[String]| waveform_pass(input, 0, BARS, cancel, args, Some(progress.clone()));
        let peaks = match self.stream_args(stems) {
            Some(args) => match run(&args) {
                // A media tool without local HTTP support must still work.
                Err(MediaError::CommandFailed { .. }) => run(stems)?,
                result => result?,
            },
            None => run(stems)?,
        };
        if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(MediaError::Cancelled);
        }
        let bytes: Vec<_> = peaks.iter().flat_map(|v| v.to_le_bytes()).collect();
        (self.report)(peaks);
        self.ready = true;
        // A full preview cache must never prevent playback.
        let tmp = self.path.with_extension(format!(
            "{}.{}.tmp",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        if fs::write(&tmp, bytes)
            .and_then(|_| fs::rename(&tmp, &self.path))
            .is_err()
        {
            let _ = fs::remove_file(tmp);
        }
        Ok(())
    }
}

fn cache_prefix(input: &Path, duration_ms: i64) -> std::io::Result<String> {
    let revision = truongclips_core::media_revision::at(input)?;
    Ok(format!("s{revision}_{duration_ms}_"))
}

// An optional, short-lived copy of the AAC packets, written during capture
// finalization. Keep inputs flat so the recorder never walks the mixer cache.
const INPUT_BUDGET: u64 = 128 * 1024 * 1024;
// At 1,920 bytes each, 256 unopened clip waveforms cost under 0.5 MiB.
const WARM_LIMIT: usize = 256;
pub const STEM_BUDGET: u64 = 384 * 1024 * 1024;

fn input_key(dir: &Path) -> Option<String> {
    let id = dir.file_name()?.to_str()?;
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some(format!("audio-{id}."))
}

fn input_path(dir: &Path, prefix: &str) -> Option<PathBuf> {
    let root = dir.parent()?;
    if root.file_name()? != "audio_stems" {
        return None;
    }
    Some(root.join(format!("{}{prefix}v1.mp4", input_key(dir)?)))
}

/// Check the small local cache before scheduling an expensive scan of the video.
pub fn editor_audio_cache(input: &Path, dir: &Path, duration_ms: i64) -> (Option<Vec<f32>>, bool) {
    let Ok(prefix) = cache_prefix(input, duration_ms) else {
        return (None, false);
    };
    let packed = input_path(dir, &prefix);
    let peaks = Preview::cached(&dir.join(format!("{prefix}mix-v1.peaks")))
        .or_else(|| Preview::cached(&packed.as_ref()?.with_extension("peaks")));
    let compact =
        packed.is_some_and(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_file() && m.len() > 0));
    (peaks, compact)
}

fn remove_input(path: &Path) -> bool {
    if fs::remove_file(path).is_err() {
        return false;
    }
    let _ = fs::remove_file(path.with_extension("peaks"));
    true
}

fn clean_inputs(root: &Path, removing: Option<&str>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut inputs = Vec::new();
    let mut size = 0u64;
    for file in entries.flatten() {
        let name = file.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("audio-")
            || !(name.ends_with("_v1.mp4") || (removing.is_some() && name.ends_with("_v1.peaks")))
            || !file.file_type().is_ok_and(|t| t.is_file())
        {
            continue;
        }
        if let Some(key) = removing {
            if name.starts_with(key) {
                let _ = fs::remove_file(file.path());
            }
        } else if let Ok(meta) = file.metadata() {
            // Include space for the optional waveform before it exists.
            let len = meta.len().saturating_add((4 * BARS) as u64);
            size = size.saturating_add(len);
            inputs.push((meta.modified().ok(), file.path(), len));
        }
    }
    if size > INPUT_BUDGET {
        inputs.sort_by_key(|item| item.0);
        for (_, path, len) in inputs {
            if size <= INPUT_BUDGET {
                break;
            }
            // Evict the larger audio packets independently of the tiny timeline.
            if fs::remove_file(&path).is_ok() {
                size = size.saturating_sub(len);
            }
        }
    }
}

// Run only on the idle preparation worker, never on the replay save path.
fn trim_warm_peaks(root: &Path, cancel: &AtomicBool) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut peaks = Vec::new();
    for file in entries.flatten() {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let name = file.file_name();
        if name
            .to_str()
            .is_some_and(|s| s.starts_with("audio-") && s.ends_with("_v1.peaks"))
        {
            if let Ok(meta) = file.metadata() {
                if meta.is_file() {
                    peaks.push((meta.modified().ok(), file.path()));
                }
            }
        }
    }
    if peaks.len() > WARM_LIMIT {
        peaks.sort_by_key(|entry| entry.0);
        for (_, path) in peaks.iter().take(peaks.len() - WARM_LIMIT) {
            if cancel.load(Ordering::Acquire) {
                return;
            }
            let _ = fs::remove_file(path);
        }
    }
}

pub fn discard_editor_input(dir: &Path) {
    if let (Some(root), Some(key)) = (dir.parent(), input_key(dir)) {
        if root.file_name().is_some_and(|n| n == "audio_stems") {
            clean_inputs(root, Some(&key));
        }
    }
}

/// Idle work on a bounded local cache only. Never fall back to reading
/// the original recording here. Keep the warm peaks with their compact
/// input so unopened clips do not accumulate mixer directories.
#[derive(Debug)]
pub struct CachedMix {
    packed: PathBuf,
}

impl CachedMix {
    pub fn prepare(&self, cancel: &AtomicBool) {
        let Some(root) = self.packed.parent() else {
            return;
        };
        let path = self.packed.with_extension("peaks");
        if cancel.load(Ordering::Acquire)
            || !fs::symlink_metadata(root).is_ok_and(|m| m.is_dir())
            || !fs::symlink_metadata(&self.packed)
                .is_ok_and(|m| m.is_file() && (1024..30 * 1024 * 1024).contains(&m.len()))
            || Preview::cached(&path).is_some()
        {
            return;
        }
        let mut preview = Preview {
            path,
            samples: 0,
            report: Arc::new(|_| {}),
            ready: false,
            scan: None,
        };
        let _ = preview.extract(&self.packed, &[], Some(cancel));
        // A simultaneous deletion, mixer request or eviction wins.
        if !self.packed.is_file() {
            let _ = fs::remove_file(preview.path);
        } else if preview.ready && !cancel.load(Ordering::Acquire) {
            trim_warm_peaks(root, cancel);
        }
    }
}

pub fn cache_editor_input(
    temp: &Path,
    dir: &Path,
    video: &Path,
    duration_ms: i64,
) -> Option<CachedMix> {
    let prefix = cache_prefix(video, duration_ms).ok()?;
    let target = input_path(dir, &prefix)?;
    if temp.parent() != dir.parent() || duration_ms <= 0 {
        return None;
    }
    // The muxer stops the optional output at 32 MiB. Never consume
    // anything that could have hit that limit or a canceled write.
    if fs::symlink_metadata(temp)
        .is_ok_and(|m| m.is_file() && (1024..30 * 1024 * 1024).contains(&m.len()))
        && fs::rename(temp, &target).is_ok()
    {
        clean_inputs(dir.parent()?, None);
        return Some(CachedMix { packed: target });
    }
    None
}

pub fn prepare_editor_audio(
    input: &Path,
    stems: &[ClipTrackMeta],
    dir: &Path,
    duration_ms: i64,
    cancel: Option<&AtomicBool>,
    report: impl Fn(Vec<f32>) + Send + Sync + 'static,
) -> Result<Vec<AudioPreviewStem>, MediaError> {
    prepare_prioritized_audio(input, stems, dir, duration_ms, cancel, report, None)
}

pub fn prepare_prioritized_audio(
    input: &Path,
    stems: &[ClipTrackMeta],
    dir: &Path,
    duration_ms: i64,
    cancel: Option<&AtomicBool>,
    report: impl Fn(Vec<f32>) + Send + Sync + 'static,
    scan: Option<(u16, u128)>,
) -> Result<Vec<AudioPreviewStem>, MediaError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(MediaError::Cancelled);
    }
    let prefix = cache_prefix(input, duration_ms)?;
    let mut preview = Preview {
        path: dir.join(format!("{prefix}mix-v1.peaks")),
        samples: duration_ms.clamp(0, 86_400_000) as usize * 4,
        report: Arc::new(report),
        scan,
        ready: false,
    };
    let packed = input_path(dir, &prefix);
    // A user opening the mixer now owns a regular cache entry. Move any
    // prepared waveform into it before consuming the temporary tracks.
    if let Some(input) = &packed {
        let ready = input.with_extension("peaks");
        if fs::symlink_metadata(&ready).is_ok_and(|m| m.is_file()) {
            let _ = fs::create_dir_all(dir);
            let _ = fs::rename(ready, &preview.path);
        }
    }
    let packed = packed.filter(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_file()));
    if let Some(peaks) = Preview::cached(&preview.path) {
        (preview.report)(peaks);
        preview.ready = true;
    }
    // Include single-track clips in the same cache and eviction policy.
    if stems.is_empty() && !preview.ready {
        let _ = fs::create_dir_all(dir);
    }
    // Avoid reading the entire interleaved video from a slower drive
    // alongside playback. Old clips and evicted inputs use the original.
    if packed.is_some() {
        // The compact input finishes quickly. Paint the whole waveform
        // together instead of progressively rescaling it while it fills in.
        preview.samples = 0;
        preview.scan = None;
    }
    let source = packed.as_deref().unwrap_or(input);
    let mut result = prepare_stems(source, stems, dir, &prefix, cancel, Some(&mut preview));
    if let Some(path) = packed.as_ref() {
        if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(MediaError::Cancelled);
        }
        if !preview.ready && result.is_ok() {
            let _ = preview.extract(path, &[], cancel);
        }
        if !cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            remove_input(path);
            if result.is_err() {
                preview.samples = duration_ms.clamp(0, 86_400_000) as usize * 4;
                preview.scan = scan;
                result = prepare_stems(input, stems, dir, &prefix, cancel, Some(&mut preview));
            }
        }
    }
    // Single-track media, already cached stems or an exotic codec which
    // needed a retry. A waveform error doesn't disable the mixer.
    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(MediaError::Cancelled);
    }
    if !preview.ready && !matches!(result, Err(MediaError::TimedOut(_) | MediaError::Cancelled)) {
        let _ = preview.extract(input, &[], cancel);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_input_belongs_to_one_file_version_and_is_discarded_with_the_clip() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("audio_stems");
        fs::create_dir(&root).unwrap();
        let video = tmp.path().join("fixture.mp4");
        fs::write(&video, b"v1").unwrap();
        let staged = root.join("tmp");
        for id in ["one", "one-more"] {
            fs::write(&staged, vec![1; 2048]).unwrap();
            cache_editor_input(&staged, &root.join(id), &video, 8000);
            assert!(!staged.exists());
        }
        let name =
            |id: &str| input_path(&root.join(id), &cache_prefix(&video, 8000).unwrap()).unwrap();
        let one = name("one");
        let other = name("one-more");
        assert!(one.is_file() && other.is_file());
        fs::write(&video, b"replaced").unwrap();
        assert!(!name("one").exists());
        discard_editor_input(&root.join("one"));
        assert!(!one.exists());
        assert!(other.is_file());
    }

    #[test]
    fn evicted_audio_keeps_the_timeline_until_delete_or_replacement() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("audio_stems");
        fs::create_dir(&root).unwrap();
        let dir = root.join("one");
        let video = tmp.path().join("fixture.mp4");
        fs::write(&video, b"v1").unwrap();
        let packed = input_path(&dir, &cache_prefix(&video, 8000).unwrap()).unwrap();
        // Sparse, oversized input exercises the real eviction threshold.
        fs::File::create(&packed)
            .unwrap()
            .set_len(INPUT_BUDGET + 1)
            .unwrap();
        let peaks = packed.with_extension("peaks");
        fs::write(&peaks, [0u8; 4 * BARS]).unwrap();
        let expected = Some(vec![0.0; BARS]);
        clean_inputs(&root, None);
        assert!(!packed.exists());
        assert_eq!(editor_audio_cache(&video, &dir, 8000), (expected, false));
        fs::write(&video, b"v2-changed").unwrap();
        assert_eq!(editor_audio_cache(&video, &dir, 8000), (None, false));
        discard_editor_input(&dir);
        assert!(!peaks.exists());
    }

    #[test]
    fn peak_eviction_is_bounded_cancelable_and_ignores_user_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for i in 0..WARM_LIMIT + 2 {
            fs::write(root.join(format!("audio-{i}.key_v1.peaks")), b"test").unwrap();
        }
        let other = root.join("other_v1.peaks");
        fs::write(&other, b"other").unwrap();
        trim_warm_peaks(root, &AtomicBool::new(true));
        assert_eq!(fs::read_dir(root).unwrap().count(), WARM_LIMIT + 3);
        trim_warm_peaks(root, &AtomicBool::new(false));
        assert_eq!(fs::read_dir(root).unwrap().count(), WARM_LIMIT + 1);
        assert!(other.is_file());
    }

    #[test]
    fn canceled_editor_request_does_not_open_or_start_another_pass() {
        let flag = AtomicBool::new(true);
        let dir = tempfile::tempdir().unwrap();
        let result = prepare_editor_audio(
            &dir.path().join("not-opened.mp4"),
            &[],
            dir.path(),
            1000,
            Some(&flag),
            |_| panic!("unexpected callback"),
        );
        assert!(matches!(result, Err(MediaError::Cancelled)));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn streaming_bars_stay_at_their_time_until_the_end() {
        let cells = [0.5, 1., 0., 0., 0.2, 0.3, 0.75, 0.];
        assert_eq!(waveform_buckets(&cells[..5], 8, 4), [1., 0., -1., -1.]);
        assert_eq!(waveform_buckets(&cells, 8, 4), [1., 0., 0.3, 0.75]);
    }

    #[test]
    fn cached_peaks_must_be_complete_and_finite() {
        let dir = tempfile::tempdir().unwrap();
        let preview = Preview {
            path: dir.path().join("fixture.peaks"),
            samples: 1,
            report: Arc::new(|_| {}),
            scan: None,
            ready: false,
        };
        for bad in [vec![0; BARS], vec![0; BARS * 4 + 1], vec![255; BARS * 4]] {
            fs::write(&preview.path, bad).unwrap();
            assert!(Preview::cached(&preview.path).is_none());
        }
        fs::write(&preview.path, vec![0; BARS * 4]).unwrap();
        assert_eq!(Preview::cached(&preview.path).unwrap().len(), BARS);
    }
}
