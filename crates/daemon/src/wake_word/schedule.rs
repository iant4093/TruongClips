//! Budget expensive CPU work without imposing a minute-long lockout after a burst.
//! All times are monotonic. There is only one consumer per listener.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(60);
const LIMIT: usize = 30;
const BURST: u32 = 3;
// An initial burst and at most 26 refills in any minute leave a check for
// the user-initiated microphone test, even during continuous speech.
const INTERVAL: Duration = Duration::from_millis(2_225);

pub(super) struct Budget {
    checked: VecDeque<Instant>,
    updated: Instant,
    credit: Duration,
    last_probe: Option<Instant>,
}

impl Budget {
    pub fn new(now: Instant) -> Self {
        Self {
            checked: VecDeque::with_capacity(LIMIT),
            updated: now,
            credit: INTERVAL * BURST,
            last_probe: None,
        }
    }

    /// Reserve a check or return how long to wait. On a busy channel the
    /// caller can replace pending audio while waiting. Tests borrow at most
    /// one immediate check per test window and never exceed the hard limit.
    pub fn reserve(&mut self, now: Instant, testing: bool) -> Result<(), Duration> {
        while self
            .checked
            .front()
            .is_some_and(|t| now.duration_since(*t) >= WINDOW)
        {
            self.checked.pop_front();
        }
        self.credit = (self.credit + now.duration_since(self.updated)).min(INTERVAL * BURST);
        self.updated = now;
        if self.checked.len() >= LIMIT {
            return Err(WINDOW.saturating_sub(now.duration_since(self.checked[0])));
        }
        if self.credit >= INTERVAL {
            self.credit -= INTERVAL;
        } else if testing
            && self
                .last_probe
                .is_none_or(|t| now.duration_since(t) >= WINDOW)
        {
            self.last_probe = Some(now);
        } else {
            return Err(INTERVAL - self.credit);
        }
        self.checked.push_back(now);
        Ok(())
    }
}

/// Choose the thread count over the actual speech interval. No background
/// CPU polling, affinity changes, game hooks or additional delay on launch.
#[derive(Clone, Copy)]
pub(super) struct CpuSample {
    idle: u64,
    total: u64,
}

impl CpuSample {
    #[cfg(windows)]
    pub fn read() -> Option<Self> {
        use windows::Win32::Foundation::FILETIME;
        use windows::Win32::System::Threading::GetSystemTimes;
        fn ticks(t: FILETIME) -> u64 {
            u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime)
        }
        let mut idle = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        // SAFETY: all three pointers refer to distinct initialized local values.
        unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }.ok()?;
        // Kernel time already includes idle time.
        Some(Self {
            idle: ticks(idle),
            total: ticks(kernel) + ticks(user),
        })
    }

    #[cfg(not(windows))]
    pub fn read() -> Option<Self> {
        None
    }

    pub fn threads(start: Option<Self>) -> usize {
        let logical = std::thread::available_parallelism().map_or(1, usize::from);
        if !cfg!(windows) {
            return logical.min(2);
        }
        if let (Some(a), Some(b)) = (start, Self::read()) {
            if a.has_headroom(b, logical) {
                return 2;
            }
        }
        1
    }

    fn has_headroom(self, end: Self, logical: usize) -> bool {
        let elapsed = end.total.saturating_sub(self.total);
        let idle = end.idle.saturating_sub(self.idle);
        // Leave ample headroom for a sudden spike on the game / render thread.
        logical >= 8 && elapsed > 0 && idle <= elapsed && idle >= elapsed / 2 + elapsed % 2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn after_a_burst_the_latest_phrase_can_run_and_a_mic_check_has_a_slot() {
        let start = Instant::now();
        let mut b = Budget::new(start);
        for _ in 0..3 {
            b.reserve(start, false).unwrap();
        }
        assert_eq!(b.reserve(start, false), Err(INTERVAL));
        b.reserve(start, true).unwrap();
        assert_eq!(b.reserve(start, true), Err(INTERVAL));
        b.reserve(start + INTERVAL, false).unwrap();
        let mut b = Budget::new(start);
        for i in 0..30 {
            let _ = b.reserve(start + Duration::from_millis(1590 * i), false);
        }
        assert!(b
            .reserve(start + Duration::from_millis(48_720), false)
            .is_ok());
    }

    #[test]
    fn sustained_talk_and_repeated_tests_stay_bounded() {
        let start = Instant::now();
        for step in [37, 320, 990, 1290, 1590, 2190] {
            let mut b = Budget::new(start);
            let mut seen = VecDeque::new();
            for ms in (0..360_000u64).step_by(step) {
                let now = start + Duration::from_millis(ms);
                match b.reserve(now, ms % 7 == 0) {
                    Ok(()) => {
                        while seen
                            .front()
                            .is_some_and(|t| now.duration_since(*t) >= WINDOW)
                        {
                            seen.pop_front();
                        }
                        seen.push_back(now);
                        assert!(seen.len() <= LIMIT);
                    }
                    Err(t) => assert!(t > Duration::ZERO && t <= INTERVAL, "{step} {ms} {t:?}"),
                }
            }
        }
    }

    #[test]
    fn pressure_or_invalid_samples_use_one_cpu_thread() {
        let start = CpuSample {
            idle: 50,
            total: 1000,
        };
        for (idle, total, cores, ok) in [
            (140, 1100, 16, true),
            (100, 1100, 8, true),
            (99, 1100, 16, false),
            (150, 1100, 4, false),
            (50, 1000, 16, false),
            (300, 1100, 16, false),
        ] {
            assert_eq!(start.has_headroom(CpuSample { idle, total }, cores), ok);
        }
    }
}
