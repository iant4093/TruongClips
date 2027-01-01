//! Opt-in Windows capture regression. Feed a moving scRGB texture through the actual
//! shader, NVENC, live audio sockets, FFmpeg segmenter, and replay remuxer. No devices.
use super::*;
use crate::native_hdr::{tests::render_motion, Settings};
use anyhow::{ensure, Context, Result};
use std::io;

struct SlowPipe {
    pipe: std::process::ChildStdin,
    frame: u64,
    fps: u64,
    block_at: u64,
    pause: Duration,
}

impl Write for SlowPipe {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        // Simulate the muxer holding a full pipe once per minute.
        if self.frame % (60 * self.fps) == self.block_at {
            std::thread::sleep(self.pause);
        }
        self.pipe.write_all(data)?;
        self.frame += 1;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.pipe.flush()
    }
}

fn verify_format(info: &truongclips_media::ProbedClipInfo, s: Settings) -> Result<()> {
    ensure!(
        info.width == s.width as i32
            && info.height == s.height as i32
            && (info.fps - f64::from(s.fps)).abs() <= f64::from(s.fps) * 0.01
            && info.codec == "h264"
            && !info.is_hdr
            && info.tracks.len() == 5,
        "unexpected capture format {}x{} @ {} fps, {} HDR={}, {} audio tracks",
        info.width,
        info.height,
        info.fps,
        info.codec,
        info.is_hdr,
        info.tracks.len()
    );
    Ok(())
}

fn save_sample(snap: RemuxSnapshot, target: f64, settings: Settings) -> Result<()> {
    let dir = &snap.ring_dir;
    let t = Instant::now();
    let staged = stage_remux_segments_with_timing(&snap, true, Some(16), Some(target), None)
        .map_err(anyhow::Error::msg)?;
    let end = staged
        .last_segment_media_end_secs
        .context("missing media end")?;
    let staged_after = t.elapsed();
    let clip = dir.join(format!("sample-{target}.mp4"));
    let percent = Arc::new(AtomicU8::new(0));
    remux_staged_segments_to_mp4_with_tail_trim(
        &staged.stage_dir,
        &staged.segments,
        &clip,
        snap.active_codec,
        Some(end - target),
        Some(12),
        2.0,
        None,
        Some(Arc::clone(&percent)),
        &mut EditorInput::new(dir),
    )
    .map_err(anyhow::Error::msg)?;
    let saved = t.elapsed();
    let info = truongclips_media::probe_clip(&clip)?;
    eprintln!(
        "replay target={target} finalized={end} duration_ms={} save_ms={} staged_ms={} copy_ms={}",
        info.duration_ms,
        saved.as_millis(),
        staged_after.as_millis(),
        (saved - staged_after).as_millis()
    );
    fs::remove_file(clip)?;
    ensure!(
        percent.load(Ordering::Relaxed) > 0,
        "no short replay progress"
    );
    verify_format(&info, settings)?;
    ensure!(
        end >= target && info.duration_ms.abs_diff((target.min(12.0) * 1000.) as i64) < 100,
        "wrong replay interval at {target}"
    );
    Ok(())
}

