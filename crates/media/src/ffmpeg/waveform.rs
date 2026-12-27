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
                .is_some_and(|t| t.elapsed() < Duration::from_millis(100))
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

pub fn prepare_editor_audio(
    input: &Path,
    stems: &[ClipTrackMeta],
    dir: &Path,
    duration_ms: i64,
    cancel: Option<&AtomicBool>,
    report: impl Fn(Vec<f32>) + Send + Sync + 'static,
) -> Result<Vec<AudioPreviewStem>, MediaError> {
    let meta = fs::metadata(input)?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    let prefix = format!("s{}_{duration_ms}_{modified}_", meta.len());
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
    let result = prepare_stems(input, stems, dir, &prefix, cancel, Some(&mut preview));
    // Single-track media, already cached stems or an exotic codec which
    // needed a retry. A waveform error doesn't disable the mixer.
    if !preview.ready && !matches!(result, Err(MediaError::TimedOut(_))) {
        let _ = preview.extract(input, &[], cancel);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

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
