//! Acquisition and encoder counters only. No frame readback. For the tee muxer, which
//! omits total_size, sample file length off the progress reader.
use super::CaptureChild;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default, Copy, Clone, Debug)]
pub struct Delivery {
    /// Fresh desktop frames for native capture, delivered frames otherwise.
    pub fps: Option<f32>,
    pub encoded_fps: Option<f32>,
    /// Includes intentional holds when the desktop hasn't changed.
    pub source_repeats: Option<u64>,
    pub recovering: bool,
    pub warning: Option<truongclips_core::ipc::SaveWarning>,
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
    fresh: Option<u64>,
    backlog: bool,
    recovering: bool,
}

/// A worker can recover from a burst of late frames without exiting. Keep
/// evidence for these incidents in the daemon, off the frame submission path.
/// Unchanged desktop images do not count as missed deadlines.
#[cfg(any(test, all(windows, target_arch = "x86_64")))]
#[derive(Default)]
struct LateFrames {
    last: Counters,
    warned: Option<Instant>,
}

#[cfg(any(test, all(windows, target_arch = "x86_64")))]
impl LateFrames {
    fn observe(&mut self, sample: Counters, now: Instant) -> Option<u64> {
        let frames = sample.frames.saturating_sub(self.last.frames);
        let late = sample.duplicated.saturating_sub(self.last.duplicated);
        self.last = sample;
        if late < 3
            || late < frames.div_ceil(10)
            || self
                .warned
                .is_some_and(|last| now.saturating_duration_since(last) < Duration::from_secs(60))
        {
            return None;
        }
        self.warned = Some(now);
        Some(late)
    }
}

#[test]
fn late_frame_reports_are_rate_limited_and_exclude_static_desktops() {
    let mut events = LateFrames::default();
    let start = Instant::now();
    let mut observe = |sec, frames, fresh, late| {
        events.observe(
            Counters::native(frames, fresh, late, false),
            start + Duration::from_secs(sec),
        )
    };
    assert_eq!(observe(1, 60, 1, 0), None);
    assert_eq!(observe(2, 120, 59, 2), None);
    assert_eq!(observe(3, 180, 107, 14), Some(12));
    assert_eq!(observe(4, 240, 144, 37), None);
    assert_eq!(observe(63, 300, 204, 37), None);
    assert_eq!(observe(64, 420, 312, 49), Some(12));
    assert_eq!(observe(125, 540, 424, 57), None);
}

impl Counters {
    #[cfg(any(test, all(windows, target_arch = "x86_64")))]
    fn from_worker(fields: &str) -> Option<Self> {
        // The first three fields are cumulative encoded, acquired and late
        // counters. A reset counter and four total/worst timing pairs
        // precede the optional display-recovery flag. Later workers append
        // peak queued packets/bytes, cumulative/worst pipe wait in µs,
        // and the current queue depth. Old workers omit these fields.
        let mut words = fields.split_whitespace();
        let mut sample = Self::native(
            words.next()?.parse().ok()?,
            words.next()?.parse().ok()?,
            words.next()?.parse().ok()?,
            words.nth(9) == Some("1"),
        );
        sample.backlog = words
            .nth(4)
            .and_then(|s| s.parse::<usize>().ok())
            .is_some_and(|n| n >= 8);
        Some(sample)
    }

    #[cfg(any(test, all(windows, target_arch = "x86_64")))]
    fn native(frames: u64, fresh: u64, late: u64, recovering: bool) -> Self {
        Self {
            frames,
            fresh: Some(fresh.min(frames)),
            duplicated: late.min(frames.saturating_sub(fresh)),
            recovering,
            ..Self::default()
        }
    }