fn verify_movie(path: &Path, settings: Settings) -> Result<()> {
    let info = truongclips_media::probe_clip(path)?;
    verify_format(&info, settings)?;
    let fps = settings.fps;
    // The top stripe moves 12 pixels every frame. Comparing decoded luminance
    // catches a freeze even if the MP4 reports the expected nominal frame rate.
    let decode = |args: &[&str]| -> Result<Vec<u8>> {
        let decoded = Command::new(locate_binary("ffmpeg").unwrap())
            .args(["-v", "error", "-xerror", "-threads", "2", "-i"])
            .arg(path)
            .args(args)
            .arg("pipe:1")
            .output()?;
        ensure!(
            decoded.status.success(),
            "{}",
            String::from_utf8_lossy(&decoded.stderr)
        );
        Ok(decoded.stdout)
    };
    let stripe = decode(&[
        "-an",
        "-vf",
        "crop=240:2:0:46,format=gray",
        "-fps_mode",
        "passthrough",
        "-f",
        "rawvideo",
    ])?;
    let frames = stripe.chunks_exact(480);
    let count = frames.len();
    let changes = frames
        .clone()
        .zip(frames.skip(1))
        .filter(|(a, b)| {
            a.iter()
                .zip(*b)
                .filter(|(x, y)| x.abs_diff(**y) > 6)
                .count()
                > 100
        })
        .count()
        + 1;
    let samples = decode(&[
        "-vn", "-map", "0:a:0", "-ac", "1", "-ar", "8000", "-f", "u8",
    ])?;
    let duration = count as f64 / f64::from(fps);
    let audio = samples.len() as f64 / 8000.0;
    let clicks: Vec<_> = samples
        .chunks_exact(8000)
        .map(|s| {
            s.iter()
                .position(|x| x.abs_diff(128) > 12)
                .unwrap_or_default()
                / 8
        })
        .collect();
    eprintln!("decoded frames={count} distinct={changes} video={duration:.3} audio={audio:.3} click_ms={clicks:?}");
    ensure!(
        duration >= 8.0 && changes * 100 >= count * 98,
        "motion lost"
    );
    ensure!((duration - audio).abs() < 0.12, "audio duration drift");
    ensure!(
        clicks.iter().all(|ms| ms.abs_diff(500) < 85),
        "audio clock drift"
    );
    Ok(())
}

