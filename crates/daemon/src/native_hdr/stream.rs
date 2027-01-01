use super::{
    gpu::{Gpu, Surface},
    phase, Source,
};
use anyhow::{ensure, Context, Result};
use rusty_nvenc::{Encoder, Packet, TextureFrame};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_ACCESS_LOST;

pub(super) const SLOTS: usize = 5;
// Display mode changes can briefly remove the entire desktop. Keep a
// bounded window for reconnecting in-place without splitting a recording.
const RECONNECT_LIMIT: Duration = Duration::from_secs(12);

#[derive(Default)]
struct Stage {
    total: u64,
    worst: u64,
    last: u64,
}

impl Stage {
    fn record(&mut self, since: Instant) {
        let micros = since.elapsed().as_micros() as u64;
        self.last = micros;
        self.total += micros;
        self.worst = self.worst.max(micros);
    }
}

#[derive(Default)]
struct Timings {
    grab: Stage,
    convert: Stage,
    submit: Stage,
    output: Stage,
    pipe: PipeStats,
    frames: u64,
    fresh: u64,
    late: u64,
    resets: u64,
    recovering: bool,
}

impl Timings {
    fn report(&self) {
        // Elapsed CPU time spent *in* each stage, including waits. Neither
        // timestamps nor counters require copies of any desktop pixels.
        fn emit(fields: std::fmt::Arguments<'_>) {
            eprintln!("tc.frames={fields}");
            #[cfg(test)]
            super::tests::REPORTS.with(|sink| {
                if let Some(tx) = &*sink.borrow() {
                    let _ = tx.send(fields.to_string());
                }
            });
        }
        emit(format_args!(
            "{} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {}",
            self.frames,
            self.fresh,
            self.late,
            self.resets,
            self.grab.total,
            self.grab.worst,
            self.convert.total,
            self.convert.worst,
            self.submit.total,
            self.submit.worst,
            self.output.total,
            self.output.worst,
            u8::from(self.recovering),
            self.pipe.peak_packets,
            self.pipe.peak_bytes,
            self.pipe.wait.total,
            self.pipe.wait.worst,
            self.pipe.pending,
        ));
    }
}

pub(super) fn tick(index: u64, fps: u32) -> Duration {
    Duration::from_secs(index / u64::from(fps))
        + Duration::from_nanos((index % u64::from(fps)) * 1_000_000_000 / u64::from(fps))
}

/// A zero-time poll just after ReleaseFrame can miss the pending desktop
/// update every other tick. Wait for the compositor, leaving room to submit
/// this frame and shortening the wait if the timer was already late.
pub(super) fn wait_ms(fps: u32, behind: Duration) -> u32 {
    let period = tick(1, fps);
    // At high rates the compositor may return near the end of the
    // interval. Budget time for conversion and driver submission too.
    let reserve = if fps > 60 {
        period / 2
    } else {
        Duration::from_millis(1)
    };
    period
        .saturating_sub(behind)
        .saturating_sub(reserve)
        .as_millis()
        .min(25) as u32
}