    fn since(self, base: Self, elapsed: Duration) -> Delivery {
        let frames = self.frames.saturating_sub(base.frames);
        let duplicated = self.duplicated.saturating_sub(base.duplicated);
        let fresh = self
            .fresh
            .zip(base.fresh)
            .map(|(b, a)| b.saturating_sub(a).min(frames));
        let secs = elapsed.as_secs_f32();
        let rate = |n| (secs >= 0.5).then(|| n as f32 / secs);
        Delivery {
            fps: rate(fresh.unwrap_or_else(|| frames.saturating_sub(duplicated))),
            encoded_fps: fresh.and_then(|_| rate(frames)),
            source_repeats: fresh.map(|updates| frames - updates),
            recovering: self.recovering,
            dropped: self.dropped.saturating_sub(base.dropped),
            duplicated,
            ..Delivery::default()
        }
    }
}
#[derive(Default, Debug)]
struct History {
    encoded: bool,
    samples: VecDeque<(Instant, Counters)>,
    last_advance: Option<Instant>,
    last_backlog: Option<Instant>,
    last_write: Option<Instant>,
    bytes: u64,
}
impl History {
    fn size(&mut self, bytes: u64, now: Instant) {
        if bytes > self.bytes {
            self.last_write = Some(now);
            self.bytes = bytes;
        }
    }

