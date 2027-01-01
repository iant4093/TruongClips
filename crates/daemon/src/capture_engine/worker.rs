//! Capture process ownership. A native video producer writes compressed packets
//! over an anonymous pipe to the same five-track muxer used by other profiles.
use super::*;
use std::process::ExitStatus;
use std::time::{Duration, Instant};

pub(super) enum Stop<'a> {
    Discard,
    Save(Option<&'a AtomicBool>),
}

impl Stop<'_> {
    fn may_wait(&self, buffered: bool, extra: Duration) -> bool {
        if !buffered || extra >= Duration::from_secs(BURST_SECS) {
            return false;
        }
        match self {
            Self::Discard => false,
            Self::Save(cancel) => !cancel.is_some_and(|flag| flag.load(Ordering::Acquire)),
        }
    }
}

#[derive(Debug)]
pub struct CaptureChild {
    pub(super) mux: Child,
    pub(super) color: CaptureColor,
    pub(super) fixed_region: Option<DisplayPlacement>,
    source: Option<Child>,
    pub(super) native_meter: Option<metrics::Meter>,
}

impl CaptureChild {
    pub(super) fn plain(mux: Child) -> Self {
        Self {
            mux,
            color: CaptureColor::Sdr,
            fixed_region: None,
            source: None,
            native_meter: None,
        }
    }

    pub(super) fn spawn(
        cmd: &mut Command,
        _profile: &CaptureProfile,
        _feeds: &AudioFeeds,
    ) -> std::io::Result<Self> {
        #[cfg(all(windows, target_arch = "x86_64"))]
        if let Some(options) = &_profile.native {
            #[cfg(not(test))]
            let worker = std::env::current_exe()?;
            #[cfg(test)]
            let worker = std::env::var_os("TC_TEST_HELPER")
                .ok_or_else(|| std::io::Error::other("no test worker"))?;
            let mut source = Command::new(worker)
                .args(["--capture-d3d11", &serde_json::to_string(options)?])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .creation_flags(capture_creation_flags(_profile))
                .spawn()?;
            let meter = metrics::Meter::default();
            let result = (|| {
                let feedback = source
                    .stderr
                    .take()
                    .ok_or_else(|| std::io::Error::other("missing timing channel"))?;
                meter.watch_native(feedback, _feeds.media_clock())?;
                let stream = source
                    .stdout
                    .take()
                    .ok_or_else(|| std::io::Error::other("missing video channel"))?;
                cmd.stdin(Stdio::from(stream)).spawn()
            })();
            return match result {
                Ok(mux) => Ok(Self {
                    mux,
                    color: _profile.color,
                    fixed_region: None,
                    source: Some(source),
                    native_meter: Some(meter),
                }),
                Err(e) => {
                    let _ = source.kill();
                    let _ = source.wait();
                    Err(e)
                }
            };
        }
        let mut worker = Self::plain(cmd.spawn()?);
        worker.color = _profile.color;
        Ok(worker)
    }

