//! One optional, video-only camera worker, independent from the game's encoders.
//! Its bounded fMP4 fragments arrive over a pipe. A dead recorder breaks the
//! pipe and anonymous spool files close automatically, even after a crash.
use crate::audio_feed::MediaClock;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};
use truongclips_core::facecam::{
    CameraDevice, CameraState, FacecamConfig, FacecamStatus, FacecamTrack, CAMERA_FOLDER,
};
use truongclips_media::camera::{
    background_ffmpeg, camera_input, native_camera_mode, CAMERA_FILTER,
};

const STALE_CAMERA: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(crate) struct Facecam {
    worker: Option<Worker>,
    // Remain visibly "stopping" until the process has been reaped. Do not
    // let a fast device change race the old driver handle.
    retiring: Weak<Stream>,
    replay_since: Option<Instant>,
}

struct Worker {
    device: CameraDevice,
    stream: Arc<Stream>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stream.stop.store(true, Ordering::Release);
        self.stream.signal.notify_all();
    }
}

#[derive(Default)]
struct Stream {
    history: Mutex<History>,
    stop: AtomicBool,
    signal: Condvar,
}

#[derive(Default)]
struct History {
    origin: Option<Instant>,
    header: Arc<[u8]>,
    chunks: VecDeque<Chunk>,
    recent: Option<Instant>,
    done: bool,
    error: Option<String>,
    retain: Duration,
    // A pending replay pins the requested moment before it waits for disk.
    // A recording pins its own start independently of the replay switch.
    leases: Vec<Weak<Instant>>,
    spool_bytes: u64,
    input_rate: Option<(Instant, u32)>,
}

#[derive(Clone)]
struct Chunk {
    file: Arc<Mutex<File>>,
    pos: u64,
    len: u64,
    start: Instant,
    end: Instant,
}

impl Stream {
    fn lock(&self) -> MutexGuard<'_, History> {
        self.history.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn window(
        self: &Arc<Self>,
        from: Instant,
        allowed: Instant,
        clock: Option<MediaClock>,
    ) -> Window {
        let from = Arc::new(from);
        let mut history = self.lock();
        history.leases.retain(|l| l.strong_count() > 0);
        history.leases.push(Arc::downgrade(&from));
        Window {
            stream: self.clone(),
            _pin: from,
            allowed,
            clock,
            cutoff: None,
        }
    }

    fn push(&self, chunk: Chunk) {
        let mut history = self.lock();
        let cutoff = chunk.end.checked_sub(history.retain);
        let oldest = history
            .leases
            .iter()
            .filter_map(Weak::upgrade)
            .map(|p| *p)
            .min();
        let cutoff = match (cutoff, oldest) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, _) => a,
        };
        let mut retired = Vec::new();
        while history
            .chunks
            .front()
            .is_some_and(|front| Some(front.end) <= cutoff)
        {
            if let Some(c) = history.chunks.pop_front() {
                history.spool_bytes = history.spool_bytes.saturating_sub(c.len);
                retired.push(c);
            }
        }
        history.recent = Some(Instant::now());
        history.spool_bytes = history.spool_bytes.saturating_add(chunk.len);
        history.chunks.push_back(chunk);
        drop(history);
        self.signal.notify_all();
        drop(retired);
    }

    /// The camera normally finishes a half-second fragment by the time
    /// gameplay is saved. If the spool is briefly behind, don't truncate
    /// a live track just because the missing tail exceeds one second.
    /// The gameplay file is already safe. Never hold the mutex while waiting.
    fn fragments_until(
        &self,
        end: Instant,
        cancel: Option<&AtomicBool>,
    ) -> MutexGuard<'_, History> {
        let mut h = self.lock();
        let started = Instant::now();
        while !h.done && !cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            let budget = match h.chunks.back() {
                Some(last) if last.end >= end => break,
                None if h.origin.is_none() => break,
                Some(_) if !self.stop.load(Ordering::Acquire) => {
                    // Don't wait beyond the live camera's own stall timeout.
                    let age = h.recent.map_or(STALE_CAMERA, |at| at.elapsed());
                    STALE_CAMERA
                        .saturating_sub(age)
                        .min(STALE_CAMERA.saturating_sub(started.elapsed()))
                }
                // No completed fragment yet, or a shutdown is in progress.
                _ => Duration::from_millis(720).saturating_sub(started.elapsed()),
            };
            if budget.is_zero() {
                break;
            }
            let timeout = if cancel.is_some() {
                budget.min(Duration::from_millis(80))
            } else {
                budget
            };
            (h, _) = self
                .signal
                .wait_timeout(h, timeout)
                .unwrap_or_else(|err| err.into_inner());
        }
        h
    }

    fn finished(&self, err: Option<String>) {
        let mut history = self.lock();
        history.done = true;
        history.error = err;
        self.signal.notify_all();
    }
}

impl Facecam {
    pub(crate) fn detach(&mut self) {
        self.replay_since = None;
        if let Some(old) = self.worker.take() {
            self.retiring = Arc::downgrade(&old.stream);
        }
    }

    fn stopping(&self) -> bool {
        self.retiring
            .upgrade()
            .is_some_and(|stream| !stream.lock().done)
    }