    fn push(&mut self, now: Instant, c: Counters) {
        if c.frames > 0
            && self
                .samples
                .back()
                .is_none_or(|(_, old)| c.frames > old.frames)
        {
            self.last_advance = Some(now);
            if c.backlog {
                self.last_backlog = Some(now);
            }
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
        let mut advanced = t0;
        let mut count = a.frames;
        let stalled = self.samples.range(first + 1..last).any(|&(t, c)| {
            let gap = t.saturating_duration_since(advanced) > Duration::from_secs(4);
            if c.frames > count {
                count = c.frames;
                advanced = t;
            }
            gap || c.recovering
        });
        Delivery {
            stalled,
            ..b.since(a, t1.duration_since(t0))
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
            let fps = part.fps?;
            let minimum = u64::from(target);
            let missed = part.duplicated.saturating_add(part.dropped) >= minimum;
            // Static desktops, paused menus and the odd cursor update
            // don't constitute evidence of a starved game.
            let starved = fps >= 2. && part.source_repeats.is_some_and(|n| n >= minimum);
            if part.stalled || fps >= target as f32 / 2. || !(missed || starved) {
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
        Delivery {
            bytes: self.bytes,
            stalled: self
                .last_advance
                .is_some_and(|at| now.saturating_duration_since(at) > Duration::from_secs(4)),
            ..c.since(base, end.duration_since(start))
        }
    }
}

#[derive(Default, Clone, Debug)]
pub(super) struct Meter(Arc<Mutex<History>>);
impl Meter {
    /// A queue high-water mark alone cannot justify extending a deadline.
    /// Require recent forward progress with compressed video still in flight.
    pub(super) fn draining(&self) -> bool {
        self.0.lock().is_ok_and(|h| {
            h.last_backlog
                .is_some_and(|at| at.elapsed() < Duration::from_secs(4))
        })
    }

    #[cfg(test)]
    pub(super) fn worker_sample(&self, fields: &str) {
        self.0
            .lock()
            .unwrap()
            .push(Instant::now(), Counters::from_worker(fields).unwrap());
    }

    pub(super) fn has_encoded(&self) -> bool {
        self.0.lock().is_ok_and(|h| h.encoded)
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    pub(super) fn media_end(&self, origin: Instant, fps: u32) -> Option<Instant> {
        let last = self.0.lock().ok()?.samples.back()?.1.frames;
        if last == 0 || fps == 0 {
            return None;
        }
        origin.checked_add(Duration::from_secs_f64(last as f64 / f64::from(fps)))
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
                // Retain only the last three one-second samples, in memory.
                // On failure this distinguishes a delayed grab, encode,
                // output pipe and a clock gap without logging every frame.
                let mut timings = VecDeque::with_capacity(3);
                let mut late_frames = LateFrames::default();
                for line in BufReader::new(feedback).lines().map_while(Result::ok) {
                    if line.starts_with("tc.start=") {
                        clock.start();
                        if let Ok(mut h) = history.lock() {
                            h.push(Instant::now(), Counters::native(0, 0, 0, false));
                        }
                        tracing::debug!("{line}");
                    } else if line.starts_with("tc.direct=") {
                        tracing::debug!("{line}");
                    } else if line == "tc.packet" {
                        if let Ok(mut h) = history.lock() {
                            h.encoded = true;
                        }
                    } else if let Some(fields) = line.strip_prefix("tc.frames=") {
                        if let Some(sample) = Counters::from_worker(fields) {
                            if let Ok(mut h) = history.lock() {
                                h.push(Instant::now(), sample);
                            }
                            tracing::debug!("{line}");
                            if timings.len() == 3 { timings.pop_front(); }
                            timings.push_back(line);
                            if let Some(late) = late_frames.observe(sample, Instant::now()) {
                                tracing::warn!(
                                    "Native video missed {late} deadlines in one sample. Mic packet age ms={:?}, recent tc.frames={timings:?}",
                                    crate::audio_feed::mic_packet_age_ms(),
                                );
                            }
                        }
                    } else if !line.is_empty() {
                        tracing::warn!(
                            "Native video: {line}. Mic packet age ms={:?}, recent tc.frames={timings:?}",
                            crate::audio_feed::mic_packet_age_ms(),
                        );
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
        let native = child.native_meter.is_some();
        *self = child.native_meter.clone().unwrap_or_default();
        let history = Arc::clone(&self.0);
        if let Ok(mut h) = history.lock() {
            h.last_advance = Some(Instant::now());
        }
        let Some(pipe) = child.mux.stderr.take() else {
            return;
        };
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
                                h.size(meta.len(), Instant::now());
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
                                h.size(bytes, Instant::now());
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

    /// Every capture worker reports video progress, even when a tee
    /// muxer cannot report file size. A header or audio-only write is
    /// not proof of a first video frame.
    pub(super) fn recording_stalled_for(&self, limit: Duration) -> bool {
        let Ok(h) = self.0.lock() else { return false };
        let first_frame = h.encoded || h.samples.back().is_some_and(|(_, c)| c.frames > 0);
        let video_limit = if first_frame {
            limit
        } else {
            limit.min(Duration::from_secs(12))
        };
        h.last_write.is_some_and(|t| t.elapsed() >= limit)
            || h.last_advance.is_some_and(|t| t.elapsed() >= video_limit)
    }
}

#[cfg(all(test, windows, target_arch = "x86_64"))]
#[test]
fn media_end_tracks_encoded_time_instead_of_notification_delay() {
    let meter = Meter::default();
    let origin = Instant::now();
    assert_eq!(meter.media_end(origin, 60), None);
    meter.0.lock().unwrap().push(
        origin + Duration::from_secs(9),
        Counters::native(300, 298, 2, false),
    );
    assert_eq!(
        meter.media_end(origin, 60),
        Some(origin + Duration::from_secs(5))
    );
    assert_eq!(meter.media_end(origin, 0), None);
}

#[test]
fn native_delivery_counts_updates_and_distinguishes_still_desktops() {
    let start = Instant::now();
    let end = start + Duration::from_secs(12);
    for (updates, warning) in [(0, None), (1, None), (3, Some(3.)), (59, None)] {
        let mut h = History::default();
        for i in 0..=12 {
            h.push(
                start + Duration::from_secs(i),
                Counters::native(i * 60, i * updates, 0, false),
            );
        }
        assert_eq!(h.slow_delivery(end, 60), warning);
        for m in [h.between(start, end), h.measure(end, None)] {
            assert_eq!(m.fps, Some(updates as f32));
            assert_eq!(m.encoded_fps, Some(60.));
            assert_eq!(m.source_repeats, Some(12 * (60 - updates)));
            assert_eq!(m.duplicated, 0);
            assert!(!m.stalled);
        }
    }
}

#[test]
fn only_recent_advancing_packets_extend_the_stall_deadline() {
    let meter = Meter::default();
    let now = Instant::now();
    let sample = |frames, pending| {
        Counters::from_worker(&format!(
            "{frames} 7 0 0 1 2 3 4 5 6 7 8 0 720 41943040 1000 500 {pending}"
        ))
        .unwrap()
    };
    let push = |at, frames, pending| meter.0.lock().unwrap().push(at, sample(frames, pending));
    push(now - Duration::from_secs(5), 10, 600);
    assert!(!meter.draining());
    // Repeating the last report on worker exit must not reset the timeout.
    push(now, 10, 600);
    assert!(!meter.draining());
    // An earlier peak of 720 packets isn't an active backlog.
    push(now, 11, 1);
    assert!(!meter.draining());
    push(now, 12, 60);
    assert!(meter.draining());
    assert!(!Counters::from_worker("12 10 0").unwrap().backlog);
}

#[test]
fn display_recovery_and_repeats_are_counted_once() {
    let msg = Counters::from_worker("120 75 20 1 2 3 4 5 6 7 8 9 1").unwrap();
    let m = msg.since(Counters::native(0, 0, 0, false), Duration::from_secs(1));
    assert!(m.recovering);
    assert_eq!(m.fps, Some(75.));
    assert_eq!(m.duplicated, 20);
    assert_eq!(m.source_repeats, Some(45));
    assert!(!Counters::from_worker("120 75 20").unwrap().recovering);
    assert!(Counters::from_worker("120 bad").is_none());
}

#[test]
fn recording_timeout_covers_no_telemetry_zero_frames_and_late_video() {
    let meter = Meter::default();
    let limit = Duration::from_secs(30);
    let now = Instant::now();
    let started = now - Duration::from_secs(13);
    meter.0.lock().unwrap().last_advance = Some(started);
    assert!(meter.recording_stalled_for(limit));
    {
        let mut h = meter.0.lock().unwrap();
        h.push(now, Counters::default());
        h.size(512, now);
    }
    assert!(meter.recording_stalled_for(limit));
    meter.0.lock().unwrap().push(
        now,
        Counters {
            frames: 1,
            ..Counters::default()
        },
    );
    assert!(!meter.recording_stalled_for(limit));
    // An advancing tee without total_size remains healthy. A full
    // 30-second video stall after startup still trips the watchdog.
    meter.0.lock().unwrap().last_advance = Some(started);
    assert!(!meter.recording_stalled_for(limit));
    meter.0.lock().unwrap().last_advance = Some(now - Duration::from_secs(31));
    assert!(meter.recording_stalled_for(limit));
}

#[test]
fn writer_stall_is_independent_of_encoder_and_resets_on_growth() {
    let meter = Meter::default();
    let limit = Duration::from_secs(30);
    assert!(!meter.recording_stalled_for(limit));
    {
        let mut h = meter.0.lock().unwrap();
        h.size(16, Instant::now() - Duration::from_secs(31));
        h.push(Instant::now(), Counters::native(6000, 6000, 0, false));
        h.size(16, Instant::now());
    }
    assert!(meter.recording_stalled_for(limit));
    meter.0.lock().unwrap().size(32, Instant::now());
    assert!(!meter.recording_stalled_for(limit));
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
            ..Counters::default()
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
                ..Counters::default()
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
                ..Counters::default()
            },
        );
        if i <= 13 {
            assert_eq!(h.slow_delivery(now, 60), None);
        }
    }
    assert_eq!(h.slow_delivery(t + Duration::from_secs(16), 60), Some(6.));
    assert_eq!(h.slow_delivery(t + Duration::from_secs(19), 60), None);
}
