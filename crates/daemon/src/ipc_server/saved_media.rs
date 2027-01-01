//! Freshly published files can be temporarily unreadable. Keep the camera
//! lease until we have a timeline and never index a synthetic zero-length clip.
use super::{BookmarkRows, NewClip};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use truongclips_media::ProbedClipInfo;

#[cfg(test)]
std::thread_local! {
    pub(super) static MISSED_PROBES: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

fn attempt(path: &Path, cancel: Option<&AtomicBool>) -> Option<ProbedClipInfo> {
    #[cfg(test)]
    if MISSED_PROBES.with(|n| n.replace(n.get().saturating_sub(1))) > 0 {
        return None;
    }
    truongclips_media::ffmpeg::probe_fresh_capture(path, cancel).ok()
}

pub(super) fn probe(path: &Path, cancel: Option<&AtomicBool>) -> Option<ProbedClipInfo> {
    retry(cancel, || attempt(path, cancel))
}

/// A damaged file must not cause repeated FFprobe launches during a game.
/// The first background attempt is immediate. Back off only after a failure.
#[derive(Default)]
pub(super) struct ProbeRetries(std::collections::HashMap<String, (Instant, Duration)>);

impl ProbeRetries {
    pub(super) fn due(&self, key: &str) -> bool {
        self.0.get(key).is_none_or(|(at, _)| Instant::now() >= *at)
    }

    pub(super) fn check(
        &mut self,
        key: &str,
        path: &Path,
        cancel: &AtomicBool,
    ) -> Option<ProbedClipInfo> {
        if let Some(info) = attempt(path, Some(cancel)).filter(usable) {
            self.0.remove(key);
            return Some(info);
        }
        let delay = self.0.get(key).map_or(Duration::from_secs(30), |(_, d)| {
            (*d * 2).min(Duration::from_secs(900))
        });
        self.0
            .insert(key.to_owned(), (Instant::now() + delay, delay));
        None
    }
    pub(super) fn prune(&mut self, pending: &std::collections::HashSet<String>) {
        self.0.retain(|k, _| pending.contains(k));
    }
}

fn retry(
    cancel: Option<&AtomicBool>,
    mut attempt: impl FnMut() -> Option<ProbedClipInfo>,
) -> Option<ProbedClipInfo> {
    let started = Instant::now();
    let canceled = || cancel.is_some_and(|v| v.load(Ordering::Acquire));
    for delay in [0, 100, 300] {
        // A slow drive already had time to settle. Don't multiply a timeout.
        if canceled() || started.elapsed() > Duration::from_secs(1) {
            break;
        }
        if delay != 0 {
            std::thread::sleep(Duration::from_millis(delay));
            if canceled() {
                break;
            }
        }
        if let Some(info) = attempt().filter(usable) {
            return Some(info);
        }
    }
    None
}

fn usable(info: &ProbedClipInfo) -> bool {
    info.duration_ms > 0 && info.width > 0 && info.height > 0
}

/// A pending receipt stores offsets *backwards from the trigger*. Apply
/// them exactly once, after the final media duration is known.
pub(super) fn refresh(clip: &mut NewClip, rows: &mut BookmarkRows, info: ProbedClipInfo) {
    clip.duration_ms = info.duration_ms;
    clip.width = info.width;
    clip.height = info.height;
    clip.fps = info.fps;
    clip.codec = info.codec;
    clip.is_hdr = info.is_hdr;
    clip.tracks_json = serde_json::to_string(&info.tracks).unwrap_or_else(|_| "[]".into());
    rows.retain_mut(|row| {
        if !(0..=info.duration_ms).contains(&row.0) {
            return false;
        }
        row.0 = info.duration_ms - row.0;
        true
    });
}

/// Only used when FFprobe failed and the camera needs the exact duration
/// before its fragments expire. Seek over mdat, including large recordings.
/// No frame reads, folder scans or duration estimates from wall-clock time.
pub(super) fn movie_duration(path: &Path) -> Option<i64> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let (moov, end) = find_box(&mut file, 0, len, b"moov")?;
    let (movie, limit) = find_box(&mut file, moov, end, b"mvhd")?;
    let mut header = [0u8; 32];
    let n = (limit - movie).min(header.len() as u64) as usize;
    file.read_exact(&mut header[..n]).ok()?;
    let (scale_pos, ticks) = match header[0] {
        0 if n >= 20 => {
            let v = u32::from_be_bytes(header[16..20].try_into().ok()?);
            (12, u64::from((v != u32::MAX).then_some(v)?))
        }
        1 if n >= 32 => (20, u64::from_be_bytes(header[24..32].try_into().ok()?)),
        _ => return None,
    };
    let scale = u32::from_be_bytes(header[scale_pos..scale_pos + 4].try_into().ok()?);
    let ms = ticks.checked_mul(1000)?.checked_div(u64::from(scale))?;
    i64::try_from(ms).ok().filter(|v| *v > 0)
}