    pub(crate) fn sync(
        &mut self,
        config: &FacecamConfig,
        replay: bool,
        recording: bool,
        buffer_secs: u32,
        spool: &Path,
    ) {
        let replay = replay && config.replay;
        let recording = recording && config.recording;
        let requested = config
            .device
            .as_ref()
            .filter(|_| (replay || recording) && config.valid());
        let Some(device) = requested else {
            self.detach();
            return;
        };
        let retain = Duration::from_secs(if replay {
            u64::from(buffer_secs.min(3600)) + 12
        } else {
            2
        });
        if self
            .worker
            .as_ref()
            .is_none_or(|w| w.device.id != device.id)
        {
            self.detach();
            if self.stopping() {
                return;
            }
            let stream = Arc::new(Stream::default());
            stream.lock().retain = retain;
            let input_device = device.clone();
            let thread_stream = Arc::clone(&stream);
            let folder = spool.to_path_buf();
            let started = std::thread::Builder::new()
                .name("facecam".into())
                .spawn(move || {
                    let result = run_camera(&thread_stream, &folder, || {
                        #[cfg(target_os = "macos")]
                        if !truongclips_platform_mac::has_camera_permission() {
                            return Err(
                                "Allow Camera in System Settings, then choose Find cameras.".into(),
                            );
                        }
                        camera_input(&input_device, Some(&thread_stream.stop))
                    });
                    thread_stream.finished(result.err());
                });
            if started.is_err() {
                stream.finished(Some("Could not start the camera worker.".into()));
            }
            self.worker = Some(Worker {
                device: device.clone(),
                stream,
            });
        } else if let Some(w) = &self.worker {
            w.stream.lock().retain = retain;
        }
        self.replay_since = if replay {
            Some(self.replay_since.unwrap_or_else(Instant::now))
        } else {
            None
        };
    }

    pub(crate) fn replay(&self, end: Instant, secs: u32) -> Option<Window> {
        let since = self.replay_since?;
        if end <= since {
            return None;
        }
        let from = end
            .checked_sub(Duration::from_secs(u64::from(secs) + 6))
            .unwrap_or(since);
        Some(
            self.worker
                .as_ref()?
                .stream
                .window(from.max(since), since, None),
        )
    }

    pub(crate) fn recording(&self, clock: MediaClock) -> Option<Window> {
        let now = Instant::now();
        Some(self.worker.as_ref()?.stream.window(now, now, Some(clock)))
    }

    pub(crate) fn failed(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| w.stream.lock().done)
    }

    pub(crate) fn status_with_recording(&self, window: Option<&Window>) -> FacecamStatus {
        let mut status = self.status(window.is_some_and(Window::is_open));
        if let Some(w) = window {
            status.recording_ended = !w.is_open()
                || (status.state == CameraState::Unavailable && !w.failed_before_capture());
            if status.recording_ended {
                status.recording = false;
            }
            if self
                .worker
                .as_ref()
                .is_none_or(|worker| !Arc::ptr_eq(&worker.stream, &w.stream))
            {
                status.spool_bytes = status.spool_bytes.saturating_add(w.spool_bytes());
            }
        }
        status
    }
    pub(crate) fn status(&self, recording: bool) -> FacecamStatus {
        let Some(w) = &self.worker else {
            return if self.stopping() {
                FacecamStatus {
                    state: CameraState::Stopping,
                    ..FacecamStatus::default()
                }
            } else {
                FacecamStatus::default()
            };
        };
        let history = w.stream.lock();
        let state = if history.done {
            CameraState::Unavailable
        } else if history.recent.is_some() {
            CameraState::Live
        } else {
            CameraState::Starting
        };
        FacecamStatus {
            state,
            replay: self.replay_since.is_some(),
            recording,
            message: history.error.clone(),
            recording_ended: false,
            spool_bytes: history.spool_bytes,
            input_fps: history.input_rate.map(|(t, n)| {
                if t.elapsed() > Duration::from_secs(3) {
                    0
                } else {
                    n
                }
            }),
        }
    }
}

/// A clip only accesses footage from the period when its own switch was on.
pub(crate) struct Window {
    stream: Arc<Stream>,
    _pin: Arc<Instant>,
    allowed: Instant,
    clock: Option<MediaClock>,
    cutoff: Option<Instant>,
}

impl Window {
    /// A replay's newest finalized game segment can end before the hotkey
    /// during a display reset. Anchor the camera to the actual media end.
    /// Never extend a live camera across an unknown gap between generations.
    pub(crate) fn align_replay(
        &mut self,
        origin: Option<Instant>,
        last_media_end: Option<f64>,
        multiple_generations: bool,
    ) {
        let media_end = origin.and_then(|start| {
            start.checked_add(Duration::try_from_secs_f64(last_media_end?).ok()?)
        });
        if multiple_generations {
            if let Some(start) = origin {
                self.allowed = self.allowed.max(start);
            }
            if media_end.is_none() {
                // There may be only old game segments available. They predate
                // the current worker, so do not attach unrelated footage.
                self.cutoff = Some(self.allowed);
                return;
            }
        }
        self.cutoff = media_end;
    }

    pub(crate) fn spool_bytes(&self) -> u64 {
        self.stream.lock().spool_bytes
    }

    pub(crate) fn is_open(&self) -> bool {
        self.cutoff.is_none()
    }

    /// A camera that never came online has no footage to preserve. Permit
    /// reconnecting it on Retry without restarting the gameplay recording.
    pub(crate) fn failed_before_capture(&self) -> bool {
        let history = self.stream.lock();
        self.is_open() && history.done && !history.chunks.iter().any(|c| c.start >= self.allowed)
    }

    /// Switching off during a recording preserves the part already recorded.
    /// If replay keeps the same encoder alive, detach only the fragment
    /// references. Its rolling spool must still be free to expire newer data.
    pub(crate) fn seal(&mut self) {
        if !self.is_open() {
            return;
        }
        let end = Instant::now();
        self.cutoff = Some(end);
        if self.stream.stop.load(Ordering::Acquire) {
            return;
        }
        let mut frozen = {
            let h = self.stream.lock();
            History {
                chunks: h
                    .chunks
                    .iter()
                    .filter(|c| c.start >= self.allowed && c.start < end)
                    .cloned()
                    .collect(),
                header: h.header.clone(),
                done: true,
                ..History::default()
            }
        };
        frozen.spool_bytes = frozen.chunks.iter().map(|chunk| chunk.len).sum();
        self.stream = Arc::new(Stream {
            history: Mutex::new(frozen),
            ..Stream::default()
        });
        self._pin = Arc::new(end);
    }

