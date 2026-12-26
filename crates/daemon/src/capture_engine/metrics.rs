//! Encoder progress only. No frame readback or polling the output files.
use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::process::Child;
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

#[derive(Clone, Copy, Default)]
struct Counters {
    frames: u64,
    dropped: u64,
    duplicated: u64,
}
#[derive(Default)]
struct History {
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
        while self.samples.len() > 3602 {
            self.samples.pop_front();
        }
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

#[derive(Default)]
pub(super) struct Meter(Arc<Mutex<History>>);
impl Meter {
    pub(super) fn start(&mut self, child: &mut Child) {
        let Some(pipe) = child.stderr.take() else {
            return;
        };
        *self = Self::default();
        let history = Arc::clone(&self.0);
        if let Ok(mut h) = history.lock() {
            h.last_advance = Some(Instant::now());
        }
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
                    if key == "progress" {
                        if let Ok(mut h) = history.lock() {
                            h.bytes = bytes;
                            h.push(Instant::now(), c);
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