#[test]
#[ignore = "requires Windows NVIDIA DX11/NVENC and FFmpeg. Synthetic audio/video only"]
fn live_mux_stall_keeps_motion_and_saves_trigger() -> Result<()> {
    let param = |key: &str, fallback| {
        std::env::var(key)
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(fallback)
    };
    let fps = param("TC_MUX_FPS", 60).clamp(30, 120) as u32;
    let pause = param("TC_MUX_STALL_MS", 6000).min(BURST_SECS * 1000);
    let secs = param("TC_MUX_SECONDS", 16).clamp(12 + pause / 1000, 14400);
    let width = param("TC_MUX_WIDTH", 1920) as u32;
    ensure!(matches!(width, 1920 | 2560));
    let settings = Settings {
        adapter: 0,
        output: 0,
        width,
        height: width * 9 / 16,
        fps,
        white_scale: 0.2,
        quality: 16,
    };
    let profile = native_profile(NativeInput {
        settings,
        monitor: "fixture".into(),
    })
    .unwrap();
    let dir = tempfile::tempdir()?;
    let gpu = GpuCapabilities {
        adapter_name: "fixture".into(),
        available_backends: vec![EncoderBackend::Nvenc],
        supported_codecs: vec![VideoCodec::H264],
        software_fallback_only: false,
    };
    let mut ring = LiveCaptureSupervisor::new(dir.path().into(), &AppConfig::default(), &gpu, &[]);
    ring.generation = 1;
    ring.segment_secs = 2;
    ring.max_duration_secs = 16;
    ring.profiles = vec![profile.clone()];
    ring.prepare_cache(1);
    let feeds = AudioFeeds::start(profile.anchor)?;
    let clock = feeds.media_clock();
    clock.enable_sync_fixture();
    let mut args = assemble_capture_args(&profile, feeds.input_args(), 192);
    args.extend(segment_output_args(2, "segments_g000001.csv", 64));
    args.push("seg_g000001_%06d.mkv".into());
    let mut mux = Command::new(locate_binary("ffmpeg").context("ffmpeg")?)
        .current_dir(dir.path())
        .args(args)
        .creation_flags(capture_creation_flags(&profile))
        .stdin(Stdio::piped())
        .stderr(fs::File::create(dir.path().join("mux.log"))?)
        .spawn()?;
    let writer = SlowPipe {
        pipe: mux.stdin.take().unwrap(),
        frame: 0,
        fps: u64::from(fps),
        block_at: param("TC_MUX_STALL_AT_MS", 3000).min(4000) * u64::from(fps) / 1000,
        pause: Duration::from_millis(pause),
    };
    ring.child = Some(CaptureChild::plain(mux));
    ring.started_at = Some(Instant::now());
    ring.last_segment_progress_at = ring.started_at;
    ring.media_clock = Some(clock.clone());
    let (sender, reports) = std::sync::mpsc::channel();
    crate::native_hdr::tests::REPORTS.with(|v| v.replace(Some(sender)));
    let done = AtomicBool::new(false);
    let (capture, saves) = std::thread::scope(|scope| {
        let ring = &mut ring;
        let done = &done;
        let timer = clock.clone();
        let watcher = scope.spawn(move || -> Result<()> {
            let mut at = 5;
            let mut jobs = std::collections::VecDeque::new();
            let mut saved = 0;
            let mut next_scan = Instant::now();
            while !done.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(200));
                for report in reports.try_iter() {
                    ring.ring_meter.worker_sample(&report);
                }
                let Some(start) = timer.origin() else {
                    continue;
                };
                if start.elapsed().as_secs() >= at && at + 3 < secs {
                    let snap = ring.remux_snapshot();
                    jobs.push_back(scope.spawn(move || save_sample(snap, at as f64, settings)));
                    at += 30;
                }
                // Reap each completed thread as we go. Otherwise the test
                // harness itself retains one OS handle per save for hours.
                while jobs.front().is_some_and(|job| job.is_finished()) {
                    jobs.pop_front().unwrap().join().unwrap()?;
                    saved += 1;
                }
                if Instant::now() >= next_scan {
                    let scan = ring
                        .begin_maintenance()
                        .and_then(|request| request.run())
                        .context("missing segment sample")?;
                    if let Some(child) = ring.finish_maintenance(scan, true) {
                        child.stop_blocking();
                        anyhow::bail!("watchdog interrupted a recoverable stall");
                    }
                    next_scan = Instant::now() + Duration::from_secs(2);
                }
            }
            for job in jobs {
                job.join().unwrap()?;
                saved += 1;
            }
            ensure!(saved > 0 && at + 3 >= secs, "missed a requested replay");
            Ok(())
        });
        let result = render_motion(settings, secs, writer, || {
            clock.start();
        });
        done.store(true, Ordering::Release);
        (result, watcher.join().unwrap())
    });
    crate::native_hdr::tests::REPORTS.with(|v| v.replace(None));
    let mut child = ring.child.take().context("capture interrupted")?;
    let mux = &mut child.mux;
    let deadline = Instant::now() + Duration::from_secs(8);
    while mux.try_wait()?.is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    feeds.stop();
    if mux.try_wait()?.is_none() {
        let _ = mux.kill();
    }
    let status = mux.wait()?;
    ensure!(
        status.success(),
        "mux failure: {}",
        fs::read_to_string(dir.path().join("mux.log"))?
    );
    let acquired = capture?;
    let requested = secs * u64::from(fps);
    eprintln!("requested={requested} acquired={acquired} stall_ms={pause}");
    let segments = list_ring_segments(dir.path(), &[1]);
    let stage = tempfile::tempdir_in(dir.path())?;
    let mut paths = Vec::new();
    for segment in segments {
        let path = stage.path().join(segment.path.file_name().unwrap());
        fs::hard_link(&segment.path, &path)?;
        paths.push(path);
    }
    let out = dir.path().join("final.mp4");
    remux_staged_segments_to_mp4_with_codec(
        stage.path(),
        &paths,
        &out,
        Some(VideoCodec::H264),
        None,
    )
    .map_err(anyhow::Error::msg)?;
    verify_movie(&out, settings)?;
    ensure!(acquired * 100 >= requested * 98, "capture clock blocked");
    saves
}