    fn interval(&self, end: Instant, duration: Duration) -> Option<(Instant, Instant)> {
        let until = self.cutoff.map_or(end, |limit| end.min(limit));
        let origin = if let Some(clock) = &self.clock {
            clock.origin().or_else(|| end.checked_sub(duration))?
        } else {
            until.checked_sub(duration)?
        };
        let until = origin.checked_add(duration)?.min(until);
        (until > origin && until > self.allowed).then_some((origin, until))
    }

    pub(crate) fn save(
        &self,
        dest: &Path,
        end: Instant,
        duration_ms: i64,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<FacecamTrack>, String> {
        if duration_ms <= 0
            || end <= self.allowed
            || cancel.is_some_and(|c| c.load(Ordering::Acquire))
        {
            return Ok(None);
        }
        let duration = Duration::from_millis(duration_ms as u64);
        let Some((origin, end)) = self.interval(end, duration) else {
            return Ok(None);
        };
        let (header, chunks) = {
            let history = self.stream.fragments_until(end, cancel);
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                return Ok(None);
            }
            let selected = history
                .chunks
                .iter()
                .filter(|c| c.end > origin && c.start >= self.allowed && c.start < end)
                .cloned()
                .collect::<Vec<_>>();
            (history.header.clone(), selected)
        };
        let (Some(first), Some(last)) = (chunks.first(), chunks.last()) else {
            return Ok(None);
        };
        let duration = last.end.min(end).saturating_duration_since(first.start);
        if duration < Duration::from_millis(34) {
            return Ok(None);
        }
        // Keep up to half a second of keyframe preroll in the companion only.
        // Both playback and export seek by this signed offset.
        let offset_ms = if first.start >= origin {
            first.start.duration_since(origin).as_millis() as i64
        } else {
            -(origin.duration_since(first.start).as_millis() as i64)
        };
        let mut track = FacecamTrack {
            id: uuid::Uuid::new_v4(),
            offset_ms,
            duration_ms: duration.as_millis() as i64,
            bytes: 0,
        };
        let path = track.path(dest).ok_or("Invalid facecam folder.")?;
        let folder = path.parent().ok_or("Missing facecam folder.")?;
        let io_err = |e: io::Error| e.to_string();
        if let Err(e) = std::fs::create_dir(folder) {
            if e.kind() != io::ErrorKind::AlreadyExists {
                return Err(e.to_string());
            }
        }
        if !std::fs::symlink_metadata(folder).is_ok_and(|m| m.is_dir() && !m.is_symlink())
            || folder.file_name().is_none_or(|n| n != CAMERA_FOLDER)
        {
            return Err("Unsafe facecam folder.".into());
        }
        let tmp = tempfile::Builder::new()
            .suffix(".tmp")
            .tempfile_in(folder)
            .map_err(io_err)?
            .into_temp_path();
        write_track(&tmp, header, chunks, duration, cancel)?;
        track.bytes = std::fs::metadata(&tmp).map_err(io_err)?.len();
        if track.bytes < 512 {
            return Err("Incomplete camera track.".into());
        }
        tmp.persist_noclobber(&path).map_err(|e| e.to_string())?;
        Ok(Some(track))
    }
}

fn feed_track(mut output: impl Write, header: &[u8], chunks: Vec<Chunk>) -> io::Result<()> {
    output.write_all(header)?;
    let mut scratch = Vec::new();
    for chunk in chunks {
        scratch.resize(chunk.len as usize, 0);
        {
            let mut f = chunk.file.lock().unwrap_or_else(|e| e.into_inner());
            f.seek(SeekFrom::Start(chunk.pos))?;
            f.read_exact(&mut scratch)?;
        }
        output.write_all(&scratch)?;
    }
    Ok(())
}

fn camera_command(args: &[String]) -> Result<Command, String> {
    let mut cmd = background_ffmpeg(args)?;
    cmd.stdin(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // When all cores are busy a below-normal process can miss the entire
        // save deadline before reading the pipe. Start both live capture and
        // its video-only stream copy at normal priority. Exports are separate.
        cmd.creation_flags(crate::capture_engine::LIVE_CAPTURE_FLAGS);
    }
    Ok(cmd)
}

fn start_camera_copy(path: &Path, duration: Duration) -> Result<Guard, String> {
    let mut cmd = camera_command(&[])?;
    cmd.args([
        "-y",
        "-hide_banner",
        "-v",
        "error",
        "-nostdin",
        "-i",
        "pipe:0",
        "-map",
        "0:v:0",
        "-c:v",
        "copy",
        "-an",
        "-map_metadata",
        "-1",
        "-t",
        &format!("{:.6}", duration.as_secs_f64()),
        // Local companion files are seekable. Leave the index at the end
        // to avoid rewriting the entire camera recording on stop.
        "-f",
        "mp4",
    ])
    .arg(path)
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    cmd.spawn().map(Guard).map_err(|e| e.to_string())
}