fn find_box(
    file: &mut (impl Read + Seek),
    mut pos: u64,
    end: u64,
    tag: &[u8; 4],
) -> Option<(u64, u64)> {
    // Recorder outputs have only a handful of top-level boxes.
    for _ in 0..32 {
        if end.checked_sub(pos)? < 8 {
            return None;
        }
        file.seek(SeekFrom::Start(pos)).ok()?;
        let mut header = [0u8; 8];
        file.read_exact(&mut header).ok()?;
        let (size, prefix) = match u32::from_be_bytes(header[..4].try_into().ok()?) {
            0 => (end - pos, 8),
            1 if end - pos >= 16 => {
                let mut ext = [0; 8];
                file.read_exact(&mut ext).ok()?;
                (u64::from_be_bytes(ext), 16)
            }
            size => (u64::from(size), 8),
        };
        if size < prefix || size > end - pos {
            return None;
        }
        if &header[4..8] == tag {
            return Some((pos + prefix, pos + size));
        }
        pos += size;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(duration_ms: i64) -> ProbedClipInfo {
        ProbedClipInfo {
            duration_ms,
            width: 1920,
            height: 1080,
            fps: 60.0,
            codec: "h264".into(),
            is_hdr: false,
            file_size_bytes: 2000,
            tracks: vec![],
            audio_starts_at_origin: true,
        }
    }

    #[test]
    fn retries_failed_and_zero_probes_and_stops_on_cancel() {
        let mut attempts = [None, Some(info(0)), Some(info(3456))].into_iter();
        assert_eq!(
            retry(None, || attempts.next().unwrap())
                .unwrap()
                .duration_ms,
            3456
        );
        let cancel = AtomicBool::new(false);
        let mut count = 0;
        assert!(retry(Some(&cancel), || {
            cancel.store(true, Ordering::Release);
            count += 1;
            None
        })
        .is_none());
        assert_eq!(count, 1);
    }

    #[test]
    fn header_duration_handles_large_boxes_both_versions_and_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.mp4");
        for version in [0, 1] {
            let mut data = b"\0\0\0\x01mdat".to_vec();
            data.extend(20u64.to_be_bytes());
            data.extend([1; 4]);
            data.extend(b"\0\0\0\x30moov\0\0\0\x28mvhd");
            let mut header = [0u8; 32];
            header[0] = version;
            if version == 0 {
                header[12..16].copy_from_slice(&1000u32.to_be_bytes());
                header[16..20].copy_from_slice(&3456u32.to_be_bytes());
            } else {
                header[20..24].copy_from_slice(&90000u32.to_be_bytes());
                header[24..32].copy_from_slice(&311040u64.to_be_bytes());
            }
            data.extend(header);
            std::fs::write(&path, &data).unwrap();
            assert_eq!(movie_duration(&path), Some(3456));
            std::fs::write(&path, &data[..data.len() - 1]).unwrap();
            assert_eq!(movie_duration(&path), None);
        }
    }
}