/// Foreground 3D work can defer a background GPU submission for hundreds of
/// milliseconds. Request GPU scheduling only for this short, frame-paced
/// worker. The game, parent recorder and muxer keep their normal priorities.
pub(super) fn prioritize_capture() {
    use windows::Wdk::Graphics::Direct3D::{
        D3DKMTSetProcessSchedulingPriorityClass, D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;

    // SAFETY: the pseudo-handle belongs to the current isolated process.
    // The class expires with that process and requires no handle cleanup.
    let status = unsafe {
        D3DKMTSetProcessSchedulingPriorityClass(
            GetCurrentProcess(),
            D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME,
        )
    };
    if status.is_err() {
        eprintln!("GPU scheduling request unavailable ({status:?}), keeping default");
    }
}

/// CPU-bound games can delay a normal thread for several frame intervals.
/// Register only the frame-paced capture loop with Windows' multimedia
/// scheduler. The pipe writer, encoder helpers and game keep their priorities.
pub(super) struct CaptureTask(windows::Win32::Foundation::HANDLE);

impl CaptureTask {
    pub(super) fn enter() -> Option<Self> {
        use windows::Win32::System::Threading::{
            AvSetMmThreadCharacteristicsW, GetCurrentThread, SetThreadPriority,
            THREAD_PRIORITY_ABOVE_NORMAL,
        };
        let mut index = 0;
        // SAFETY: index is a live out-parameter initialized for a new task.
        // Both scheduling calls apply only to the current worker thread.
        unsafe {
            match AvSetMmThreadCharacteristicsW(windows::core::w!("Capture"), &mut index) {
                Ok(handle) => Some(Self(handle)),
                Err(err) => {
                    eprintln!("Multimedia scheduling unavailable ({err})");
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
                    None
                }
            }
        }
    }
}

impl Drop for CaptureTask {
    fn drop(&mut self) {
        // SAFETY: this guard lives on the thread that registered the task.
        unsafe {
            let _ = windows::Win32::System::Threading::AvRevertMmThreadCharacteristics(self.0);
        }
    }
}

/// DXGI invalidates duplication when switching desktops or fullscreen modes.
/// Keep the last image on the normal clock between attempts. Blocking here
/// would queue audio and then submit a burst of frames on return to the game.
struct Display<T> {
    active: Option<T>,
    lost_at: Option<Instant>,
    retry_at: Option<Instant>,
}

impl<T> Display<T> {
    fn new(active: T) -> Self {
        Self {
            active: Some(active),
            lost_at: None,
            retry_at: None,
        }
    }

    fn next(
        &mut self,
        now: Instant,
        resets: &mut u64,
        reopen: impl FnOnce() -> Result<T>,
        grab: impl FnOnce(&mut T) -> windows::core::Result<bool>,
    ) -> Result<bool> {
        if let Some(lost) = self.lost_at {
            ensure!(
                now.duration_since(lost) < RECONNECT_LIMIT,
                "HDR desktop did not return after a display switch"
            );
        }
        if let Some(retry) = self.retry_at {
            if now < retry {
                return Ok(false);
            }
            match reopen() {
                Ok(display) => {
                    self.active = Some(display);
                    self.retry_at = None;
                }
                Err(_) => {
                    // Most switches resolve in a few ticks. Back off for
                    // longer switches so we don't keep opening the driver.
                    let interval = if self
                        .lost_at
                        .is_some_and(|lost| now.duration_since(lost) >= Duration::from_secs(1))
                    {
                        200
                    } else {
                        40
                    };
                    self.retry_at = Some(now + Duration::from_millis(interval));
                    return Ok(false);
                }
            }
        }
        match grab(self.active.as_mut().context("display unavailable")?) {
            Ok(true) => {
                self.lost_at = None;
                Ok(true)
            }
            Ok(false) => Ok(false),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                self.active.take();
                self.lost_at.get_or_insert(now);
                self.retry_at = Some(now);
                *resets += 1;
                Ok(false)
            }
            Err(err) => Err(err.into()),
        }
    }
}

