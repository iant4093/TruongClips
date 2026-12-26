//! Windows recording + Instant Replay: capture, tone-map, mix and encode once.
//! The secondary output only packet-copies into the existing rolling segments.
//! No named pipe, public endpoint, or extra persistent footage is involved.
use super::*;
use std::process::ChildStdout;

pub(super) fn compatible_storage(replay: Option<&Path>, recording: &Path) -> bool {
    #[cfg(windows)]
    {
        replay
            .zip(recording.parent())
            .is_some_and(|(a, b)| truongclips_platform_win::same_fixed_volume(a, b))
    }
    #[cfg(not(windows))]
    {
        let _ = (replay, recording);
        false
    }
}

fn stall_limit(segment_secs: u32, started: bool) -> u32 {
    // Allow a full keyframe interval and extra probe time at startup.
    segment_secs
        .max(2)
        .saturating_add(if started { 2 } else { 4 })
}

fn queue_packets(fps: u32, segment_secs: u32) -> u32 {
    // FIFO capacity is measured in packets, including all five AAC streams
    // (1024 samples each at 48 kHz). A 640-packet queue ran out in ~2s at
    // 60 fps, before the supervisor could detach a stuck reader. Allow the
    // startup timeout, one two-second watcher tick and a second of slack.
    // Bound even custom segment lengths to nine seconds at the maximum rate.
    const AUDIO: u32 = 5 * 48_000u32.div_ceil(1024);
    const MAX_PACKETS: u32 = (240 + AUDIO) * 9;
    let seconds = stall_limit(segment_secs.clamp(2, 15), false) + 3;
    ((fps.clamp(15, 240) + AUDIO) * seconds).min(MAX_PACKETS)
}

pub(super) fn add_output(args: &mut Vec<String>, path: &Path, config: &AppConfig) -> bool {
    let Some(path) = path.to_str().filter(|p| !p.contains('|')) else {
        return false;
    };
    // Stdout becomes the anonymous media pipe. Progress and the first-frame
    // clock signal are both line-oriented and share stderr.
    let Some(graph) = args
        .iter_mut()
        .find(|a| a.contains(r"key=tc:file='pipe\:1'"))
    else {
        return false;
    };
    *graph = graph.replace(r"key=tc:file='pipe\:1'", r"key=tc:file='pipe\:2'");
    append_tee(args, path, config);
    true
}

fn append_tee(args: &mut Vec<String>, path: &str, config: &AppConfig) {
    // Quote as an FFmpeg token, never as a command line. Backslashes in
    // Windows paths are literal inside single quotes.
    let quoted = path.replace('\'', "'\\''");
    // Separate, bounded muxer queues absorb short disk stalls. The recording
    // is the primary output. Losing the replay reader must not end it.
    let capacity = queue_packets(config.recording.fps, config.buffer.disk_segment_secs);
    args.extend(["-flags", "+global_header", "-f", "tee", "-fifo_options"].map(String::from));
    args.push(format!("queue_size={capacity}"));
    args.push(format!(
        "[f=matroska:use_fifo=1]'{quoted}'|[f=matroska:use_fifo=1:onfail=ignore:cluster_time_limit=125]pipe:1"
    ));
}

fn copy_command(
    ffmpeg: &Path,
    input: ChildStdout,
    dir: &Path,
    generation: u64,
    secs: u32,
    size: u32,
) -> Command {
    let mut cmd = Command::new(ffmpeg);
    cmd.current_dir(dir)
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "matroska",
            "-probesize",
            "32k",
            "-analyzeduration",
            "100000",
            "-i",
            "pipe:0",
            "-map",
            "0",
            "-c",
            "copy",
        ])
        .args(segment_output_args(
            secs,
            &format!("segments_g{generation:06}.csv"),
            size,
        ))
        .arg(format!("seg_g{generation:06}_%06d.mkv"))
        .stdin(Stdio::from(input))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    cmd
}

impl LiveCaptureSupervisor {
    pub(super) fn shared_output_stalled(&self) -> bool {
        self.sharing
            && self.last_segment_progress_at.is_some_and(|last| {
                let limit = stall_limit(self.segment_secs, self.produced_finalized_segment);
                last.elapsed() >= Duration::from_secs(u64::from(limit))
            })
    }