fn write_track(
    path: &Path,
    header: Arc<[u8]>,
    chunks: Vec<Chunk>,
    duration: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    let mut child = start_camera_copy(path, duration)?;
    let output = child.0.stdin.take().ok_or("No facecam input pipe.")?;
    let writer = std::thread::Builder::new()
        .name("facecam-copy".into())
        .spawn(move || feed_track(output, &header, chunks))
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(20 + (duration.as_secs() / 10).min(900));
    let result = loop {
        if let Some(exit) = child.0.try_wait().map_err(|e| e.to_string())? {
            break exit.success();
        }
        if Instant::now() > deadline || cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            break false;
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    drop(child);
    let fed = writer
        .join()
        .is_ok_and(|r| r.is_ok() || r.is_err_and(|e| e.kind() == io::ErrorKind::BrokenPipe));
    if result && fed {
        Ok(())
    } else {
        Err("Could not finish the camera track.".into())
    }
}

struct Guard(Child);

impl Drop for Guard {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn run_camera(
    shared: &Arc<Stream>,
    folder: &Path,
    input: impl FnOnce() -> Result<Vec<String>, String>,
) -> Result<(), String> {
    let stop = || shared.stop.load(Ordering::Acquire);
    if stop() {
        return Ok(());
    }
    let args = input()?;
    if let Some(native) = native_camera_mode(&args) {
        let result = capture_camera(shared, folder, native);
        // A failed format negotiation produces no frames. Retry that
        // exact device once using its driver defaults. Never reopen a
        // disconnected live stream or retry after consent was withdrawn.
        if result.is_ok() || stop() || shared.lock().origin.is_some() {
            return result;
        }
    }
    if stop() {
        return Ok(());
    }
    capture_camera(shared, folder, args)
}

fn capture_camera(
    shared: &Arc<Stream>,
    folder: &Path,
    mut args: Vec<String>,
) -> Result<(), String> {
    let stop = || shared.stop.load(Ordering::Acquire);
    let filter = format!(
        r"metadata=mode=add:key=tc:value=start:enable='not(mod(n,30))',metadata=mode=print:key=tc:file='pipe\:2':direct=1:enable='not(mod(n,30))',setpts=PTS-STARTPTS,fps=30,{CAMERA_FILTER}"
    );
    // A single x264 thread at 360p avoids competing for a
    // hardware encoding session. Closed, half-second GOPs can be copied.
    args.extend(
        [
            "-vf",
            &filter,
            "-c:v",
            "libx264",
            "-threads:v",
            "1",
            "-preset",
            "veryfast",
            "-tune",
            "zerolatency",
            "-crf",
            "21",
            "-maxrate",
            "2M",
            "-bufsize",
            "3M",
            "-g",
            "15",
            "-bf",
            "0",
            "-sc_threshold",
            "0",
            "-video_track_timescale",
            "30000",
            "-movflags",
            "empty_moov+default_base_moof+frag_keyframe+skip_trailer",
            "-f",
            "mp4",
            "pipe:1",
        ]
        .map(String::from),
    );
    let mut cmd = camera_command(&args)?;
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stop() {
        return Ok(());
    }
    let failure =
        "Camera unavailable. Check permissions, close other camera apps and retry in Settings.";
    let mut child = Guard(cmd.spawn().map_err(|_| failure)?);
    let err = child.0.stderr.take().ok_or(failure)?;
    let pipe = child.0.stdout.take().ok_or(failure)?;
    let clock = Arc::clone(shared);
    let time = std::thread::Builder::new()
        .name("facecam-clock".into())
        .spawn(move || {
            // Sample every 30th input frame before the constant-rate filter.
            // Only the elapsed interval reaches the UI, never device details.
            let mut previous: Option<Instant> = None;
            let mut lines = BufReader::new(err);
            let mut line = Vec::new();
            while let Ok(n) = lines.read_until(b'\n', &mut line) {
                if n == 0 {
                    break;
                }
                if line.starts_with(b"tc=start") {
                    let now = Instant::now();
                    let mut h = clock.lock();
                    h.origin.get_or_insert(now);
                    if let Some(prev) = previous.replace(now) {
                        let secs = now.duration_since(prev).as_secs_f64();
                        if secs >= 0.05 {
                            h.input_rate = Some((now, (30.0 / secs).round() as u32));
                        }
                    }
                }
                line.clear();
            }
        })
        .map_err(|_| failure)?;
    let stream = Arc::clone(shared);
    let folder = folder.to_path_buf();
    let reader = std::thread::Builder::new()
        .name("facecam-spool".into())
        .spawn(move || read_fragments(pipe, &folder, &stream))
        .map_err(|_| failure)?;
    let started = Instant::now();
    loop {
        if stop() {
            if let Some(mut cmd) = child.0.stdin.take() {
                let _ = cmd.write_all(b"q\n");
            }
            let deadline = Instant::now() + Duration::from_millis(550);
            while Instant::now() < deadline && matches!(child.0.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(20));
            }
            break;
        }
        if reader.is_finished() || !matches!(child.0.try_wait(), Ok(None)) {
            break;
        }
        let h = shared.lock();
        if h.recent.map_or_else(
            || started.elapsed() > Duration::from_secs(12),
            |t| t.elapsed() > STALE_CAMERA,
        ) {
            break;
        }
        let _guard = shared
            .signal
            .wait_timeout_while(h, Duration::from_millis(400), |_| !stop());
    }
    drop(child);
    let _ = time.join();
    let outcome = reader.join();
    if !stop() || !matches!(outcome, Ok(Ok(()))) {
        Err(failure.into())
    } else {
        Ok(())
    }
}

// FFmpeg writes an initialization segment followed by independently decodable
// moof/mdat pairs. Bound lengths and validate time boxes before allocating.
// The fragment data is never decoded, copied into a GPU texture or sent to IPC.
fn read_box(reader: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0u8; 8];
    if reader.read(&mut header[..1])? == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut header[1..])?;
    let n = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
    if !(8..=2 * 1024 * 1024).contains(&n) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = Vec::from(header);
    data.resize(n, 0);
    reader.read_exact(&mut data[8..])?;
    Ok(Some(data))
}

fn sub_box<'a>(data: &'a [u8], tag: &[u8; 4]) -> Option<&'a [u8]> {
    let mut tail = data.get(8..)?;
    while tail.len() >= 8 {
        let n = u32::from_be_bytes(tail.get(..4)?.try_into().ok()?) as usize;
        if n < 8 {
            return None;
        }
        if tail.get(4..8)? == tag {
            return tail.get(..n);
        }
        tail = tail.get(n..)?;
    }
    None
}

