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
        if cells.len() >= expected || cells.len() < expected.div_ceil(BARS) {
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
}

impl Preview {
    fn cached(&self) -> Option<Vec<f32>> {
        let mut bytes = Vec::new();
        fs::File::open(&self.path)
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
        let peaks = waveform_pass(input, 0, BARS, cancel, stems, Some(progress))?;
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
    let meta = fs::metadata(input)?;
    let modified = meta
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    Ok(format!("s{}_{duration_ms}_{modified}_", meta.len()))
}

// An optional, short-lived copy of the AAC packets, written during capture
// finalization. Keep inputs flat so the recorder never walks the mixer cache.
const INPUT_BUDGET: u64 = 128 * 1024 * 1024;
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
            || !name.ends_with("_v1.mp4")
            || !file.file_type().is_ok_and(|t| t.is_file())
        {
            continue;
        }
        if let Some(key) = removing {
            if name.starts_with(key) {
                let _ = fs::remove_file(file.path());
            }
        } else if let Ok(meta) = file.metadata() {
            size = size.saturating_add(meta.len());
            inputs.push((meta.modified().ok(), file.path(), meta.len()));
        }
    }
    if size > INPUT_BUDGET {
        inputs.sort_by_key(|item| item.0);
        for (_, path, len) in inputs {
            if size <= INPUT_BUDGET {
                break;
            }
            if fs::remove_file(path).is_ok() {
                size = size.saturating_sub(len);
            }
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

pub fn cache_editor_input(temp: &Path, dir: &Path, video: &Path, duration_ms: i64) {
    let Ok(prefix) = cache_prefix(video, duration_ms) else {
        return;
    };
    let Some(target) = input_path(dir, &prefix) else {
        return;
    };
    if temp.parent() != dir.parent() || duration_ms <= 0 {
        return;
    }
    // The muxer stops the optional output at 32 MiB. Never consume
    // anything that could have hit that limit or a canceled write.
    if fs::symlink_metadata(temp)
        .is_ok_and(|m| m.is_file() && (1024..30 * 1024 * 1024).contains(&m.len()))
        && fs::rename(temp, target).is_ok()
    {
        if let Some(root) = dir.parent() {
            clean_inputs(root, None);
        }
    }
}

pub fn prepare_editor_audio(
    input: &Path,
    stems: &[ClipTrackMeta],
    dir: &Path,
    duration_ms: i64,
    cancel: Option<&AtomicBool>,
    report: impl Fn(Vec<f32>) + Send + Sync + 'static,
) -> Result<Vec<AudioPreviewStem>, MediaError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(MediaError::Cancelled);
    }
    let prefix = cache_prefix(input, duration_ms)?;
    let mut preview = Preview {
        path: dir.join(format!("{prefix}mix-v1.peaks")),
        samples: duration_ms.clamp(0, 86_400_000) as usize * 4,
        report: Arc::new(report),
        ready: false,
    };
    if let Some(peaks) = preview.cached() {
        (preview.report)(peaks);
        preview.ready = true;
    }
    // Include single-track clips in the same cache and eviction policy.
    if stems.is_empty() && !preview.ready {
        let _ = fs::create_dir_all(dir);
    }
    // Avoid reading the entire interleaved video from a slower drive
    // alongside playback. Old clips and evicted inputs use the original.
    let packed =
        input_path(dir, &prefix).filter(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_file()));
    if packed.is_some() {
        // The compact input finishes quickly. Paint the whole waveform
        // together instead of progressively rescaling it while it fills in.
        preview.samples = 0;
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
            let _ = fs::remove_file(path);
            if result.is_err() {
                preview.samples = duration_ms.clamp(0, 86_400_000) as usize * 4;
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
            ready: false,
        };
        for bad in [vec![0; BARS], vec![0; BARS * 4 + 1], vec![255; BARS * 4]] {
            fs::write(&preview.path, bad).unwrap();
            assert!(preview.cached().is_none());
        }
        fs::write(&preview.path, vec![0; BARS * 4]).unwrap();
        assert_eq!(preview.cached().unwrap().len(), BARS);
    }
}
