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
    if args.windows(2).any(|w| w == ["-i", "pipe:0"]) {
        // First-frame timing is carried on the independent video worker pipe.
        append_tee(args, path, config);
        return true;
    }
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
    native: bool,
) -> Command {
    let mut cmd = Command::new(ffmpeg);
    cmd.current_dir(dir).args([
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
    ]);
    if native {
        cmd.args(["-avoid_negative_ts", "disabled"]);
    }
    cmd.args(segment_output_args(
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
        self.prepare_cache(generation);
        let child = match copy_command(
            &locate_binary("ffmpeg")?,
            input,
            &self.ring_dir,
            generation,
            self.segment_secs,
            size,
            self.active_profile()?.native.is_some(),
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
        self.child = Some(CaptureChild::plain(child));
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
            color: CaptureColor::Sdr,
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
            native: None,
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
                let mut sink = copy_command(&ff, input, &stage, 1, 2, 64, false)
                    .spawn()
                    .unwrap();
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
                remux_session(
                    &session,
                    &root.path().join("master.mp4"),
                    None,
                    &mut EditorInput::default(),
                )
                .unwrap();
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

#[cfg(all(test, windows, target_arch = "x86_64"))]
mod native_tests {
    use super::*;
    fn profile(fps: u32) -> CaptureProfile {
        let settings = crate::native_hdr::Settings {
            adapter: 0,
            output: 0,
            width: 640,
            height: 360,
            fps,
            quality: 16,
            white_scale: 0.2,
        };
        native_profile(NativeInput {
            settings,
            monitor: "fixture".into(),
        })
        .unwrap()
    }

    #[test]
    fn packet_input_opens_after_pcm_without_video_filters() {
        let input = profile(60);
        let args = assemble_capture_args(&input, vec!["pcm-inputs".into()], 192);
        let args = args.join(" ");
        assert!(args
            .contains("pcm-inputs -probesize 32768 -analyzeduration 1 -c:v h264 -f ivf -i pipe:0"));
        assert!(args.contains("-map 4:v:0 -map [mixa] -map 0:a -map 1:a -map 2:a -map 3:a"));
        assert!(args.contains("-c:v copy"));
        for filter in ["hwdownload", "libplacebo", "metadata=mode", "h264_nvenc"] {
            assert!(!args.contains(filter));
        }
        let mut changed = input.clone();
        changed.native.as_mut().unwrap().settings.quality += 1;
        assert_ne!(input.signature(192), changed.signature(192));
    }

    #[test]
    #[ignore = "requires FFmpeg. Simulated H.264 frames with the real four PCM inputs, five AAC tracks and replay tee"]
    fn native_packet_pipe() {
        verify_packet_pipe(Duration::ZERO, Duration::ZERO);
    }

    #[test]
    #[ignore = "requires FFmpeg. Decode flash/click sync during and after a blocked video pipe"]
    fn delayed_native_packet_pipe_preserves_all_audio_clocks() {
        verify_packet_pipe(Duration::from_millis(200), Duration::from_secs(2));
    }

    #[test]
    #[ignore = "requires FFmpeg. No video packets reach the muxer for 2.45 seconds"]
    fn delayed_first_packet_keeps_the_live_stream_on_capture_time() {
        verify_packet_pipe(Duration::ZERO, Duration::from_millis(2450));
    }

    fn verify_packet_pipe(block_at: Duration, resume_at: Duration) {
        let ff = locate_binary("ffmpeg").unwrap();
        let root = tempfile::tempdir().unwrap();
        let stage = root.path().join("stage");
        fs::create_dir(&stage).unwrap();
        let dir = stage.as_path();
        // No attached desktop or physical devices. The test-mode audio feeds
        // use production pacing, priming and clock with generated clicks.
        let source = Command::new(&ff)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=640x360:r=60:d=3.25,drawbox=w=32:h=32:c=black:t=fill,drawbox=w=32:h=32:c=white:t=fill:enable='between(mod(n,60),30,32)'",
                "-threads:v",
                "1",
                "-c:v",
                "libx264",
                "-tune",
                "zerolatency",
                "-preset",
                "ultrafast",
                "-g",
                "60",
                "-x264-params",
                "aud=1",
                "-bf",
                "0",
                "-f",
                "h264",
                "pipe:1",
            ])
            .output().unwrap();
        assert!(source.status.success());
        // Use x264's access unit delimiters to feed complete packets through
        // the same timestamped writer as the native hardware encoder.
        let data = &source.stdout;
        let mut cuts: Vec<_> = data
            .windows(5)
            .enumerate()
            .filter_map(|(i, b)| (b == [0, 0, 0, 1, 9]).then_some(i))
            .collect();
        assert_eq!(cuts.first(), Some(&0));
        assert_eq!(cuts.len(), 195);
        cuts.push(data.len());
        let input = profile(60);
        let settings = input.native.as_ref().unwrap().settings;
        let feeds = AudioFeeds::start(input.anchor).unwrap();
        feeds.media_clock().enable_sync_fixture();
        let path = root.path().join("session.mkv");
        let mut args = assemble_capture_args(&input, feeds.input_args(), 128);
        assert!(add_output(&mut args, &path, &AppConfig::default()));
        let mut mux = Command::new(&ff)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut relay = copy_command(&ff, mux.stdout.take().unwrap(), dir, 1, 1, 32, true)
            .spawn()
            .unwrap();
        let start = feeds.media_clock().start();
        let live;
        {
            let mut pipe = mux.stdin.take().unwrap();
            for (i, range) in cuts.windows(2).enumerate() {
                let due = Duration::from_secs_f64(i as f64 / 60.0);
                let at = if due < block_at {
                    due
                } else {
                    due.max(resume_at)
                };
                std::thread::sleep(at.saturating_sub(start.elapsed()));
                crate::native_hdr::packet::send(
                    &mut pipe,
                    settings,
                    i as u64,
                    &data[range[0]..range[1]],
                )
                .unwrap();
            }
            // The relay must publish before EOF, including during a recording.
            live = dir.join("seg_g000001_000001.mkv").is_file();
        }
        let end = Instant::now();
        while mux.try_wait().unwrap().is_none() && end.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        feeds.stop();
        let result = mux.wait_with_output().unwrap();
        let log = String::from_utf8_lossy(&result.stderr);
        eprintln!(
            "Mux time {:?}, drain {:?}, {log}",
            start.elapsed(),
            end.elapsed()
        );
        assert!(result.status.success() && end.elapsed() < Duration::from_secs(1));
        assert!(relay.wait().unwrap().success());
        assert!(
            live,
            "no completed replay segment before the recording ended"
        );
        assert!(dir.join("seg_g000001_000002.mkv").exists());
        let list = std::fs::read_to_string(dir.join("segments_g000001.csv")).unwrap();
        // The Matroska relay in FFmpeg 8.1 reports the last packet's
        // duration in whole milliseconds. Check every keyframe boundary,
        // allowing one tick for rounding on the end of each segment.
        let rows: Vec<_> = list.lines().collect();
        assert_eq!(rows.len(), 4);
        for (index, row) in rows.iter().enumerate() {
            let fields: Vec<_> = row.split(',').collect();
            let start = fields[1].parse::<f64>().unwrap();
            let end = fields[2].parse::<f64>().unwrap();
            assert_eq!(start, index as f64, "{row}");
            assert!((end - (start + 1.).min(3.25)).abs() <= 0.001_001, "{row}");
        }
        let durations = read_segment_csv_durations(dir, &[1]);
        for i in 0..3 {
            assert_eq!(durations[&format!("seg_g000001_{i:06}.mkv")], 1.);
        }
        let out = Command::new(locate_binary("ffprobe").unwrap())
            .args([
                "-v",
                "error",
                "-show_entries",
                "packet=stream_index,pts_time,flags",
                "-of",
                "json",
            ])
            .arg(&path)
            .output()
            .unwrap();
        assert!(out.status.success());
        let values: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let mut tracks = vec![Vec::new(); 6];
        let mut keys = vec![];
        for packet in values["packets"].as_array().unwrap() {
            let i = packet["stream_index"].as_u64().unwrap() as usize;
            if i == 0 && packet["flags"].as_str().unwrap().starts_with('K') {
                keys.push(tracks[i].len());
            }
            tracks[i].push(packet["pts_time"].as_str().unwrap().parse::<f64>().unwrap());
        }
        for t in &tracks {
            eprintln!("{} packets, pts {:?}..{:?}", t.len(), t.first(), t.last());
            assert!(t.windows(2).all(|w| w[1] > w[0]));
        }
        assert_eq!(keys, [0, 60, 120, 180]);
        assert_eq!(tracks[0].len(), 195);
        assert!(tracks[0]
            .windows(2)
            .all(|w| (w[1] - w[0] - 1. / 60.).abs() < 0.001));
        for t in &tracks[1..] {
            assert!((t[0] - tracks[0][0]).abs() < 0.03);
            assert!((t.last().unwrap() - tracks[0].last().unwrap()).abs() < 0.05);
        }
        // Decode the content too. Monotonic timestamps alone cannot catch
        // audio shifted within packets or a primer counted twice.
        let published = root.path().join("recording.mp4");
        remux_session(&path, &published, None, &mut EditorInput::default()).unwrap();
        let replay = root.path().join("replay.mp4");
        let timing: String = durations
            .iter()
            .map(|(name, duration)| format!("{name},{duration}\n"))
            .collect();
        fs::write(dir.join("segment_durations.csv"), timing).unwrap();
        let segments: Vec<_> = (0..rows.len())
            .map(|n| dir.join(format!("seg_g000001_{n:06}.mkv")))
            .collect();
        remux_staged_segments_to_mp4(dir, &segments, &replay, None).unwrap();
        for video in [&path, &published, &replay] {
            verify_clicks(video);
        }
    }

    fn verify_clicks(path: &Path) {
        // AAC packets include encoder delay. Compare decoded samples at
        // their presentation times, not the timestamps of skipped packets.
        let out = Command::new(locate_binary("ffprobe").unwrap())
            .args([
                "-v",
                "error",
                "-threads",
                "1",
                "-show_entries",
                "frame=stream_index,pts_time,nb_samples",
                "-of",
                "json",
            ])
            .arg(path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let frames: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let mut tracks = vec![Vec::new(); 6];
        for frame in frames["frames"].as_array().unwrap() {
            let i = frame["stream_index"].as_u64().unwrap() as usize;
            let pts = frame["pts_time"].as_str().unwrap().parse::<f64>().unwrap();
            tracks[i].push((pts, frame["nb_samples"].as_u64().unwrap_or(0) as usize));
        }
        let ff = locate_binary("ffmpeg").unwrap();
        let decode = |args: &[&str]| {
            let result = Command::new(&ff)
                .args(["-v", "error", "-threads", "1", "-copyts", "-i"])
                .arg(path)
                .args(args)
                .arg("pipe:1")
                .output()
                .unwrap();
            assert!(result.status.success());
            result.stdout
        };
        let picture = decode(&[
            "-map",
            "0:v",
            "-vf",
            "crop=16:16:0:0,extractplanes=y",
            "-fps_mode",
            "passthrough",
            "-f",
            "rawvideo",
        ]);
        let flashes: Vec<_> = picture
            .chunks_exact(256)
            .enumerate()
            .filter(|(_, frame)| frame[0] > 180)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(flashes, [30, 31, 32, 90, 91, 92, 150, 151, 152]);
        for (i, track) in tracks.iter().enumerate().skip(1) {
            let audio = decode(&[
                "-map",
                &format!("0:{i}"),
                "-ac",
                "1",
                "-ar",
                "48000",
                "-f",
                "f32le",
            ]);
            let offsets: Vec<_> = flashes
                .iter()
                .step_by(3)
                .enumerate()
                .map(|(sec, &frame)| {
                    let mut sample = audio
                        .chunks_exact(4)
                        .enumerate()
                        .skip(sec * 48_000)
                        .find(|(_, bytes)| {
                            f32::from_le_bytes((*bytes).try_into().unwrap()).abs() > 0.08
                        })
                        .unwrap()
                        .0;
                    let at = track
                        .iter()
                        .find_map(|(at, count)| {
                            if sample < *count {
                                Some(at + sample as f64 / 48_000.)
                            } else {
                                sample -= *count;
                                None
                            }
                        })
                        .unwrap();
                    (at - tracks[0][frame].0) * 1000.
                })
                .collect();
            eprintln!(
                "{:?}, track {i} click minus flash in ms {offsets:?}",
                path.file_name().unwrap()
            );
            assert!(offsets.iter().all(|ms| ms.abs() <= 1000. / 60.));
        }
    }
}