fn timing(fragment: &[u8]) -> Option<(Duration, Duration)> {
    let track = sub_box(fragment, b"traf")?;
    let tfdt = sub_box(track, b"tfdt")?;
    let base = match tfdt.get(8)? {
        1 => u64::from_be_bytes(tfdt.get(12..20)?.try_into().ok()?),
        0 => u64::from(u32::from_be_bytes(tfdt.get(12..16)?.try_into().ok()?)),
        _ => return None,
    };
    let trun = sub_box(track, b"trun")?;
    let samples = u32::from_be_bytes(trun.get(12..16)?.try_into().ok()?);
    if !(1..=15).contains(&samples) || base > 30_000 * 86400 * 365 {
        return None;
    }
    let pts = |n: u64| Duration::from_secs_f64(n as f64 / 30_000.0);
    Some((pts(base), pts(base + u64::from(samples) * 1000)))
}

fn read_fragments(pipe: impl Read, dir: &Path, stream: &Stream) -> io::Result<()> {
    let mut input = BufReader::new(pipe);
    let bad = || io::Error::from(io::ErrorKind::InvalidData);
    let mut header = Vec::new();
    for tag in [b"ftyp", b"moov"] {
        let b = read_box(&mut input)?.ok_or_else(bad)?;
        if &b[4..8] != tag {
            return Err(bad());
        }
        header.extend_from_slice(&b);
    }
    stream.lock().header = header.into();
    let mut spool = None;
    let mut position = 0;
    let mut prev_end = Duration::ZERO;
    while let Some(moof) = read_box(&mut input)? {
        if &moof[4..8] != b"moof" {
            return Err(bad());
        }
        let (start, end) = timing(&moof).ok_or_else(bad)?;
        if start != prev_end {
            return Err(bad());
        }
        let data = read_box(&mut input)?.ok_or_else(bad)?;
        if &data[4..8] != b"mdat" {
            return Err(bad());
        }
        let origin = *stream
            .lock()
            .origin
            .get_or_insert_with(|| Instant::now().checked_sub(end).unwrap_or_else(Instant::now));
        // An anonymous block holds up to ~30 seconds. Handles grow with the
        // retained recording length, not the number of individual fragments.
        if position >= 4 * 1024 * 1024 || spool.is_none() {
            spool = Some(Arc::new(Mutex::new(tempfile::tempfile_in(dir)?)));
            position = 0;
        }
        let file = spool.as_ref().ok_or_else(bad)?.clone();
        let len = (moof.len() + data.len()) as u64;
        {
            let mut out = file.lock().unwrap_or_else(|e| e.into_inner());
            out.seek(SeekFrom::Start(position))?;
            out.write_all(&moof)?;
            out.write_all(&data)?;
        }
        stream.push(Chunk {
            file,
            pos: position,
            len,
            start: origin + start,
            end: origin + end,
        });
        position += len;
        prev_end = end;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    #[ignore = "requires the bundled FFmpeg, waits for synthetic pipe input"]
    fn camera_copy_starts_at_normal_priority_before_the_first_fragment() {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::Threading::{GetPriorityClass, NORMAL_PRIORITY_CLASS};

        let dir = tempfile::tempdir().unwrap();
        let child =
            start_camera_copy(&dir.path().join("test.mp4"), Duration::from_secs(2)).unwrap();
        assert!(child.0.stdin.is_some());
        // SAFETY: Guard owns the process and keeps its input pipe open.
        let priority = unsafe { GetPriorityClass(HANDLE(child.0.as_raw_handle())) };
        assert_eq!(priority, NORMAL_PRIORITY_CLASS.0);
    }

    fn fake(stream: &Arc<Stream>, start: Instant) -> Facecam {
        Facecam {
            worker: Some(Worker {
                device: CameraDevice {
                    id: "fixture".to_string(),
                    name: "Generated input".to_string(),
                },
                stream: stream.clone(),
            }),
            replay_since: Some(start),
            retiring: Weak::new(),
        }
    }

    #[test]
    fn switches_are_independent_and_detaching_interrupts_worker() {
        let s = Arc::new(Stream::default());
        let first = Instant::now();
        let mut bus = fake(&s, first);
        let opts = FacecamConfig {
            replay: true,
            recording: true,
            device: Some(bus.worker.as_ref().unwrap().device.clone()),
        };
        bus.sync(&opts, false, true, 20, Path::new("."));
        assert!(bus.replay(Instant::now(), 5).is_none());
        assert!(!s.stop.load(Ordering::Acquire));
        let session = bus.recording(MediaClock::with_origin(first)).unwrap();
        bus.sync(&opts, true, true, 20, Path::new("."));
        assert!(bus.replay(first, 5).is_none());
        let replay = bus.replay(first + Duration::from_secs(3), 5).unwrap();
        assert!(Arc::ptr_eq(&session.stream, &replay.stream));
        bus.sync(&opts, true, false, 20, Path::new("."));
        assert!(!s.stop.load(Ordering::Acquire));
        bus.sync(&opts, false, false, 20, Path::new("."));
        assert!(s.stop.load(Ordering::Acquire));
        assert_eq!(bus.status(false).state, CameraState::Stopping);
        assert!(!session.failed_before_capture());
        s.finished(Some("disconnected".into()));
        assert_eq!(bus.status(false), FacecamStatus::default());
        assert!(session.failed_before_capture());
    }

    #[test]
    fn camera_fragment_reader_is_bounded() {
        assert!(read_box(&mut &b"\xff\xff\xff\xffmdat"[..]).is_err());
        assert!(read_box(&mut &b"\x00\x00\x00\x01mdat"[..]).is_err());
        assert!(read_box(&mut &b"\x00\x00\x00\x0cmdat1"[..]).is_err());
        assert!(timing(&[0; 16]).is_none());
    }

    #[test]
    fn reaction_window_holds_the_complete_camera_until_a_fresh_lease_takes_over() {
        let t = Instant::now();
        let s = Arc::new(Stream::default());
        let file = Arc::new(Mutex::new(tempfile::tempfile().unwrap()));
        let cam = fake(&s, t);
        s.lock().retain = Duration::from_secs(72);
        let at = |i: u64| t + Duration::from_secs(i);
        let push = |i: u64| {
            s.push(Chunk {
                file: file.clone(),
                pos: 0,
                len: 10,
                start: at(i),
                end: at(i + 1),
            })
        };
        (0..60).for_each(&push);
        let lease = cam.replay(at(90), 90).unwrap();
        (60..90).for_each(&push);
        let snapshot = cam.replay(at(90), 90).unwrap();
        drop(lease);
        assert_eq!(s.lock().chunks.front().unwrap().start, t);
        assert_eq!(cam.status(false).spool_bytes, 900);
        drop(snapshot);
        push(90);
        assert_eq!(s.lock().chunks.len(), 72);
        assert_eq!(cam.status(false).spool_bytes, 720);
    }

    #[test]
    fn spool_releases_old_chunks_after_queued_writer_finishes() {
        let now = Instant::now();
        let file = Arc::new(Mutex::new(tempfile::tempfile().unwrap()));
        let s = Arc::new(Stream::default());
        s.lock().retain = Duration::from_secs(2);
        let lease = s.window(now, now, None);
        let add = |i: u64| {
            s.push(Chunk {
                file: file.clone(),
                pos: 0,
                len: 0,
                start: now + Duration::from_secs(i),
                end: now + Duration::from_secs(i + 1),
            })
        };
        for i in 0..600 {
            add(i);
        }
        assert_eq!(s.lock().chunks.len(), 600);
        drop(lease);
        add(600);
        assert_eq!(s.lock().chunks.len(), 2);
    }

    fn generated_camera(dir: &Path) -> (Facecam, Window, Instant, i64) {
        let s = Arc::new(Stream::default());
        let t = Instant::now();
        let cam = fake(&s, t);
        let session = cam.recording(MediaClock::with_origin(t)).unwrap();
        // Finite pipe simulates a camera being unplugged after 7.2 seconds.
        let run = run_camera(&s, dir, || {
            Ok([
                "-filter_threads",
                "1",
                "-hide_banner",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=640x480:rate=30:duration=7.2",
                "-an",
            ]
            .map(String::from)
            .to_vec())
        });
        s.finished(run.err());
        let start = s.lock().origin.unwrap();
        assert_eq!(s.lock().chunks.len(), 15);
        (
            cam,
            session,
            start + Duration::from_millis(6367),
            start.duration_since(t).as_millis() as i64,
        )
    }

    pub(crate) fn generated_replay(dir: &Path) -> (Window, Instant) {
        let (cam, _session, end, _) = generated_camera(dir);
        (cam.replay(end, 3).unwrap(), end)
    }

    #[test]
    #[ignore = "requires the bundled FFmpeg and FFprobe, uses only synthetic video"]
    fn generated_camera_covers_replay_and_session_with_one_encoder() {
        let d = tempfile::tempdir().unwrap();
        let (cam, session, end, expected_offset) = generated_camera(d.path());
        let replay = cam.replay(end, 3).unwrap();
        let dest = d.path().join("game.mp4");
        std::fs::write(&dest, b"original is unchanged").unwrap();
        let play = replay.save(&dest, end, 3000, None).unwrap().unwrap();
        assert_eq!(play.offset_ms, -367);
        assert_eq!(play.duration_ms, 3367);
        let record = session.save(&dest, end, 12000, None).unwrap().unwrap();
        assert_ne!(play.id, record.id);
        assert_eq!(record.offset_ms, expected_offset);
        for track in [play, record] {
            let file = track.path(&dest).unwrap();
            let probe = truongclips_media::probe_clip(&file).unwrap();
            assert_eq!(
                (probe.width, probe.height, probe.codec.as_str()),
                (640, 360, "h264")
            );
            assert!(
                (probe.duration_ms - track.duration_ms).abs() < 40,
                "{}",
                probe.duration_ms
            );
            assert!(probe.tracks.is_empty());
        }
        let canceled = AtomicBool::new(true);
        assert!(session
            .save(&dest, end, 7500, Some(&canceled))
            .unwrap()
            .is_none());
        assert_eq!(std::fs::read(&dest).unwrap(), b"original is unchanged");
        assert_eq!(
            std::fs::read_dir(d.path().join(CAMERA_FOLDER))
                .unwrap()
                .count(),
            2
        );
    }
    #[test]
    #[ignore = "requires the bundled FFmpeg and FFprobe, uses only synthetic video"]
    fn a_delayed_camera_spool_preserves_the_replay_tail() {
        let d = tempfile::tempdir().unwrap();
        let (cam, _session, end, _) = generated_camera(d.path());
        let replay = cam.replay(end, 3).unwrap();
        let stream = &replay.stream;
        let dest = d.path().join("game.mp4");
        std::fs::write(&dest, b"clean gameplay").unwrap();
        // Delay the last fragments as if the spool were waiting on storage.
        // At save time only 5 of the requested 6.367 seconds have arrived.
        let tail = {
            let mut history = stream.lock();
            let tail = history.chunks.split_off(10);
            history.spool_bytes = history.chunks.iter().map(|c| c.len).sum();
            history.done = false;
            history.recent = Some(Instant::now());
            tail
        };
        let track = std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(850));
                for part in tail {
                    stream.push(part);
                }
                stream.finished(None);
            });
            replay.save(&dest, end, 3000, None).unwrap().unwrap()
        });
        let probe = truongclips_media::probe_clip(&track.path(&dest).unwrap()).unwrap();
        assert_eq!(track.offset_ms, -367);
        assert!((probe.duration_ms + track.offset_ms - 3000).abs() < 40);
        assert!(probe.tracks.is_empty());
        assert_eq!(std::fs::read(&dest).unwrap(), b"clean gameplay");
    }

    #[test]
    fn capture_reset_never_places_new_camera_frames_over_a_previous_game() {
        let s = Arc::new(Stream::default());
        let start = Instant::now();
        let cam = fake(&s, start);
        let trigger = start + Duration::from_secs(12);
        let game = start + Duration::from_secs(7);
        let mut replay = cam.replay(trigger, 10).unwrap();
        replay.align_replay(Some(game), Some(3.5), true);
        let (first, last) = replay.interval(trigger, Duration::from_secs(10)).unwrap();
        assert_eq!(replay.allowed, game);
        assert_eq!(first, start + Duration::from_millis(500));
        assert_eq!(last, game + Duration::from_millis(3500));
        replay.align_replay(Some(game), None, true);
        assert!(replay.interval(trigger, Duration::from_secs(10)).is_none());
        let mut fresh = cam.replay(trigger, 5).unwrap();
        fresh.align_replay(Some(game), Some(7.0), false);
        assert_eq!(
            fresh.interval(trigger, Duration::from_secs(5)),
            Some((game, trigger))
        );
    }

    #[test]
    fn a_live_camera_can_finish_a_delayed_tail_but_a_stale_camera_cannot_block_a_save() {
        let s = Stream::default();
        let end = Instant::now();
        let begin = end - Duration::from_secs(3);
        let file = Arc::new(Mutex::new(tempfile::tempfile().unwrap()));
        let push = |i: u64| {
            s.push(Chunk {
                file: Arc::clone(&file),
                pos: 0,
                len: 10,
                start: begin + Duration::from_millis(i * 500),
                end: begin + Duration::from_millis((i + 1) * 500),
            })
        };
        s.lock().retain = Duration::from_secs(6);
        for i in 0..3 {
            push(i);
        }
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(25));
                for i in 3..6 {
                    push(i);
                }
            });
            let h = s.fragments_until(end, None);
            assert_eq!(h.chunks.back().unwrap().end, end);
        });
        let future = end + Duration::from_millis(500);
        let cancelled = AtomicBool::new(true);
        assert_eq!(s.fragments_until(future, Some(&cancelled)).chunks.len(), 6);
        s.lock().recent = Some(Instant::now() - STALE_CAMERA);
        let before = Instant::now();
        assert_eq!(s.fragments_until(future, None).chunks.len(), 6);
        assert!(before.elapsed() < Duration::from_secs(1));
        s.finished(Some("unplugged".into()));
        assert_eq!(s.fragments_until(future, None).chunks.len(), 6);
    }

    #[test]
    fn disconnect_before_first_frame_allows_retry_but_later_keeps_the_recorded_part() {
        let start = Instant::now() - Duration::from_secs(5);
        for arrived in [false, true] {
            let stream = Arc::new(Stream::default());
            let mut bus = fake(&stream, start);
            let mut recording = stream.window(start, start, Some(MediaClock::with_origin(start)));
            if arrived {
                stream.push(Chunk {
                    file: Arc::new(Mutex::new(tempfile::tempfile().unwrap())),
                    pos: 0,
                    len: 11,
                    start,
                    end: start + Duration::from_millis(500),
                });
            }
            stream.finished(Some("Camera disconnected.".into()));
            let status = bus.status_with_recording(Some(&recording));
            assert_eq!(status.state, CameraState::Unavailable);
            assert_eq!(status.recording_ended, arrived);
            assert_eq!(recording.failed_before_capture(), !arrived);
            if arrived {
                bus.detach();
                recording.seal();
                let replay = fake(&Arc::new(Stream::default()), Instant::now());
                let status = replay.status_with_recording(Some(&recording));
                assert!(status.replay && status.recording_ended && !status.recording);
                assert_eq!(status.spool_bytes, 11);
            }
        }
    }

    #[test]
    fn stopping_a_camera_mid_recording_preserves_earlier_frames_without_pinning_replay() {
        let s = Arc::new(Stream::default());
        let start = Instant::now() - Duration::from_secs(60);
        let file = Arc::new(Mutex::new(tempfile::tempfile().unwrap()));
        let mut rec = s.window(start, start, Some(MediaClock::with_origin(start)));
        let chunk = |i: u64| Chunk {
            file: file.clone(),
            pos: 0,
            len: 0,
            start: start + Duration::from_secs(i),
            end: start + Duration::from_secs(i + 1),
        };
        s.push(chunk(1));
        s.push(chunk(2));
        rec.seal();
        assert!(!rec.is_open());
        let stopped = rec.cutoff.unwrap();
        s.push(chunk(61));
        rec.seal();
        assert_eq!(s.lock().chunks.len(), 1);
        assert_eq!(rec.stream.lock().chunks.len(), 2);
        assert_eq!(
            rec.interval(start + Duration::from_secs(120), Duration::from_secs(120)),
            Some((start, stopped))
        );
    }

    fn realtime_source(s: &Arc<Stream>, dir: &Path) -> std::thread::JoinHandle<Result<(), String>> {
        let stream = s.clone();
        let folder = dir.to_owned();
        std::thread::spawn(move || {
            let outcome = run_camera(&stream, &folder, || {
                Ok([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-nostats",
                    "-filter_threads",
                    "1",
                    "-threads",
                    "1",
                    "-use_wallclock_as_timestamps",
                    "1",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=640x480:rate=30,realtime",
                    "-map",
                    "0:v:0",
                    "-an",
                    "-sn",
                    "-dn",
                ]
                .map(String::from)
                .to_vec())
            });
            stream.finished(outcome.as_ref().err().cloned());
            outcome
        })
    }

    #[test]
    #[ignore = "92 second real-time synthetic replay, requires FFmpeg and ffprobe"]
    fn full_reaction_save_keeps_the_first_minute_without_a_recording() {
        let dir = tempfile::tempdir().unwrap();
        let s = Arc::new(Stream::default());
        s.lock().retain = Duration::from_secs(72);
        let cam = fake(&s, Instant::now());
        let worker = realtime_source(&s, dir.path());
        let (guard, _) = s
            .signal
            .wait_timeout_while(s.lock(), Duration::from_secs(12), |h| {
                h.recent.is_none() && !h.done
            })
            .unwrap();
        let t = guard.origin.unwrap();
        drop(guard);
        let at = |sec| t + Duration::from_secs(sec);
        let wait = |sec| std::thread::sleep(at(sec).saturating_duration_since(Instant::now()));
        let dest = dir.path().join("source.mp4");
        std::fs::write(&dest, b"clean gameplay").unwrap();
        wait(61);
        // The trigger must protect the full interval, including the time
        // spent waiting for the end of post-roll.
        let lease = cam.replay(at(91), 90).unwrap();
        let cancelled = cam.replay(at(61), 60).unwrap();
        let flag = AtomicBool::new(true);
        assert!(cancelled
            .save(&dest, at(61), 60000, Some(&flag))
            .unwrap()
            .is_none());
        drop(cancelled);
        // A second command arrives during post-roll. Cover past footage.
        wait(71);
        let past = cam.replay(at(41), 10).unwrap();
        let track = past.save(&dest, at(41), 10000, None).unwrap().unwrap();
        assert!((track.duration_ms + track.offset_ms - 10000).abs() < 80);
        drop(past);
        wait(91);
        let snapshot = cam.replay(at(91), 90).unwrap();
        drop(lease);
        let started = Instant::now();
        let track = snapshot.save(&dest, at(91), 90000, None).unwrap().unwrap();
        let elapsed = started.elapsed();
        let info = truongclips_media::probe_clip(&track.path(&dest).unwrap()).unwrap();
        eprintln!("Full reaction: {} ms, offset {} ms, {} fps, {} bytes, finalized in {:?}, camera input {:?} fps, retained {} bytes",
            info.duration_ms, track.offset_ms, info.fps, track.bytes, elapsed, cam.status(false).input_fps, snapshot.spool_bytes());
        assert!((info.duration_ms + track.offset_ms - 90000).abs() < 80);
        assert!(track.offset_ms <= 0 && track.offset_ms >= -500);
        assert_eq!((info.width, info.height), (640, 360));
        assert!((info.fps - 30.0).abs() < 0.1);
        assert!(info.tracks.is_empty());
        assert_eq!(std::fs::read(&dest).unwrap(), b"clean gameplay");
        drop(snapshot);
        wait(93);
        assert!(s.lock().chunks.len() <= 146);
        drop(cam);
        worker.join().unwrap().unwrap();
        assert!(s.lock().done);
    }

    // Run with TRUONGCLIPS_CAMERA_TEST_SECS=120 for a longer soak. This
    // exercises the real pipe, storage and cancellation paths without opening
    // any camera, microphone, game or desktop.
    #[test]
    #[ignore = "real-time synthetic camera and concurrent remuxes, requires FFmpeg"]
    fn live_camera_saves_during_recording_without_stalling_or_leaking_frames() {
        let seconds = std::env::var("TRUONGCLIPS_CAMERA_TEST_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(10)
            .clamp(8, 300);
        let dir = tempfile::tempdir().unwrap();
        let s = Arc::new(Stream::default());
        s.lock().retain = Duration::from_secs(3);
        let before = Instant::now();
        let cam = fake(&s, before);
        let session = cam.recording(MediaClock::with_origin(before)).unwrap();
        let worker = realtime_source(&s, dir.path());
        let (guard, _) = s
            .signal
            .wait_timeout_while(s.lock(), Duration::from_secs(12), |h| {
                h.recent.is_none() && !h.done
            })
            .unwrap();
        let t = guard.origin.unwrap();
        drop(guard);
        assert_eq!(cam.status(true).state, CameraState::Live);
        let dest = dir.path().join("game.mp4");
        std::fs::write(&dest, b"clean gameplay").unwrap();
        let mut jobs = vec![];
        for (i, sec) in [3, seconds / 2, seconds - 2].into_iter().enumerate() {
            std::thread::sleep(
                (t + Duration::from_secs(sec)).saturating_duration_since(Instant::now()),
            );
            let cutoff = Instant::now() - Duration::from_millis(155);
            for n in 0..=usize::from(i == 1) {
                let ms = 2000 + n as i64 * 500;
                let replay = cam.replay(cutoff, 3).unwrap();
                let dest = dest.clone();
                jobs.push(std::thread::spawn(move || {
                    let started = Instant::now();
                    let track = replay.save(&dest, cutoff, ms, None).unwrap().unwrap();
                    let elapsed = started.elapsed();
                    let probe = truongclips_media::probe_clip(&track.path(&dest).unwrap()).unwrap();
                    assert!(probe.tracks.is_empty());
                    assert!(
                        (probe.duration_ms + track.offset_ms - ms).abs() < 80,
                        "{track:?}"
                    );
                    eprintln!(
                        "replay {ms}ms, camera finalized in {elapsed:?}, preroll {}ms",
                        -track.offset_ms
                    );
                }));
            }
        }
        std::thread::sleep(
            (t + Duration::from_secs(seconds)).saturating_duration_since(Instant::now()),
        );
        let stop = Instant::now();
        drop(cam);
        worker.join().unwrap().unwrap();
        let stop_time = stop.elapsed();
        for job in jobs {
            job.join().unwrap();
        }
        let track = session
            .save(
                &dest,
                stop,
                stop.duration_since(before).as_millis() as i64,
                None,
            )
            .unwrap()
            .unwrap();
        let probe = truongclips_media::probe_clip(&track.path(&dest).unwrap()).unwrap();
        eprintln!(
            "live camera {}ms {}fps, {} bytes, startup {:?}, stop {:?}, {} fragments",
            probe.duration_ms,
            probe.fps,
            track.bytes,
            t.duration_since(before),
            stop_time,
            s.lock().chunks.len()
        );
        assert!((probe.fps - 30.).abs() < 0.05);
        assert!((probe.duration_ms - (seconds * 1000) as i64).abs() < 250);
        assert_eq!(std::fs::read(&dest).unwrap(), b"clean gameplay");
        assert!(stop_time < Duration::from_secs(3));
        assert!(s.lock().done);
        assert!(s.stop.load(Ordering::Acquire));
        drop(session);
        drop(s);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