pub(super) fn capture(source: &Source, stop: &AtomicBool, writer: impl Write + Send) -> Result<()> {
    let settings = source.settings;
    let start = Instant::now();
    let phase = phase::mask(settings.width).context("uncalibrated desktop width")?;
    let gpu = Gpu::new(settings, &phase)?;
    prioritize_capture();
    let pool = (0..SLOTS)
        .map(|_| gpu.output())
        .collect::<Result<Vec<_>>>()?;
    gpu.check_color(&pool[0])?;
    let encoder = gpu.encoder()?;
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    let mut display = Display::new(gpu.duplicate(&source.monitor)?);
    let mut acquire = |resets: &mut u64, wait| {
        display.next(
            Instant::now(),
            resets,
            || gpu.duplicate(&source.monitor),
            |active| active.grab(&gpu, wait),
        )
    };
    // Capture the initial desktop before releasing the audio feeds. Never
    // sample an empty surface, including after a pointer-only notification.
    let opened = Instant::now();
    let mut startup_resets = 0;
    while !acquire(&mut startup_resets, 25)? {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        ensure!(
            opened.elapsed() < Duration::from_secs(2),
            "no HDR desktop frame"
        );
        // During startup there is no video clock yet to pace reopen attempts.
        if startup_resets > 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let _task = CaptureTask::enter();
    encode(&gpu, &pool, encoder, stop, writer, start, acquire)
}

// Only compressed CPU packets can queue behind a slow muxer. Keep GPU
// ownership fixed at SLOTS. The channel allocates slots, not packet buffers.
// Account for actual Vec capacity, including recycled large keyframe buffers.
const SMALL_QUEUE: usize = 8 * 1024 * 1024;
// The byte limit usually binds first. Leave headroom inside the existing
// 30 s audio queue, with no preallocation of compressed frame data.
const QUEUE_SECONDS: usize = crate::capture_engine::BURST_SECS as usize;
// A 1440p120 stream at high quality can exceed 200 MiB in a
// 15-second outage. The ceiling applies only with 16 GiB to spare.
const MAX_PENDING_BYTES: usize = 256 * 1024 * 1024;

#[derive(Default)]
struct PipeStats {
    pending: usize,
    peak_packets: usize,
    peak_bytes: usize,
    wait: Stage,
}

fn packet_budget(available: u64) -> usize {
    // At most 1/64 of spare memory above the small working queue.
    ((available / 64) as usize).clamp(SMALL_QUEUE, MAX_PENDING_BYTES)
}

fn available_packet_budget() -> usize {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut memory = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: dwLength describes the entire writable structure.
    if unsafe { GlobalMemoryStatusEx(&mut memory) }.is_ok() {
        packet_budget(memory.ullAvailPhys.min(memory.ullAvailPageFile))
    } else {
        SMALL_QUEUE
    }
}

struct Backlog {
    limit: usize,
    byte_limit: Option<usize>,
    pending: usize,
    bytes: usize,
}

impl Backlog {
    fn new(fps: u32) -> Self {
        Self {
            limit: (fps as usize * QUEUE_SECONDS).clamp(SLOTS, 240 * QUEUE_SECONDS),
            byte_limit: None,
            pending: 0,
            bytes: 0,
        }
    }

    fn full(&mut self, next: usize) -> bool {
        if self.pending == 0 {
            return false; // An unusually large keyframe still has to pass.
        }
        let total = self.bytes.saturating_add(next);
        // Only query the OS if the writer is already falling behind. New
        // clips and normal frames don't allocate or poll for spare memory.
        self.pending >= self.limit
            || (total > SMALL_QUEUE
                && total > *self.byte_limit.get_or_insert_with(available_packet_budget))
    }

    fn queue(&mut self, size: usize) {
        self.pending += 1;
        self.bytes += size;
    }

    fn release(&mut self, size: usize) {
        self.pending -= 1;
        self.bytes -= size;
        if self.bytes < SMALL_QUEUE / 2 {
            self.byte_limit = None;
        }
    }
}

/// Isolate the capture clock from short downstream stalls. Each queued
/// packet reserves one return slot until the writer releases ownership.
pub(super) fn encode(
    gpu: &Gpu,
    pool: &[Surface],
    encoder: Encoder,
    stop: &AtomicBool,
    mut writer: impl Write + Send,
    start: Instant,
    acquire: impl FnMut(&mut u64, u32) -> Result<bool>,
) -> Result<()> {
    use std::sync::mpsc::sync_channel;
    std::thread::scope(|scope| {
        let settings = gpu.settings;
        let mut backlog = Backlog::new(settings.fps);
        let (tx, packets) = sync_channel::<Packet>(backlog.limit);
        let (recycle, returned) = sync_channel(backlog.limit);
        let output = std::thread::Builder::new()
            .name("capture-output".into())
            .spawn_scoped(scope, move || -> std::io::Result<()> {
                let mut last_warning = None;
                for packet in packets {
                    let started = Instant::now();
                    super::packet::send(&mut writer, settings, packet.pts, &packet.data)?;
                    let elapsed = started.elapsed();
                    if elapsed >= Duration::from_millis(250)
                        && last_warning
                            .is_none_or(|t: Instant| t.elapsed() >= Duration::from_secs(30))
                    {
                        eprintln!(
                            "compressed video output blocked for {} ms at frame {}",
                            elapsed.as_millis(),
                            packet.pts
                        );
                        last_warning = Some(Instant::now());
                    }
                    if packet.pts == 0 {
                        eprintln!("tc.packet");
                    }
                    // In-flight count includes returns. This cannot block
                    // even during the final drain after the sender is gone.
                    let _ = recycle.send(packet);
                }
                Ok(())
            })?;
        let result = encode_frames(
            gpu,
            pool,
            encoder,
            stop,
            start,
            acquire,
            |packet, enc, pipe| {
                let size = packet.data.capacity();
                for spare in returned.try_iter() {
                    backlog.release(spare.data.capacity());
                    enc.recycle_packet(spare);
                }
                if backlog.full(size) {
                    let started = Instant::now();
                    loop {
                        let spare = returned
                            .recv()
                            .context("capture pipe closed while draining")?;
                        backlog.release(spare.data.capacity());
                        enc.recycle_packet(spare);
                        if !backlog.full(size) {
                            break;
                        }
                    }
                    pipe.wait.record(started);
                }
                backlog.queue(size);
                pipe.pending = backlog.pending;
                pipe.peak_packets = pipe.peak_packets.max(backlog.pending);
                pipe.peak_bytes = pipe.peak_bytes.max(backlog.bytes);
                tx.send(packet)
                    .map_err(|_| anyhow::anyhow!("capture pipe closed"))
            },
        );
        drop(tx);
        output
            .join()
            .map_err(|_| anyhow::anyhow!("capture output stopped"))??;
        result
    })
}

/// An encoder can run at exactly the requested rate, one or more ticks
/// behind. Repeating every overdue tick would then freeze video indefinitely.
/// A successful grab already owns one input (direct or copy-only) until the
/// next grab. Keep it bound until its original wall-clock tick, without an
/// extra surface, a second conversion or a change to A/V timing.
#[derive(Default)]
struct PendingInput {
    due: Option<u64>,
    last_poll: u64,
}

impl PendingInput {
    fn take(&mut self, frame: u64) -> bool {
        if self.due == Some(frame) {
            self.due = None;
            return true;
        }
        false
    }

    fn tick_at(elapsed: Duration, fps: u32) -> u64 {
        // Inverse of tick's rounded-down duration, including exact edges.
        (((elapsed.as_nanos() + 1) * u128::from(fps) - 1) / 1_000_000_000) as u64
    }

    fn should_poll(&self, elapsed: Duration, fps: u32) -> bool {
        self.due.is_none() && Self::tick_at(elapsed, fps) > self.last_poll
    }

    fn polled(&mut self, frame: u64, elapsed: Duration, fps: u32, acquired: bool) {
        self.last_poll = Self::tick_at(elapsed, fps);
        if acquired {
            self.due = Some(self.last_poll.max(frame + 1));
        }
    }
}

/// At most one acquisition per scheduled frame. If no input is due, reuse the previous
/// image without dispatching the HDR shader a second time.
fn encode_frames(
    gpu: &Gpu,
    pool: &[Surface],
    mut encoder: Encoder,
    stop: &AtomicBool,
    start: Instant,
    mut acquire: impl FnMut(&mut u64, u32) -> Result<bool>,
    mut output: impl FnMut(Packet, &mut Encoder, &mut PipeStats) -> Result<()>,
) -> Result<()> {
    let fps = gpu.settings.fps;
    ensure!(pool.len() == SLOTS, "incomplete capture pool");
    let clock = Instant::now();
    eprintln!("tc.start={}", start.elapsed().as_micros());
    let mut stats = Timings::default();
    let mut delivered = 0;
    let mut content = [0; SLOTS];
    let mut last_report = clock;
    let mut pending_input = PendingInput::default();
    while !stop.load(Ordering::Acquire) {
        let n = stats.frames;
        let next = tick(n, fps);
        if let Some(delay) = next.checked_sub(clock.elapsed()) {
            std::thread::sleep(delay);
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
        let before = Instant::now();
        let behind = clock.elapsed().saturating_sub(next);
        if behind >= Duration::from_secs(3) {
            // Include the final interval even when the process must exit.
            // A scheduler pause will show no corresponding long GPU stage.
            stats.report();
            anyhow::bail!(
                "capture stopped advancing ({} ms late at frame {n}, last stage times in us: acquire={} convert={} submit={} output={})",
                behind.as_millis(), stats.grab.last, stats.convert.last, stats.submit.last, stats.output.last
            );
        }
        // A late acquisition belongs to the current time. Preserve CFR and
        // wall-clock audio sync by reusing the previous converted surface for
        // missed deadlines; never tone-map a duplicate or speed up the clip.
        let overdue = n != 0 && behind >= tick(1, fps);
        let resets = stats.resets;
        let fresh = if n == 0 || pending_input.take(n) {
            true
        } else if overdue || pending_input.due.is_some() {
            stats.late += 1;
            false
        } else {
            acquire(&mut stats.resets, wait_ms(fps, behind))?
        };
        stats.recovering = !fresh && (stats.recovering || resets != stats.resets);
        if stop.load(Ordering::Acquire) {
            break;
        }
        stats.grab.record(before);
        let current = n as usize % SLOTS;
        let surface = &pool[current];
        ensure!(
            n - delivered < SLOTS as u64,
            "encoder did not release input"
        );
        let before = Instant::now();
        if fresh {
            gpu.convert(surface);
            stats.fresh += 1;
        } else if content[current] != stats.fresh {
            // A paused game (or static desktop) only needs to populate each
            // slot once. Do not schedule any graphics work on later repeats.
            gpu.repeat(&pool[(current + SLOTS - 1) % SLOTS], surface);
        }
        content[current] = stats.fresh;
        stats.convert.record(before);
        let mut frame = TextureFrame::new(&surface.encoder_input, n);
        frame.duration = 1;
        let before = Instant::now();
        encoder.send_texture(&frame).context("NVENC submit")?;
        stats.submit.record(before);
        stats.frames += 1;
        // Having submitted the previous image, it is safe to bind the
        // next one. Never wait for the compositor while catching up or
        // poll repeatedly during a burst of back-to-back submissions.
        if overdue && pending_input.should_poll(clock.elapsed(), fps) {
            let before = Instant::now();
            let resets = stats.resets;
            let grabbed = acquire(&mut stats.resets, 0)?;
            pending_input.polled(n, clock.elapsed(), fps, grabbed);
            stats.grab.record(before);
            stats.recovering |= resets != stats.resets;
        }
        let before = Instant::now();
        // A fixed two-frame delay can block the next grab on
        // a single slow GPU completion. Drain ready output in order, only
        // waiting if the next tick would reuse a still-owned texture.
        // Never spin or allocate additional surfaces to absorb a burst.
        while delivered < stats.frames {
            let pending = stats.frames - delivered;
            let packet = if pending == SLOTS as u64 {
                encoder.receive_packet_within(Duration::from_secs(2))?
            } else {
                encoder.receive_packet_within(Duration::ZERO)?
            };
            let Some(packet) = packet else {
                ensure!(pending < SLOTS as u64, "encoder stopped advancing");
                break;
            };
            ensure!(packet.pts == delivered, "unexpected NVENC reordering");
            output(packet, &mut encoder, &mut stats.pipe)?;
            delivered += 1;
        }
        stats.output.record(before);
        if last_report.elapsed() >= Duration::from_secs(1) {
            stats.report();
            last_report = Instant::now();
        }
    }
    encoder.finish()?;
    while let Some(packet) = encoder.receive_packet()? {
        ensure!(packet.pts == delivered, "unexpected final NVENC reordering");
        output(packet, &mut encoder, &mut stats.pipe)?;
        delivered += 1;
    }
    stats.report();
    ensure!(delivered == stats.frames, "incomplete NVENC drain");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_input_preserves_capture_time_even_if_the_encoder_never_catches_up() {
        for fps in [30, 60, 120] {
            for delay in [1, 2, 4, 8] {
                let mut pending = PendingInput::default();
                let mut delivered = Vec::new();
                for n in 1..=240 {
                    let elapsed = tick(n + delay, fps);
                    if pending.take(n) {
                        delivered.push(n);
                        assert!(!pending.take(n));
                    }
                    if pending.should_poll(elapsed, fps) {
                        pending.polled(n, elapsed, fps, true);
                        assert_eq!(pending.due, Some(n + delay));
                    }
                    // A held resource must not be released by another grab.
                    assert!(!pending.should_poll(elapsed + tick(1, fps), fps));
                }
                assert_eq!(
                    delivered,
                    (1 + delay..=240)
                        .step_by(delay as usize)
                        .collect::<Vec<_>>()
                );
            }
        }
    }

    #[test]
    fn catching_up_polls_once_per_wall_clock_tick_and_never_replays_an_empty_input() {
        for fps in [30, 60, 120] {
            let mut pending = PendingInput::default();
            for n in [1, 2, 119, 120, 7199, 5_184_000] {
                let start = tick(n, fps);
                let end = tick(n + 1, fps) - Duration::from_nanos(1);
                assert_eq!(PendingInput::tick_at(start, fps), n);
                assert_eq!(PendingInput::tick_at(end, fps), n);
                assert!(pending.should_poll(start, fps));
                pending.polled(0, start, fps, false);
                assert!(!pending.should_poll(end, fps));
                assert!(!pending.take(n));
            }
        }
    }

    #[test]
    fn packet_backlog_is_bounded_by_duration_and_allocation_size() {
        for fps in [30, 60, 120, 240] {
            let mut q = Backlog::new(fps);
            for _ in 0..fps as usize * QUEUE_SECONDS {
                assert!(!q.full(1200));
                q.queue(1200);
            }
            assert!(q.full(1));
            q.release(1200);
            assert!(!q.full(1));
        }
        assert_eq!(packet_budget(0), SMALL_QUEUE);
        assert_eq!(packet_budget(2 << 30), 32 << 20);
        assert_eq!(packet_budget(12 << 30), 192 << 20);
        assert_eq!(packet_budget(16 << 30), MAX_PENDING_BYTES);
        assert_eq!(packet_budget(48 << 30), MAX_PENDING_BYTES);
        let mut q = Backlog::new(60);
        q.byte_limit = Some(MAX_PENDING_BYTES);
        q.queue(MAX_PENDING_BYTES - 1);
        assert!(!q.full(1));
        assert!(q.full(2));
        q.release(MAX_PENDING_BYTES - 1);
        assert_eq!(q.byte_limit, None);
        q.byte_limit = Some(SMALL_QUEUE);
        q.queue(SMALL_QUEUE);
        assert!(q.full(1));
        q.release(SMALL_QUEUE);
        // A single unusually large IDR still has to go through.
        assert!(!q.full(MAX_PENDING_BYTES + 1));
        q.queue(MAX_PENDING_BYTES + 1);
        assert!(q.full(1));
    }

    #[test]
    fn display_loss_does_not_block_ticks_or_reset_the_timeout() {
        let first = Instant::now();
        let after = |ms| first + Duration::from_millis(ms);
        let mut d = Display::new(());
        let mut resets = 0;
        let lost = |_: &mut ()| Err(windows::core::Error::from_hresult(DXGI_ERROR_ACCESS_LOST));
        assert!(!d.next(first, &mut resets, || unreachable!(), lost).unwrap());
        assert!(!d
            .next(
                after(16),
                &mut resets,
                || anyhow::bail!("switching"),
                |_| unreachable!()
            )
            .unwrap());
        assert!(!d
            .next(
                after(33),
                &mut resets,
                || unreachable!(),
                |_| unreachable!()
            )
            .unwrap());
        // Re-opening is not a recovery until the replacement delivers pixels.
        assert!(!d
            .next(after(67), &mut resets, || Ok(()), |_| Ok(false))
            .unwrap());
        assert!(!d
            .next(after(84), &mut resets, || unreachable!(), lost)
            .unwrap());
        assert_eq!(resets, 2);
        assert!(d
            .next(
                first + RECONNECT_LIMIT,
                &mut resets,
                || Ok(()),
                |_| Ok(true)
            )
            .is_err());
    }

    #[test]
    fn a_new_frame_after_alt_tab_clears_the_recovery_deadline() {
        let start = Instant::now();
        let mut d = Display::new(1u32);
        let mut resets = 0;
        assert!(!d
            .next(
                start,
                &mut resets,
                || unreachable!(),
                |_| { Err(windows::core::Error::from_hresult(DXGI_ERROR_ACCESS_LOST)) }
            )
            .unwrap());
        assert!(d
            .next(
                start + Duration::from_secs(7),
                &mut resets,
                || Ok(2),
                |active| Ok(*active == 2)
            )
            .unwrap());
        assert!(!d
            .next(
                start + Duration::from_secs(30),
                &mut resets,
                || unreachable!(),
                |_| Ok(false)
            )
            .unwrap());
        assert_eq!(resets, 1);
    }
}
