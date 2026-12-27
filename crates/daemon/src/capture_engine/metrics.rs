//! Encoder progress only. No frame readback. For the tee muxer, which
//! omits total_size, sample file length off the progress reader.
use super::CaptureChild;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default, Copy, Clone, Debug)]
pub struct Delivery {
    pub fps: Option<f32>,
    pub bytes: u64,
    pub dropped: u64,
    pub duplicated: u64,
    pub stalled: bool,
}

#[derive(Clone, Copy, Default, Debug)]
struct Counters {
    frames: u64,
    dropped: u64,
    duplicated: u64,
}
#[derive(Default, Debug)]
struct History {
    encoded: bool,
    samples: VecDeque<(Instant, Counters)>,
    last_advance: Option<Instant>,
    bytes: u64,
}
impl History {
    fn push(&mut self, now: Instant, c: Counters) {
        if self
            .samples
            .back()
            .is_none_or(|(_, old)| c.frames > old.frames)
        {
            self.last_advance = Some(now);
        }
        self.samples.push_back((now, c));
        // A 1 h replay plus post-roll, staging and its two boundary samples.
        while self.samples.len() > 3664 {
            self.samples.pop_front();
        }
    }
    // Use only complete progress intervals inside this clip. Including a
    // sample outside the selection can attribute a drop to the wrong clip.
    fn between(&self, start: Instant, end: Instant) -> Delivery {
        let first = self.samples.partition_point(|(at, _)| *at < start);
        let last = self.samples.partition_point(|(at, _)| *at <= end);
        if last < first + 2 {
            return Delivery::default();
        }
        let (t0, a) = self.samples[first];
        let (t1, b) = self.samples[last - 1];
        let dup = b.duplicated.saturating_sub(a.duplicated);
        let frames = b.frames.saturating_sub(a.frames).saturating_sub(dup);
        let secs = t1.duration_since(t0).as_secs_f32();
        let mut advanced = t0;
        let mut count = a.frames;
        let stalled = self.samples.range(first + 1..last).any(|&(t, c)| {
            let gap = t.saturating_duration_since(advanced) > Duration::from_secs(4);
            if c.frames > count {
                count = c.frames;
                advanced = t;
            }
            gap
        });
        Delivery {
            fps: (secs >= 0.5).then(|| frames as f32 / secs),
            dropped: b.dropped.saturating_sub(a.dropped),
            duplicated: dup,
            stalled,
            bytes: 0,
        }
    }

    // Ignore startup, idle desktops (caller checks foreground game),
    // brief tab switches and a single slow transfer. Both halves of the
    // last eight seconds must show severe repeated or missing frames.
    fn slow_delivery(&self, now: Instant, target: u32) -> Option<f32> {
        let end = self.samples.back()?.0;
        let start = end.checked_sub(Duration::from_secs(8))?;
        if self.samples.front()?.0 > start
            || now.saturating_duration_since(end) > Duration::from_secs(2)
        {
            return None;
        }
        let middle = end - Duration::from_secs(4);
        for part in [self.between(start, middle), self.between(middle, end)] {
            if part.fps? >= target as f32 / 2.
                || part.duplicated.saturating_add(part.dropped) < u64::from(target)
            {
                return None;
            }
        }
        self.between(start, end).fps
    }

    fn measure(&self, now: Instant, window: Option<Duration>) -> Delivery {
        let Some(&(end, c)) = self.samples.back() else {
            return Delivery::default();
        };
        let idx = window.map_or(0, |w| {
            self.samples
                .partition_point(|(at, _)| now.saturating_duration_since(*at) > w)
                .saturating_sub(1)
        });
        let (start, base) = self.samples[idx];
        let secs = end.duration_since(start).as_secs_f32();
        let dup = c.duplicated.saturating_sub(base.duplicated);
        let delivered = c.frames.saturating_sub(base.frames).saturating_sub(dup);
        Delivery {
            bytes: self.bytes,
            fps: (secs >= 0.5).then(|| delivered as f32 / secs),
            dropped: c.dropped.saturating_sub(base.dropped),
            duplicated: dup,
            stalled: self
                .last_advance
                .is_some_and(|at| now.saturating_duration_since(at) > Duration::from_secs(4)),
        }
    }
}