    /// Session creation runs off the state lock. Do not report success for
    /// a worker that could not create duplication or initialize the encoder.
    pub(super) fn wait_for_video(&mut self) -> bool {
        let (Some(source), Some(meter)) = (&mut self.source, &self.native_meter) else {
            return true;
        };
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(4500) {
            if !matches!(source.try_wait(), Ok(None)) || !matches!(self.mux.try_wait(), Ok(None)) {
                return false;
            }
            // We also have proof of a working encoder when its first
            // packets are queued behind a slow reader. Don't discard the
            // beginning of this recording by restarting another profile.
            if meter.has_encoded() || meter.draining() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    pub(super) fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        let status = self.mux.try_wait()?;
        // A failed device open can leave the muxer probing the primed audio
        // inputs. Surface the failure immediately so the replay supervisor
        // can try the next profile. After the first packet always let the mux
        // finish the trailer, including when the source exits unexpectedly.
        if let Some(source) = self.source.as_mut() {
            if status.is_none() && self.native_meter.as_ref().is_some_and(|m| !m.has_encoded()) {
                return source.try_wait();
            }
            // EOF is normal for the muxer even when the video producer
            // crashed. Keep a successful trailer, but report the real exit.
            if status.is_some_and(|s| s.success()) {
                if let Some(failed) = source.try_wait()?.filter(|s| !s.success()) {
                    return Ok(Some(failed));
                }
            }
        }
        Ok(status)
    }

    pub(crate) fn request_stop(&mut self) {
        if let Some(source) = &mut self.source {
            drop(source.stdin.take());
        } else if let Some(input) = &mut self.mux.stdin {
            let _ = input.write_all(b"q\n");
        }
    }

    /// None for an external capture process. A partial trailer may still
    /// be recoverable, but must not look like a clean stop.
    pub(super) fn stop_native(&mut self, mode: Stop<'_>) -> Option<bool> {
        let mut source = self.source.take()?;
        // Stop acquisition immediately. Only the flush of already encoded
        // video can earn extra time on a busy drive.
        drop(source.stdin.take());
        let start = Instant::now();
        let mut buffered = false;
        let mut clean = true;
        for (proc, limit) in [(&mut source, 1500), (&mut self.mux, 3000)] {
            let normal = Duration::from_millis(limit);
            loop {
                if let Ok(Some(status)) = proc.try_wait() {
                    clean &= status.success();
                    break;
                }
                let elapsed = start.elapsed();
                if elapsed >= normal {
                    // The encoder sends no progress after stopping. Remember
                    // a recent active queue through the muxer's trailer flush.
                    buffered = buffered
                        || self
                            .native_meter
                            .as_ref()
                            .is_some_and(metrics::Meter::draining);
                    if !mode.may_wait(buffered, elapsed - normal) {
                        clean = false;
                        let _ = proc.kill();
                        let _ = proc.wait();
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        Some(clean)
    }
}

impl Drop for CaptureChild {
    fn drop(&mut self) {
        // A crashed mux must not leave the desktop open until another frame.
        if let Some(mut source) = self.source.take() {
            if !matches!(source.try_wait(), Ok(Some(_))) {
                let _ = source.kill();
            }
            if !matches!(self.mux.try_wait(), Ok(Some(_))) {
                let _ = self.mux.kill();
            }
        }
    }
}

#[test]
fn only_pending_recordings_can_extend_the_stop_timeout() {
    let cancel = AtomicBool::new(false);
    let stop = Stop::Save(Some(&cancel));
    assert!(!Stop::Discard.may_wait(true, Duration::ZERO));
    assert!(!stop.may_wait(false, Duration::ZERO));
    assert!(stop.may_wait(true, Duration::from_secs(2)));
    assert!(!stop.may_wait(true, Duration::from_secs(BURST_SECS)));
    cancel.store(true, Ordering::Release);
    assert!(!stop.may_wait(true, Duration::from_secs(2)));
}

#[test]
#[ignore = "two FFmpeg processes and generated footage only"]
fn recording_stop_drains_queued_video() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = dir.path().join("queued.mkv");
    let temp = dir.path().join("session.mkv");
    let dest = dir.path().join("saved.mp4");
    let binary = locate_binary("ffmpeg").unwrap();
    let ff = || {
        let mut cmd = Command::new(&binary);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.args(["-v", "error", "-nostdin"]);
        cmd
    };
    // All media exists before Stop. Throttle the pipe so emptying the
    // queue takes longer than the ordinary 1.5 second source timeout.
    assert!(ff()
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x180:r=30:d=4",
            "-f",
            "lavfi",
            "-i",
            "sine=sample_rate=48000:d=4",
            "-c:v",
            "libx264",
            "-threads",
            "1",
            "-preset",
            "ultrafast",
            "-c:a",
            "aac"
        ])
        .arg(&fixture)
        .status()
        .unwrap()
        .success());
    let mut source = ff()
        .args(["-re", "-i"])
        .arg(fixture)
        .args([
            "-map",
            "0",
            "-c",
            "copy",
            "-f",
            "matroska",
            "-cluster_time_limit",
            "100",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mux = ff()
        .args(["-i", "pipe:0", "-map", "0", "-c", "copy"])
        .arg(&temp)
        .stdin(source.stdout.take().unwrap())
        .spawn()
        .unwrap();
    let meter = metrics::Meter::default();
    meter.worker_sample("120 120 0 0 1 2 3 4 5 6 7 8 0 120 4194304 0 0 120");
    let mut child = CaptureChild::plain(mux);
    child.source = Some(source);
    child.native_meter = Some(meter);
    // This source has reported queued frames, but no pipe acknowledgement yet.
    assert!(child.wait_for_video());
    let session = (child, temp, dest.clone(), "Generated".into());
    let mut delivery = Delivery::default();
    finalize_session_with_preview(
        session,
        Some(&AtomicBool::new(false)),
        &mut EditorInput::default(),
        &mut delivery,
    )
    .unwrap()
    .unwrap();
    assert!(delivery.warning.is_none());
    let info = truongclips_media::probe_clip(&dest).unwrap();
    eprintln!(
        "Finalized recording with {} ms of queued media",
        info.duration_ms
    );
    assert_eq!(info.tracks.len(), 1);
    assert!(
        info.duration_ms.abs_diff(4000) <= 60,
        "saved only {} ms",
        info.duration_ms
    );
}

#[cfg(all(test, windows, target_arch = "x86_64"))]
mod tests {
    use super::*;
    use truongclips_capture_traits::AppDetector;

    fn profiles(cfg: &AppConfig) -> Vec<CaptureProfile> {
        let monitors = truongclips_platform_win::WinAppDetector
            .list_monitors()
            .unwrap();
        let gpu = GpuCapabilities {
            adapter_name: "fixture".into(),
            available_backends: vec![EncoderBackend::Nvenc],
            supported_codecs: vec![VideoCodec::H264, VideoCodec::Hevc],
            software_fallback_only: false,
        };
        build_capture_profiles(cfg, &gpu, &monitors, &PreprobedCaptureDevices::default())
    }

    #[test]
    #[ignore = "requires a compatible primary HDR monitor on an NVIDIA GPU"]
    fn native_profile_preserves_requested_capture_modes() {
        let mut cfg = AppConfig::default();
        cfg.recording.codec_preference = vec![VideoCodec::H264];
        cfg.recording.hdr_auto_tonemap = true;
        cfg.recording.gpu_downscale = false;
        let enabled = profiles(&cfg);
        let native = &enabled[0];
        assert!(
            native.native.is_some(),
            "native not selected: {}",
            native.label
        );
        assert!(native.can_retry_with(&enabled[1]));
        assert!(enabled.iter().all(|p| p.color == CaptureColor::HdrToSdr));
        let mut raw = enabled[1].clone();
        raw.color = CaptureColor::Sdr;
        assert!(!native.can_retry_with(&raw));
        assert!(native.is_dxgi());
        cfg.recording.codec_preference = vec![VideoCodec::Hevc];
        assert!(profiles(&cfg).iter().all(|p| p.native.is_none()));
        cfg.recording.codec_preference = vec![VideoCodec::H264];
        cfg.recording.hdr_enabled = true;
        assert!(profiles(&cfg).iter().all(|p| p.native.is_none()));
        cfg.recording.hdr_enabled = false;
        cfg.recording.hdr_auto_tonemap = false;
        assert!(profiles(&cfg).iter().all(|p| p.native.is_none()));
        cfg.recording.hdr_auto_tonemap = true;
        cfg.recording.gpu_downscale = true;
        cfg.recording.width = 640;
        cfg.recording.height = 360;
        assert!(profiles(&cfg).iter().all(|p| p.native.is_none()));
    }

    #[test]
    #[ignore = "requires TC_TEST_HELPER and explicit TC_TEST_DISPLAY=1. Reads the primary display into a null sink, no output files"]
    fn native_worker_boot_and_stop() {
        assert_eq!(std::env::var("TC_TEST_DISPLAY").as_deref(), Ok("1"));
        let mut cfg = AppConfig::default();
        cfg.recording.hdr_auto_tonemap = true;
        cfg.recording.gpu_downscale = false;
        cfg.recording.fps = 60;
        cfg.recording.cqp = 16;
        cfg.recording.codec_preference = vec![VideoCodec::H264];
        let profile = profiles(&cfg).remove(0);
        assert!(profile.native.is_some());
        for invalid in [true, false, false] {
            let mut profile = profile.clone();
            let source = profile.native.as_mut().unwrap();
            if invalid {
                source.monitor = "nonexistent".into();
            }
            let feeds = AudioFeeds::start(profile.anchor).unwrap();
            let mut cmd = Command::new(locate_binary("ffmpeg").unwrap());
            cmd.args(assemble_capture_args(&profile, feeds.input_args(), 128))
                .args(["-f", "null", "-"])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .creation_flags(capture_creation_flags(&profile));
            let start = Instant::now();
            let mut child = CaptureChild::spawn(&mut cmd, &profile, &feeds).unwrap();
            let mut meter = metrics::Meter::default();
            meter.start(&mut child);
            let ready = child.wait_for_video();
            let elapsed = start.elapsed();
            assert_eq!(ready, !invalid);
            if invalid {
                assert!(feeds.media_clock().origin().is_none());
                assert!(child.try_wait().unwrap().is_some());
                feeds.stop();
                graceful_stop_ffmpeg(&mut child);
                eprintln!("Rejected mismatching output in {elapsed:?}");
                continue;
            }
            let clock = feeds.media_clock().origin().expect("media clock");
            assert!(clock.duration_since(start) < Duration::from_secs(4));
            std::thread::sleep(Duration::from_millis(2300));
            let health = meter.read(None);
            let end = Instant::now();
            graceful_stop_ffmpeg(&mut child);
            feeds.stop();
            let result = child.try_wait().unwrap().unwrap();
            eprintln!(
                "Native capture ready={elapsed:?}, drain={:?}, health={health:?}, status={result}",
                end.elapsed()
            );
            assert!(result.success() && end.elapsed() < Duration::from_secs(1));
            // The real display can legitimately be completely still.
            let encoded = health.encoded_fps.expect("native encoder rate");
            assert!(encoded > 58.0);
            assert!(health.fps.is_some_and(|fps| (0.0..=encoded).contains(&fps)));
            assert!(!health.recovering);
        }
    }
}