    pub(super) fn share_recording(
        &mut self,
        input: ChildStdout,
        clock: MediaClock,
        signature: String,
    ) -> Option<DetachedRingChild> {
        // Settings, a privacy pause, or the active display might have changed
        // during startup. Keep the separate worker whenever layouts differ.
        if !self.ring_running()
            || self.last_spawn_sig.as_ref() != Some(&signature)
            || self.active_profile()?.signature(self.audio_kbps) != signature
        {
            return None;
        }
        let generation = self.generation.checked_add(1)?;
        let size = (self.max_duration_secs / self.segment_secs.max(1) + 16).max(64);
        #[cfg(windows)]
        self.cache.prepare(&self.ring_dir, generation, 0);
        let child = match copy_command(
            &locate_binary("ffmpeg")?,
            input,
            &self.ring_dir,
            generation,
            self.segment_secs,
            size,
        )
        .spawn()
        {
            Ok(child) => child,
            Err(e) => {
                warn!("Could not attach replay to recording, keeping independent capture: {e}");
                return None;
            }
        };
        let old = self.take_ring_child();
        self.kept_gens.push(self.generation);
        self.generation = generation;
        self.child = Some(child);
        self.sharing = true;
        self.media_clock = Some(clock);
        self.ring_meter = self.session_meter.clone();
        let now = Instant::now();
        self.started_at = Some(now);
        self.last_segment_progress_at = Some(now);
        self.next_retry_at = None;
        info!("Instant Replay is using the recording's encoded video and audio");
        old
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn supervisor(dir: &Path) -> LiveCaptureSupervisor {
        let gpu = GpuCapabilities {
            adapter_name: "fixture".into(),
            available_backends: vec![],
            supported_codecs: vec![],
            software_fallback_only: true,
        };
        LiveCaptureSupervisor::new(dir.to_owned(), &AppConfig::default(), &gpu, &[])
    }

    #[test]
    fn stalled_shared_output_resumes_independent_replay_without_demoting_capture() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!compatible_storage(None, &dir.path().join("rec.mkv")));
        let mut capture = supervisor(dir.path());
        capture.segment_secs = 2;
        capture.last_segment_progress_at = Some(Instant::now() - Duration::from_secs(5));
        assert!(!capture.shared_output_stalled());
        capture.sharing = true;
        assert!(!capture.shared_output_stalled());
        capture.produced_finalized_segment = true;
        assert!(capture.shared_output_stalled());
        capture.last_segment_progress_at = Some(Instant::now());
        assert!(!capture.shared_output_stalled());
        capture.produced_finalized_segment = false;
        capture.last_segment_progress_at = Some(Instant::now() - Duration::from_secs(7));
        assert!(capture.shared_output_stalled());
        let _ = capture.take_ring_child();
        assert!(!capture.shared_output_stalled());
        assert!(capture.failed_profiles.is_empty());
    }

    #[test]
    fn shared_queues_hold_video_and_all_aac_tracks_until_recovery() {
        for fps in [15, 30, 60, 120, 144, 240] {
            let packets = queue_packets(fps, 2);
            let required = (fps + 5 * 47) * (stall_limit(2, false) + 2);
            assert!(packets > required);
            assert!(queue_packets(fps, 15) <= 4_275);
        }
        assert_eq!(queue_packets(60, 2), 2_655);
        assert_eq!(queue_packets(u32::MAX, u32::MAX), 4_275);
    }

    #[test]
    fn both_outputs_share_the_clock_and_do_not_interpret_destination_as_options() {
        let mut args = vec![r"metadata=mode=print:key=tc:file='pipe\:1':direct=1".into()];
        let dir = Path::new("recordings");
        let config = AppConfig::default();
        assert!(!add_output(&mut args, &dir.join("bad|file.mkv"), &config));
        assert!(add_output(&mut args, &dir.join("It's [good].mkv"), &config));
        assert!(args[0].contains(r"pipe\:2"));
        assert!(args
            .windows(2)
            .any(|w| w == ["-fifo_options", "queue_size=2655"]));
        let tee = args.last().unwrap();
        assert!(tee.contains(r"It'\''s [good]"));
        assert!(tee.ends_with("]pipe:1"));
        assert_eq!(tee.matches('|').count(), 1);
        assert!(tee.contains("onfail=ignore"));
    }

    // Exercise the actual first-frame metadata signal, audio TCP listeners
    // (paced silence in unit tests), and supervisor handoff. No input device
    // is opened. Stand in for D3D + NVENC with a deterministic lavfi source.
    #[cfg(windows)]
    #[test]
    #[ignore = "real-time synthetic replay and recording, requires FFmpeg and ffprobe"]
    fn recording_handoff_aligns_both_audio_clocks_and_preserves_replay() {
        let root = tempfile::tempdir().unwrap();
        let ring = root.path().join("ring");
        let mut c = supervisor(&ring);
        let mut config = AppConfig::default();
        config.buffer.enabled = true;
        let gpu = GpuCapabilities {
            adapter_name: "fixture".into(),
            available_backends: vec![],
            supported_codecs: vec![],
            software_fallback_only: true,
        };
        let mut input_args = base_args();
        input_args.extend(
            [
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=30,realtime",
                "-filter_complex",
                "[4:v]null[v]",
            ]
            .map(String::from),
        );
        let profile = CaptureProfile {
            label: "synthetic D3D handoff".into(),
            input_args,
            video_inputs: 1,
            video_map: "[v]".into(),
            video_args: video_encode_args(
                None,
                30,
                "libx264",
                [
                    "-threads:v",
                    "1",
                    "-preset",
                    "ultrafast",
                    "-tune",
                    "zerolatency",
                ]
                .map(String::from)
                .to_vec(),
            ),
            anchor: AudioAnchor::FfmpegStart,
            backend: EncoderBackend::Nvenc,
            codec: VideoCodec::H264,
        };
        c.profiles = vec![profile.clone()];
        c.segment_secs = 1;
        c.spawn_ring_capture();
        let wait = |condition: &mut dyn FnMut() -> bool| {
            let start = Instant::now();
            while !condition() {
                assert!(
                    start.elapsed() < Duration::from_secs(7),
                    "worker did not make progress"
                );
                std::thread::sleep(Duration::from_millis(80));
            }
        };
        wait(&mut || has_completed_segment(&c.prune_and_scan_segments()));
        let first_gen = c.generation;
        let dest = root.path().join("camera's clean source [1].mp4");
        let src = SessionSource {
            profile: Some(profile),
            replay_dir: Some(ring),
        };
        let start = Instant::now();
        let (h, clock, sig) = spawn_session_recording_off_lock(
            dest.clone(),
            "Synthetic".into(),
            src,
            &config,
            &gpu,
            &[],
            &PreprobedCaptureDevices::default(),
        )
        .unwrap();
        let old = c
            .install_session_recording(h, Some((sig.expect("sharing available"), clock.clone())))
            .unwrap();
        old.unwrap().stop_blocking();
        assert!(c.sharing);
        assert_eq!(c.kept_gens, [first_gen]);
        wait(&mut || clock.origin().is_some());
        assert!(
            clock.origin().unwrap().duration_since(start) < Duration::from_secs(4),
            "audio used timeout instead of the first frame"
        );
        assert_eq!(clock.origin(), c.media_clock.as_ref().unwrap().origin());
        wait(&mut || c.prune_and_scan_segments().len() >= 4 && c.session_health().bytes > 0);
        assert!(c.live_health().fps.is_some_and(|fps| fps > 22.0));
        assert_eq!(c.live_session_health().bytes, c.live_health().bytes);
        let replay = root.path().join("replay.mp4");
        c.remux_ring_to_mp4(&replay).unwrap();
        let info = truongclips_media::probe_clip(&replay).unwrap();
        assert_eq!(info.tracks.len(), 5);
        assert!(info.duration_ms >= 3000, "{info:?}");
        let (session, _) = c.stop_session_recording().unwrap().unwrap();
        assert_eq!(session, dest);
        wait(&mut || c.child.as_mut().unwrap().try_wait().unwrap().is_some());
        let session_info = truongclips_media::probe_clip(&dest).unwrap();
        assert_eq!(session_info.tracks.len(), 5);
        assert_eq!((session_info.width, session_info.height), (320, 180));
        assert!(session_info.duration_ms >= 3000);
        assert!((session_info.fps - 30.).abs() < 0.1);
        let _ = c.take_ring_child();
        c.spawn_ring_capture();
        assert_eq!(c.kept_gens, [first_gen, first_gen + 1]);
        wait(&mut || has_completed_segment(&c.prune_and_scan_segments()));
        c.shutdown();
    }

    #[test]
    #[ignore = "requires FFmpeg and ffprobe"]
    fn shared_recording_preserves_packets_tracks_and_survives_replay_shutdown() {
        use std::process::Output;
        let ff = locate_binary("ffmpeg").unwrap();
        let probe = locate_binary("ffprobe").unwrap();
        let root = tempfile::tempdir().unwrap();
        let stage = root.path().join("staged");
        fs::create_dir(&stage).unwrap();
        let bins = |p: &Path| {
            let Output { status, stdout, .. } = Command::new(&probe)
                .args([
                    "-v",
                    "error",
                    "-show_packets",
                    "-show_data_hash",
                    "sha256",
                    "-show_entries",
                    "packet=stream_index,data_hash",
                    "-of",
                    "json",
                ])
                .arg(p)
                .output()
                .unwrap();
            assert!(status.success());
            let mut packets = vec![Vec::new(); 6];
            // Skip Samples is Matroska decoder priming metadata, not
            // payload. Compare each actual packet, not FFprobe's CSV rows.
            let info: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
            for packet in info["packets"].as_array().unwrap() {
                let i = packet["stream_index"].as_u64().unwrap() as usize;
                packets[i].push(packet["data_hash"].as_str().unwrap().to_owned());
            }
            packets
        };
        for close in [false, true] {
            let session = root.path().join(format!("A ' game [{close}].mkv"));
            let mut args = [
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=640x360:r=60:d=6",
                "-f",
                "lavfi",
                "-i",
                "sine=duration=6",
                "-map",
                "0:v",
            ]
            .map(String::from)
            .to_vec();
            for _ in 0..5 {
                args.extend(["-map", "1:a"].map(String::from));
            }
            args.extend(
                [
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-threads:v",
                    "1",
                    "-g",
                    "60",
                    "-bf",
                    "0",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "64k",
                    "-metadata:s:a:2",
                    "title=Voice Chat",
                ]
                .map(String::from),
            );
            append_tee(&mut args, session.to_str().unwrap(), &AppConfig::default());
            let mut source = Command::new(&ff)
                .args(args)
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let input = source.stdout.take().unwrap();
            if close {
                drop(input);
            } else {
                let mut sink = copy_command(&ff, input, &stage, 1, 2, 64).spawn().unwrap();
                assert!(sink.wait().unwrap().success());
            }
            assert!(source.wait().unwrap().success());
            let main = bins(&session);
            assert_eq!(main[0].len(), 360);
            assert!(main[1..].iter().all(|t| t.len() > 240));
            if !close {
                let mut joined = vec![Vec::new(); 6];
                for n in 0..3 {
                    let part = bins(&stage.join(format!("seg_g000001_{n:06}.mkv")));
                    for (i, p) in part.into_iter().enumerate() {
                        joined[i].extend(p);
                    }
                }
                for (idx, (a, b)) in main.iter().zip(&joined).enumerate() {
                    assert!(a == b, "media packets changed on stream {idx}");
                }
                // Also compare decoded elementary streams after concatenation.
                // H.264 may carry a parameter set at the start of each segment.
                let segments = (0..3)
                    .map(|n| stage.join(format!("seg_g000001_{n:06}.mkv")))
                    .collect::<Vec<_>>();
                remux_staged_segments_to_mp4(
                    &stage,
                    &segments,
                    &root.path().join("replay.mp4"),
                    None,
                )
                .unwrap();
                remux_session(&session, &root.path().join("master.mp4"), None).unwrap();
                let hashes = |input: &[&str]| {
                    let out = Command::new(&ff)
                        .current_dir(root.path())
                        .args(["-v", "error", "-nostdin", "-threads", "1"])
                        .args(input)
                        .args(["-map", "0", "-threads", "1", "-f", "streamhash", "-"])
                        .output()
                        .unwrap();
                    assert!(out.status.success());
                    out.stdout
                };
                let a = hashes(&["-i", "master.mp4"]);
                let b = hashes(&["-i", "replay.mp4"]);
                assert_eq!(String::from_utf8(a).unwrap(), String::from_utf8(b).unwrap());
            }
        }
    }
}