#[derive(Default, Clone, Debug)]
pub(super) struct Meter(Arc<Mutex<History>>);
impl Meter {
    pub(super) fn has_encoded(&self) -> bool {
        self.0.lock().is_ok_and(|h| h.encoded)
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    pub(super) fn watch_native(
        &self,
        feedback: std::process::ChildStderr,
        clock: super::MediaClock,
    ) -> std::io::Result<()> {
        let history = Arc::clone(&self.0);
        std::thread::Builder::new()
            .name("capture-timing".into())
            .spawn(move || {
                for line in BufReader::new(feedback).lines().map_while(Result::ok) {
                    if line.starts_with("tc.start=") {
                        clock.start();
                        if let Ok(mut h) = history.lock() {
                            h.push(Instant::now(), Counters::default());
                        }
                        tracing::debug!("{line}");
                    } else if line.starts_with("tc.direct=") {
                        tracing::debug!("{line}");
                    } else if line == "tc.packet" {
                        if let Ok(mut h) = history.lock() {
                            h.encoded = true;
                        }
                    } else if let Some(fields) = line.strip_prefix("tc.frames=") {
                        let mut numbers = fields.split_whitespace().map(str::parse::<u64>);
                        // A static desktop legitimately produces no new pixels.
                        // Keep fresh-image telemetry separate from real pacing misses.
                        if let (Some(Ok(frames)), Some(Ok(fresh)), Some(Ok(late))) =
                            (numbers.next(), numbers.next(), numbers.next())
                        {
                            if let Ok(mut h) = history.lock() {
                                h.push(
                                    Instant::now(),
                                    Counters {
                                        frames,
                                        duplicated: late.min(frames.saturating_sub(fresh)),
                                        dropped: 0,
                                    },
                                );
                            }
                            tracing::debug!("{line}");
                        }
                    } else if !line.is_empty() {
                        tracing::warn!("Native video: {line}");
                    }
                }
            })?;
        Ok(())
    }
    pub(super) fn start(&mut self, child: &mut CaptureChild) {
        self.start_with_clock(child, None);
    }

    pub(super) fn start_with_clock(
        &mut self,
        child: &mut CaptureChild,
        shared: Option<(super::MediaClock, std::path::PathBuf)>,
    ) {
        let Some(pipe) = child.mux.stderr.take() else {
            return;
        };
        let native = child.native_meter.is_some();
        *self = child.native_meter.clone().unwrap_or_default();
        let history = Arc::clone(&self.0);
        if let Ok(mut h) = history.lock() {
            h.last_advance = Some(Instant::now());
        }
        // A slow directory lookup must never block the clock or progress
        // pipe. Coalesce requests and stop as soon as this reader ends.
        let size_updates = shared.as_ref().and_then(|(_, path)| {
            let path = path.clone();
            let target = Arc::downgrade(&history);
            let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
            std::thread::Builder::new()
                .name("recording-size".into())
                .spawn(move || {
                    while rx.recv().is_ok() {
                        let Some(target) = target.upgrade() else {
                            break;
                        };
                        if let Ok(meta) = std::fs::metadata(&path) {
                            if let Ok(mut h) = target.lock() {
                                h.bytes = meta.len();
                            }
                        }
                    }
                })
                .ok()
                .map(|_| tx)
        });
        let _ = std::thread::Builder::new()
            .name("capture-progress".into())
            .spawn(move || {
                let mut c = Counters::default();
                let mut bytes = 0;
                let mut reader = BufReader::new(pipe);
                let mut buf = Vec::new();
                loop {
                    buf.clear();
                    if !matches!(reader.read_until(b'\n',&mut buf),Ok(n) if n>0) {
                        break;
                    }
                    let Ok(line) = std::str::from_utf8(&buf) else {
                        continue;
                    };
                    let Some((key, value)) = line.trim().split_once('=') else {
                        continue;
                    };
                    if key == "tc" && value.trim() == "start" {
                        if let Some((clock, _)) = &shared {
                            clock.start();
                        }
                    } else if key == "progress" {
                        if let Some(tx) = &size_updates {
                            let _ = tx.try_send(());
                        }
                        if let Ok(mut h) = history.lock() {
                            if size_updates.is_none() {
                                h.bytes = bytes;
                            }
                            if !native {
                                h.push(Instant::now(), c);
                            }
                        }
                    } else if let Ok(n) = value.trim().parse::<u64>() {
                        match key {
                            "total_size" => bytes = n,
                            "frame" => c.frames = n,
                            "dup_frames" => c.duplicated = n,
                            "drop_frames" => c.dropped = n,
                            _ => {}
                        }
                    }
                }
            });
    }
    pub(super) fn between(&self, end: Instant, secs: u32) -> Delivery {
        let Some(start) = end.checked_sub(Duration::from_secs(secs.into())) else {
            return Delivery::default();
        };
        self.0
            .lock()
            .map(|h| h.between(start, end))
            .unwrap_or_default()
    }

    pub(super) fn slow_delivery(&self, target: u32) -> Option<f32> {
        self.0.lock().ok()?.slow_delivery(Instant::now(), target)
    }

    pub(super) fn read(&self, secs: Option<u32>) -> Delivery {
        self.0
            .lock()
            .map(|h| h.measure(Instant::now(), secs.map(|s| Duration::from_secs(s.into()))))
            .unwrap_or_default()
    }
}

#[test]
fn excludes_duplicates_tracks_drops_and_flags_a_stopped_encoder() {
    let mut h = History::default();
    let t = Instant::now();
    h.push(t, Counters::default());
    assert_eq!(h.measure(t, None).fps, None);
    h.push(
        t + Duration::from_secs(1),
        Counters {
            frames: 60,
            dropped: 3,
            duplicated: 57,
        },
    );
    let m = h.measure(t + Duration::from_secs(1), None);
    assert_eq!((m.fps, m.dropped, m.duplicated), (Some(3.), 3, 57));
    assert!(h.measure(t + Duration::from_secs(6), None).stalled);
}

#[test]
fn historical_health_excludes_both_earlier_and_later_problems() {
    let mut h = History::default();
    let start = Instant::now();
    let at = |i| start + Duration::from_secs(i);
    for i in 0..=60 {
        let failures = u64::from(i >= 9) + u64::from(i >= 38);
        h.push(
            at(i),
            Counters {
                frames: i * 60,
                dropped: failures * 3,
                duplicated: failures * 19,
            },
        );
    }
    let clean = h.between(at(12), at(24));
    assert_eq!(clean.fps, Some(60.0));
    assert_eq!((clean.dropped, clean.duplicated), (0, 0));
    let old = h.between(at(1), at(18));
    assert_eq!((old.dropped, old.duplicated), (3, 19));
    assert_eq!(h.between(at(45), at(45)).fps, None);
}

#[test]
fn low_delivery_requires_two_bad_intervals_and_recent_progress() {
    let mut h = History::default();
    let t = Instant::now();
    for i in 0..=16 {
        let now = t + Duration::from_secs(i);
        h.push(
            now,
            Counters {
                frames: i * 60,
                duplicated: i.saturating_sub(8) * 54,
                dropped: 0,
            },
        );
        if i <= 13 {
            assert_eq!(h.slow_delivery(now, 60), None);
        }
    }
    assert_eq!(h.slow_delivery(t + Duration::from_secs(16), 60), Some(6.));
    assert_eq!(h.slow_delivery(t + Duration::from_secs(19), 60), None);
}
