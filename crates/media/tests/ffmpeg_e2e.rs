//! Real end-to-end integration test exercising every FFmpeg/FFprobe media feature
//! (probe, multi-track mix, Discord 10 MB export, HDR-to-SDR tonemapping, GIF, Animated WebP,
//! Soundboard MP3/WAV, Waveform peaks, Hover Sprite Sheet, Lossless Frame Grab,
//! Smart Cut atomic write-verify-swap, and Quick Montage Stitcher).

use std::fs;
use std::path::PathBuf;
use tempfile::tempdir;
use truongclips_core::{
    ClipEditPayload, CropPreset, EncoderBackend, ExportPreset, TimeRangeMs, TrackEditSettings,
    VideoCodec,
};
use truongclips_media::{
    atomic_write_verify_swap, build_export_plan, extract_frame_grab, extract_waveform_peaks,
    generate_hover_sprite_sheet, locate_binary, probe_clip, run_ffmpeg, stitch_montage_clips,
};

#[test]
#[ignore = "local editor latency check with packaged FFmpeg"]
fn waveform_first_paint_and_reopen() {
    use std::time::Instant;
    let dir = tempdir().unwrap();
    let src = dir.path().join("minute.mp4");
    let args = [
        "-v",
        "error",
        "-filter_threads",
        "1",
        "-f",
        "lavfi",
        "-i",
        "color=black:s=2560x1440:r=1:d=60",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=400:sample_rate=48000:duration=60",
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-map",
        "1:a",
        "-map",
        "1:a",
        "-map",
        "1:a",
        "-map",
        "1:a",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-threads",
        "1",
        "-c:a",
        "aac",
        src.to_str().unwrap(),
    ];
    run_ffmpeg(&args.map(str::to_owned)).unwrap();
    let info = probe_clip(&src).unwrap();
    assert_eq!(info.tracks.len(), 5);
    let begin = Instant::now();
    let expected = extract_waveform_peaks(&src, 0, 480).unwrap();
    eprintln!("Full waveform without mixer {:?}", begin.elapsed());
    for warm in [false, true] {
        let (tx, rx) = std::sync::mpsc::channel();
        let start = Instant::now();
        let stems = truongclips_media::prepare_editor_audio(
            &src,
            &info.tracks[1..],
            &dir.path().join("stems"),
            info.duration_ms,
            None,
            move |bars| tx.send((start.elapsed(), bars)).unwrap(),
        )
        .unwrap();
        let elapsed = start.elapsed();
        let chunks: Vec<_> = rx.into_iter().collect();
        assert_eq!(stems.len(), 4);
        assert_eq!(chunks.last().unwrap().1, expected);
        assert_eq!(chunks.len() == 1, warm);
        let (first, bars) = &chunks[0];
        assert!(bars.iter().any(|v| *v > 0.0));
        eprintln!("Cached {warm}, first bars {first:?}, all bars and mixer {elapsed:?}");
    }

    // An interrupted or corrupt cache write must leave the original usable.
    let root = dir.path().join("audio_stems");
    fs::create_dir(&root).unwrap();
    let stage = root.join("mux-failed.tmp");
    let target = root.join("example");
    fs::write(&stage, vec![0; 2048]).unwrap();
    truongclips_media::ffmpeg::cache_editor_input(&stage, &target, &src, info.duration_ms);
    assert!(!stage.exists());
    let (tx, rx) = std::sync::mpsc::channel();
    let stems = truongclips_media::prepare_editor_audio(
        &src,
        &info.tracks[1..],
        &target,
        info.duration_ms,
        None,
        move |bars| tx.send(bars).unwrap(),
    )
    .unwrap();
    assert_eq!(stems.len(), 4);
    assert_eq!(rx.into_iter().last().unwrap(), expected);
    assert_eq!(fs::read_dir(root).unwrap().count(), 1);
}

#[test]
fn idle_waveform_reads_only_the_packed_mix_and_retains_tracks_for_editing() {
    use std::sync::atomic::AtomicBool;
    use truongclips_media::ffmpeg::{cache_editor_input, discard_editor_input, editor_audio_cache};
    if locate_binary("ffmpeg").is_none() {
        return;
    }
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("audio_stems");
    fs::create_dir(&root).unwrap();
    let input = root.join("mux-qa.mp4");
    // No playable video is available. Only the compact audio can supply peaks.
    let video = tmp.path().join("game.mp4");
    fs::write(&video, b"test revision").unwrap();
    run_ffmpeg(
        &[
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=d=2:r=48000",
            "-map",
            "0:a",
            "-map",
            "0:a",
            "-c:a",
            "aac",
            input.to_str().unwrap(),
        ]
        .map(str::to_owned),
    )
    .unwrap();
    let expected = extract_waveform_peaks(&input, 0, 480).unwrap();
    let other = root.join("mux-other.mp4");
    fs::copy(&input, &other).unwrap();
    let target = root.join("game");
    let pending = cache_editor_input(&input, &target, &video, 2000).unwrap();
    pending.prepare(&AtomicBool::new(true));
    assert_eq!(editor_audio_cache(&video, &target, 2000), (None, true));
    pending.prepare(&AtomicBool::new(false));
    assert_eq!(
        editor_audio_cache(&video, &target, 2000),
        (Some(expected.clone()), true)
    );
    assert_eq!(editor_audio_cache(&video, &target, 2200), (None, false));
    assert!(!target.exists(), "idle work must not grow the mixer cache");
    discard_editor_input(&target);
    pending.prepare(&AtomicBool::new(false));
    assert!(!target.exists());
    let remaining: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(remaining, std::slice::from_ref(&other));

    // Consuming the temporary tracks promotes their waveform to the
    // regular editor cache, avoiding a second read on the next open.
    let mix = cache_editor_input(&other, &target, &video, 2000).unwrap();
    mix.prepare(&AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    let tracks =
        truongclips_media::prepare_editor_audio(&video, &[], &target, 2000, None, move |peaks| {
            tx.send(peaks).unwrap()
        })
        .unwrap();
    assert!(tracks.is_empty());
    assert_eq!(rx.into_iter().collect::<Vec<_>>(), vec![expected.clone()]);
    assert_eq!(
        editor_audio_cache(&video, &target, 2000),
        (Some(expected), false)
    );
}

#[test]
fn audio_only_cache_requires_the_same_origin_as_the_primary_mp4() {
    if locate_binary("ffmpeg").is_none() || locate_binary("ffprobe").is_none() {
        return;
    }
    let tmp = tempdir().unwrap();
    for (delay, aligned) in [("0", true), ("0.05", false), ("0.25", false)] {
        let file = tmp.path().join(format!("{delay}.mp4"));
        let args = [
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=s=64x64:r=30:d=1",
            "-itsoffset",
            delay,
            "-f",
            "lavfi",
            "-i",
            "sine=d=0.75:r=48000",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-c:v",
            "libx264",
            "-bf",
            "0",
            "-threads",
            "1",
            "-c:a",
            "aac",
            "-avoid_negative_ts",
            "make_zero",
            file.to_str().unwrap(),
        ];
        run_ffmpeg(&args.map(str::to_owned)).unwrap();
        assert_eq!(
            probe_clip(&file).unwrap().audio_starts_at_origin,
            aligned,
            "delay {delay}"
        );
    }
}

#[test]
fn real_ffmpeg_end_to_end_pipeline() {
    if locate_binary("ffmpeg").is_none() || locate_binary("ffprobe").is_none() {
        if std::env::var_os("CI").is_some() {
            panic!("CI requires ffmpeg/ffprobe sidecars to be staged before running ffmpeg_e2e");
        }
        eprintln!("Skipping real_ffmpeg_end_to_end_pipeline: ffmpeg/ffprobe not staged");
        return;
    }

    let dir = tempdir().expect("tempdir");
    let src_clip = dir.path().join("source_multitrack.mp4");

    // 1. Generate a real 3-second 720p30 multi-track (2 AAC audio tracks) test clip
    let gen_args: Vec<String> = vec![
        "-y",
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=1280x720:rate=30:duration=3",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=48000:duration=3",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=660:sample_rate=48000:duration=3",
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-map",
        "2:a",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-b:a",
        "128k",
        &src_clip.to_string_lossy(),
    ]
    .into_iter()
    .map(String::from)
    .collect();
    run_ffmpeg(&gen_args).expect("generate multi-track source clip");

    // 2. FFprobe inspection
    let info = probe_clip(&src_clip).expect("probe_clip");
    assert_eq!(info.width, 1280);
    assert_eq!(info.height, 720);
    assert_eq!(info.tracks.len(), 2);
    assert!(info.duration_ms >= 2800);

    // 3. Multi-track edit + Discord 10 MB export (with 9:16 crop, spot-mute, sync nudge, normalize)
    let mut edit = ClipEditPayload {
        trim_start_ms: 200,
        trim_end_ms: Some(2600),
        auto_normalize_lufs: Some(-14.0),
        tracks: vec![
            TrackEditSettings {
                track_index: 0,
                volume: 0.9,
                muted: false,
                sync_offset_ms: 0,
                fade_in_ms: 150,
                fade_out_ms: 150,
                spot_mutes: vec![TimeRangeMs {
                    start_ms: 500,
                    end_ms: 900,
                }],
            },
            TrackEditSettings {
                track_index: 1,
                volume: 1.1,
                muted: false,
                sync_offset_ms: 25,
                fade_in_ms: 0,
                fade_out_ms: 0,
                spot_mutes: vec![],
            },
        ],
        ..Default::default()
    };
    edit.crop.preset = CropPreset::Vertical9x16Center;

    let discord_out = dir.path().join("discord_10mb.mp4");
    let discord_plan = build_export_plan(
        &src_clip,
        &discord_out,
        info.duration_ms,
        info.tracks.len(),
        &edit,
        ExportPreset::Discord10Mb,
        &[EncoderBackend::X264],
        &[VideoCodec::H264],
        true,
        None,
        false,
    )
    .unwrap();
    run_ffmpeg(&discord_plan.args).expect("Discord 10 MB multi-track export");
    let discord_info = probe_clip(&discord_out).expect("probe discord export");
    assert!(discord_info.file_size_bytes > 1000 && discord_info.file_size_bytes < 10 * 1024 * 1024);
    assert!(discord_info.width < discord_info.height); // 9:16 vertical verified!

    // 4. HDR-to-SDR Hable tonemapping export
    let hdr_edit = ClipEditPayload {
        hdr_to_sdr: true,
        ..Default::default()
    };
    let sdr_out = dir.path().join("tonemapped_sdr.mp4");
    let sdr_plan = build_export_plan(
        &src_clip,
        &sdr_out,
        info.duration_ms,
        info.tracks.len(),
        &hdr_edit,
        ExportPreset::OriginalQuality,
        &[EncoderBackend::X264],
        &[VideoCodec::H264],
        true,
        None,
        true,
    )
    .unwrap();
    run_ffmpeg(&sdr_plan.args).expect("HDR-to-SDR tonemapping export");
    assert!(fs::metadata(&sdr_out).expect("sdr meta").len() > 1000);

    // 5. GIF & Animated WebP & Soundboard MP3/WAV exports
    for (preset, name) in [
        (ExportPreset::Gif, "clip.gif"),
        (ExportPreset::AnimatedWebp, "clip.webp"),
        (ExportPreset::AudioMp3, "sound.mp3"),
        (ExportPreset::AudioWav, "sound.wav"),
    ] {
        let out = dir.path().join(name);
        let plan = build_export_plan(
            &src_clip,
            &out,
            info.duration_ms,
            info.tracks.len(),
            &ClipEditPayload::default(),
            preset,
            &[EncoderBackend::X264],
            &[VideoCodec::H264],
            true,
            None,
            true,
        )
        .unwrap();
        run_ffmpeg(&plan.args).unwrap_or_else(|e| panic!("Preset {name} failed: {e}"));
        assert!(fs::metadata(&out).expect(name).len() > 500);
    }

    // 6. Waveform peak extraction on both audio tracks
    let peaks0 = extract_waveform_peaks(&src_clip, 0, 64).expect("waveform track 0");
    let peaks1 = extract_waveform_peaks(&src_clip, 1, 64).expect("waveform track 1");
    assert_eq!(peaks0.len(), 64);
    assert_eq!(peaks1.len(), 64);
    assert!(peaks0.iter().any(|&v| v > 0.05));
    assert!(peaks1.iter().any(|&v| v > 0.05));

    // The mixer and the timeline must use the same file and waveform
    // alignment on a first open and a cache hit.
    let expected = extract_waveform_peaks(&src_clip, 0, 480).unwrap();
    let preview_dir = dir.path().join("editor");
    for warm in [false, true] {
        let (tx, rx) = std::sync::mpsc::channel();
        let stems = truongclips_media::prepare_editor_audio(
            &src_clip,
            &info.tracks,
            &preview_dir,
            info.duration_ms,
            None,
            move |bars| tx.send(bars).unwrap(),
        )
        .expect("editor preview");
        assert_eq!(stems.len(), 2);
        for stem in stems {
            assert!(fs::metadata(stem.file_path).unwrap().len() > 1024);
        }
        let chunks: Vec<_> = rx.into_iter().collect();
        assert_eq!(chunks.last().unwrap(), &expected);
        if warm {
            assert_eq!(chunks.len(), 1);
        } else {
            assert!(chunks.iter().any(|p| p.contains(&-1.)));
        }
    }

    let (tx, rx) = std::sync::mpsc::channel();
    let stems = truongclips_media::prepare_editor_audio(
        &src_clip,
        &[],
        &dir.path().join("single"),
        info.duration_ms,
        None,
        move |bars| tx.send(bars).unwrap(),
    )
    .unwrap();
    assert!(stems.is_empty());
    assert_eq!(rx.into_iter().last().unwrap(), expected);

    // 7. Hover-to-Scrub 5x4 Sprite Sheet & Lossless Frame Grab
    let sprite = dir.path().join("sprite.jpg");
    generate_hover_sprite_sheet(&src_clip, &sprite, info.duration_ms).expect("sprite sheet");
    assert!(fs::metadata(&sprite).expect("sprite").len() > 1000);

    let frame = dir.path().join("frame.png");
    extract_frame_grab(&src_clip, 1000, &frame).expect("frame grab");
    assert!(fs::metadata(&frame).expect("frame").len() > 1000);

    // 8. Quick Montage Stitcher (2 clips -> ~6s seamless clip)
    let clip2 = dir.path().join("source_copy.mp4");
    fs::copy(&src_clip, &clip2).expect("copy clip2");
    let montage = dir.path().join("montage.mp4");
    stitch_montage_clips(
        &[PathBuf::from(&src_clip), clip2],
        &montage,
        &dir.path().join("work"),
    )
    .expect("montage stitch");
    let montage_info = probe_clip(&montage).expect("probe montage");
    assert!(montage_info.duration_ms >= 5500);
    // Game and mic tracks are mixed into one track every player plays.
    assert_eq!(montage_info.tracks.len(), 1);

    // 9. Atomic Write-Verify-Swap Lossless Trim Replace
    let replace_target = dir.path().join("replace_me.mp4");
    fs::copy(&src_clip, &replace_target).expect("copy replace_target");
    let trim_tmp = dir.path().join("replace_me.tmp.mp4");
    let trim_edit = ClipEditPayload {
        trim_start_ms: 500,
        trim_end_ms: Some(2000),
        ..Default::default()
    };
    let trim_plan = build_export_plan(
        &replace_target,
        &trim_tmp,
        info.duration_ms,
        info.tracks.len(),
        &trim_edit,
        ExportPreset::LosslessSmartCut,
        &[EncoderBackend::X264],
        &[VideoCodec::H264],
        false,
        None,
        false,
    )
    .unwrap();
    run_ffmpeg(&trim_plan.args).expect("smart cut trim");
    let swapped = atomic_write_verify_swap(&replace_target, &trim_tmp).expect("atomic swap");
    assert!(swapped.duration_ms >= 1000 && swapped.duration_ms <= 2200);

    // 10. Video-only clip (0 audio streams, matching Windows capture) with middle cuts & export
    let video_only = dir.path().join("video_only.mp4");
    let vo_gen: Vec<String> = vec![
        "-y",
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=640x360:rate=30:duration=3",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-pix_fmt",
        "yuv420p",
        &video_only.to_string_lossy(),
    ]
    .into_iter()
    .map(String::from)
    .collect();
    run_ffmpeg(&vo_gen).expect("generate video-only clip");
    let vo_info = probe_clip(&video_only).expect("probe video-only");
    assert_eq!(vo_info.tracks.len(), 0);

    let vo_out = dir.path().join("video_only_export.mp4");
    let vo_edit = ClipEditPayload {
        trim_start_ms: 0,
        trim_end_ms: Some(2800),
        middle_cuts: vec![TimeRangeMs {
            start_ms: 800,
            end_ms: 1600,
        }],
        tracks: vec![TrackEditSettings {
            track_index: 0,
            volume: 1.0,
            muted: false,
            ..Default::default()
        }],
        ..Default::default()
    };
    let vo_plan = build_export_plan(
        &video_only,
        &vo_out,
        vo_info.duration_ms,
        vo_info.tracks.len(),
        &vo_edit,
        ExportPreset::Discord10Mb,
        &[EncoderBackend::X264],
        &[VideoCodec::H264],
        true,
        None,
        false,
    )
    .unwrap();
    run_ffmpeg(&vo_plan.args).expect("video-only middle-cut export must succeed");
    let vo_out_info = probe_clip(&vo_out).expect("probe video-only export");
    assert_eq!(vo_out_info.tracks.len(), 0);
    assert!(vo_out_info.duration_ms >= 1500 && vo_out_info.duration_ms <= 2400);

    // 11. Multi-track audio clip with middle cuts + track mixing + post-concat fade + apostrophe SRT path
    let apos_dir = dir.path().join("O'Brien");
    fs::create_dir_all(&apos_dir).expect("apos dir");
    let srt_path = apos_dir.join("burn_test.srt");
    fs::write(
        &srt_path,
        "1\n00:00:00,100 --> 00:00:01,500\nClean shot!\n\n",
    )
    .expect("write srt");
    let mc_audio_out = dir.path().join("multitrack_middlecut_subs.mp4");
    let mut mc_edit = edit.clone();
    mc_edit.middle_cuts = vec![TimeRangeMs {
        start_ms: 900,
        end_ms: 1500,
    }];
    mc_edit.burn_captions = true;
    let mc_plan = build_export_plan(
        &src_clip,
        &mc_audio_out,
        info.duration_ms,
        info.tracks.len(),
        &mc_edit,
        ExportPreset::Discord10Mb,
        &[EncoderBackend::X264],
        &[VideoCodec::H264],
        true,
        Some(&srt_path),
        false,
    )
    .unwrap();
    run_ffmpeg(&mc_plan.args).expect("middle-cut multi-track export with apostrophe SRT path");
    let mc_info = probe_clip(&mc_audio_out).expect("probe mc export");
    assert_eq!(mc_info.tracks.len(), 1);
    assert!(mc_info.duration_ms >= 1300 && mc_info.duration_ms <= 2200);

    // 12. Mixed montage (audio clip + video-only clip of different resolution) preserves audio via anullsrc
    let mixed_montage = dir.path().join("mixed_montage.mp4");
    stitch_montage_clips(
        &[src_clip.clone(), video_only.clone()],
        &mixed_montage,
        &dir.path().join("mixed_work"),
    )
    .expect("mixed audio + video-only montage");
    let mixed_info = probe_clip(&mixed_montage).expect("probe mixed montage");
    assert_eq!(mixed_info.tracks.len(), 1);
    assert!(mixed_info.duration_ms >= 5200);

    // 13. Sidechain ducking with negative sync_offset_ms on trigger track + loudnorm
    //     must not truncate target audio and must resample loudnorm back to 48000 Hz.
    let mut duck_edit = edit.clone();
    duck_edit.tracks[1].sync_offset_ms = -800;
    duck_edit.ducking.enabled = true;
    duck_edit.ducking.trigger_track_index = 1;
    duck_edit.ducking.target_track_index = 0;
    let duck_out = dir.path().join("ducked_loudnorm.mp4");
    let duck_plan = build_export_plan(
        &src_clip,
        &duck_out,
        info.duration_ms,
        info.tracks.len(),
        &duck_edit,
        ExportPreset::Discord10Mb,
        &[EncoderBackend::X264],
        &[VideoCodec::H264],
        true,
        None,
        false,
    )
    .unwrap();
    run_ffmpeg(&duck_plan.args).expect("ducking + loudnorm export");
    let duck_info = probe_clip(&duck_out).expect("probe ducked export");
    assert!(duck_info.duration_ms >= 2100);
    assert_eq!(duck_info.tracks.len(), 1);
    assert_eq!(duck_info.tracks[0].sample_rate_hz, 48_000);

    // 14. MOV container automatically avoids AV1 even when SVT-AV1 is preferred
    let mov_out = dir.path().join("export_no_av1.mov");
    let mov_plan = build_export_plan(
        &src_clip,
        &mov_out,
        info.duration_ms,
        info.tracks.len(),
        &ClipEditPayload::default(),
        ExportPreset::OriginalQuality,
        &[EncoderBackend::SvtAv1, EncoderBackend::X264],
        &[VideoCodec::Av1, VideoCodec::H264],
        true,
        None,
        true,
    )
    .unwrap();
    assert_ne!(mov_plan.selected_encoder, "libsvtav1");
    run_ffmpeg(&mov_plan.args).expect("MOV export falling back off AV1");
    assert!(fs::metadata(&mov_out).expect("mov meta").len() > 1000);

    // 15. Discord exports use H.264 even when AV1 is available, and stay inside the size budget
    let discord_out = dir.path().join("discord_h264.mp4");
    let discord_plan = build_export_plan(
        &src_clip,
        &discord_out,
        info.duration_ms,
        info.tracks.len(),
        &ClipEditPayload::default(),
        ExportPreset::Discord10Mb,
        &[EncoderBackend::SvtAv1, EncoderBackend::X264],
        &[VideoCodec::Av1, VideoCodec::H264],
        true,
        None,
        false,
    )
    .unwrap();
    assert_eq!(discord_plan.selected_encoder, "libx264");
    run_ffmpeg(&discord_plan.args).expect("Discord 10 MB H.264 export");
    let discord_info = probe_clip(&discord_out).expect("probe discord export");
    assert!(discord_info.file_size_bytes > 1000);
    assert!(discord_info.file_size_bytes < 10_000_000);

    // 16. Pure digital silence + loudnorm must not produce NaN/Inf and crash AAC or MP3 encoders
    let silent_edit = ClipEditPayload {
        auto_normalize_lufs: Some(-14.0),
        tracks: vec![TrackEditSettings {
            track_index: 0,
            volume: 0.0,
            muted: false,
            ..Default::default()
        }],
        ..Default::default()
    };
    let silent_mp4 = dir.path().join("silent_loudnorm.mp4");
    let silent_plan = build_export_plan(
        &src_clip,
        &silent_mp4,
        info.duration_ms,
        info.tracks.len(),
        &silent_edit,
        ExportPreset::Discord10Mb,
        &[EncoderBackend::X264],
        &[VideoCodec::H264],
        true,
        None,
        true,
    )
    .unwrap();
    run_ffmpeg(&silent_plan.args).expect("silent loudnorm AAC export must succeed");
    assert!(fs::metadata(&silent_mp4).expect("silent mp4").len() > 1000);

    // 17. Frame grab past EOF for PNG must trigger `-sseof -0.1` fallback and write a non-empty file
    let eof_png = dir.path().join("eof_frame.png");
    extract_frame_grab(&src_clip, 99_000, &eof_png).expect("past-EOF PNG frame grab fallback");
    assert!(fs::metadata(&eof_png).expect("eof png").len() > 100);
}

#[test]
#[ignore = "requires local FFmpeg sidecars and 4K encoding"]
fn four_k_sixty_discord_preview_matches_export_audio() {
    let dir = tempdir().unwrap();
    let source = dir.path().join("4k.mp4");
    let input = [
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=blue:s=3840x2160:r=60:d=1.5",
        "-f",
        "lavfi",
        "-i",
        "sine=f=400:r=48000:d=1.5",
        "-f",
        "lavfi",
        "-i",
        "sine=f=800:r=48000:d=1.5",
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-map",
        "2:a",
        "-c:v",
        "libx264",
        "-threads:v",
        "2",
        "-preset",
        "ultrafast",
        "-c:a",
        "aac",
        source.to_str().unwrap(),
    ]
    .map(String::from);
    run_ffmpeg(&input).unwrap();
    let probe = probe_clip(&source).unwrap();
    assert_eq!((probe.width, probe.height, probe.fps), (3840, 2160, 60.0));
    let edit = ClipEditPayload {
        trim_start_ms: 100,
        trim_end_ms: Some(1400),
        middle_cuts: vec![TimeRangeMs {
            start_ms: 450,
            end_ms: 750,
        }],
        tracks: (0..2)
            .map(|track_index| TrackEditSettings {
                track_index,
                volume: 1.0,
                muted: track_index == 0,
                sync_offset_ms: 0,
                fade_in_ms: 0,
                fade_out_ms: 0,
                spot_mutes: vec![],
            })
            .collect(),
        ..Default::default()
    };
    let render = |preview| {
        let out = dir
            .path()
            .join(if preview { "preview.mp4" } else { "upload.mp4" });
        let mut plan = build_export_plan(
            &source,
            &out,
            probe.duration_ms,
            2,
            &edit,
            ExportPreset::Discord10Mb,
            &[EncoderBackend::X264],
            &[VideoCodec::H264],
            true,
            None,
            preview,
        )
        .unwrap();
        // Bound CPU usage in this integration test while leaving the actual export options intact.
        plan.args.splice(
            plan.args.len() - 1..plan.args.len() - 1,
            ["-threads:v".into(), "2".into()],
        );
        truongclips_media::ffmpeg::run_export_background(
            &plan.args,
            std::time::Duration::from_secs(45),
            None,
        )
        .unwrap();
        let clip = probe_clip(&out).unwrap();
        assert!(
            (clip.duration_ms - 1000).abs() <= 65,
            "duration {}",
            clip.duration_ms
        );
        assert_eq!(clip.tracks.len(), 1);
        assert!(clip.file_size_bytes < 10_000_000);
        let samples = std::process::Command::new(locate_binary("ffmpeg").unwrap())
            .args(["-v", "error", "-i"])
            .arg(&out)
            .args(["-vn", "-f", "s16le", "-ar", "48000", "-ac", "1", "pipe:1"])
            .output()
            .unwrap();
        assert!(samples.status.success());
        let data: Vec<i16> = samples
            .stdout
            .chunks_exact(2)
            .map(|x| i16::from_le_bytes([x[0], x[1]]))
            .collect();
        let crossings = data[4800..43200]
            .windows(2)
            .filter(|p| p[0] < 0 && p[1] >= 0)
            .count();
        assert!(
            (630..=650).contains(&crossings),
            "expected 800 Hz track, saw {crossings} crossings in 800ms"
        );
        data
    };
    let preview = render(true);
    let upload = render(false);
    assert!(preview == upload, "Decoded preview and export differ");
}

#[test]
fn discord_presets_keep_only_selected_tracks_after_cuts_and_report_progress() {
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    };
    if locate_binary("ffmpeg").is_none() || locate_binary("ffprobe").is_none() {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI requires FFmpeg sidecars"
        );
        return;
    }
    let dir = tempdir().unwrap();
    let source = dir.path().join("five-tracks.mkv");
    // Use distinct tones for the mix, game, chat, system and mic so that
    // relaying the combined track in addition to the stems is detectable.
    let frequencies = [350, 650, 1100, 1750, 2400];
    let mut args = ["-v","error","-f","lavfi","-i",
        "testsrc2=s=320x180:r=30:d=3,format=yuv420p10le,setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc"
    ].map(String::from).to_vec();
    for hz in frequencies {
        args.extend([
            "-f".into(),
            "lavfi".into(),
            "-i".into(),
            format!("sine=f={hz}:r=48000:d=3"),
        ]);
    }
    for i in 0..=5 {
        args.extend(["-map".into(), i.to_string()]);
    }
    args.extend(
        [
            "-c:v",
            "ffv1",
            "-threads:v",
            "2",
            "-c:a",
            "pcm_s16le",
            source.to_str().unwrap(),
        ]
        .map(String::from),
    );
    run_ffmpeg(&args).unwrap();
    let clip = probe_clip(&source).unwrap();
    assert!(clip.is_hdr);
    assert_eq!(clip.tracks.len(), 5);
    let original = fs::read(&source).unwrap();
    let mut edit = ClipEditPayload {
        trim_start_ms: 250,
        trim_end_ms: Some(2750),
        middle_cuts: vec![TimeRangeMs {
            start_ms: 1250,
            end_ms: 1750,
        }],
        hdr_to_sdr: true,
        tracks: (0..5)
            .map(|track_index| TrackEditSettings {
                track_index,
                muted: !matches!(track_index, 1 | 3),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    // Silence system audio during the second part of the retained edit.
    edit.tracks[3].spot_mutes.push(TimeRangeMs {
        start_ms: 1750,
        end_ms: 2750,
    });
    for preset in [
        ExportPreset::Discord10Mb,
        ExportPreset::Discord25Mb,
        ExportPreset::Discord50Mb,
    ] {
        let out = dir.path().join(format!("{preset:?}.mp4"));
        let mut plan = build_export_plan(
            &source,
            &out,
            clip.duration_ms,
            5,
            &edit,
            preset,
            &[EncoderBackend::X264],
            &[VideoCodec::H264],
            true,
            None,
            false,
        )
        .unwrap();
        assert_eq!(plan.args.join(" ").matches("tonemap=tonemap=").count(), 1);
        plan.args.splice(
            plan.args.len() - 1..plan.args.len() - 1,
            ["-threads:v".into(), "2".into()],
        );
        let last = Arc::new(AtomicU64::new(0));
        let progress = last.clone();
        truongclips_media::ffmpeg::run_export_with_progress(
            &plan.args,
            std::time::Duration::from_secs(60),
            None,
            Some(Arc::new(move |ms| {
                progress.store(ms, Ordering::Release);
            })),
        )
        .unwrap();
        let output = probe_clip(&out).unwrap();
        assert!(last.load(Ordering::Acquire) >= 1700);
        assert_eq!(output.tracks.len(), 1);
        assert!(!output.is_hdr);
        assert!((output.duration_ms - 2000).abs() <= 80);
        assert!(
            (output.file_size_bytes as u64)
                < u64::from(preset.discord_target_mb().unwrap()) * 1_000_000
        );
        let samples = std::process::Command::new(locate_binary("ffmpeg").unwrap())
            .args(["-v", "error", "-i"])
            .arg(&out)
            .args(["-vn", "-f", "f32le", "-ar", "16000", "-ac", "1", "pipe:1"])
            .output()
            .unwrap();
        assert!(samples.status.success());
        let data = samples
            .stdout
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()) as f64)
            .collect::<Vec<_>>();
        for (start, system) in [(4000, true), (20000, false)] {
            for (idx, hz) in frequencies.iter().enumerate() {
                let step = std::f64::consts::TAU * f64::from(*hz) / 16000.0;
                let (mut a, mut b) = (0., 0.);
                for (n, sample) in data[start..start + 8000].iter().enumerate() {
                    let (sin, cos) = (step * n as f64).sin_cos();
                    a += sample * sin;
                    b += sample * cos;
                }
                let level = a.hypot(b) / 4000.;
                let audible = idx == 1 || (idx == 3 && system);
                assert!(
                    if audible { level > 0.01 } else { level < 0.001 },
                    "{preset:?}: {hz}Hz at {start} = {level}"
                );
            }
        }
        assert_eq!(fs::read(&source).unwrap(), original);
    }
}

#[test]
fn facecam_stays_inside_the_custom_crop_and_follows_source_time() {
    use truongclips_core::{facecam::FacecamEdit, CropSettings};
    use truongclips_media::{build_export_plan_with_facecam, CameraSource};
    let Some(tool) = locate_binary("ffmpeg") else {
        return;
    };
    let dir = tempdir().unwrap();
    let main = dir.path().join("game.mp4");
    let camera = dir.path().join("webcam.mp4");
    let run = |args: &[&str]| {
        run_ffmpeg(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()
    };
    run(&[
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=blue:s=640x360:d=4:r=60,drawbox=x=0:y=0:w=160:h=360:color=white:t=fill",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=523:duration=4",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=700:duration=4",
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-map",
        "2:a",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-c:a",
        "aac",
        main.to_str().unwrap(),
    ]);
    run(&[
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=red:s=640x360:d=2:r=30,drawbox=x=0:y=0:w=320:h=360:color=lime:t=fill",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        camera.to_str().unwrap(),
    ]);
    let before = fs::read(&main).unwrap();
    let layer = CameraSource {
        path: camera.clone(),
        offset_ms: 600,
        duration_ms: 2000,
    };
    let mut edit = ClipEditPayload {
        crop: CropSettings {
            preset: CropPreset::Custom,
            x: 0.25,
            y: 0.25,
            width: 0.5,
            height: 0.5,
            zoom: 1.0,
        },
        facecam: Some(FacecamEdit {
            width: 0.4,
            x: 1.0,
            y: 1.0,
            ..Default::default()
        }),
        tracks: vec![
            TrackEditSettings::default(),
            TrackEditSettings {
                track_index: 1,
                muted: true,
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let render = |edit: &ClipEditPayload, preset: ExportPreset, file: &str| {
        let output = dir.path().join(file);
        let plan = build_export_plan_with_facecam(
            &main,
            &output,
            4000,
            2,
            edit,
            preset,
            &[EncoderBackend::X264],
            &[VideoCodec::H264],
            true,
            None,
            None,
            false,
            Some(&layer),
        )
        .unwrap();
        if !edit.facecam.unwrap().visible
            || matches!(
                preset,
                ExportPreset::AudioMp3 | ExportPreset::LosslessKeyframeCopy
            )
        {
            assert!(!plan.args.iter().any(|s| s == camera.to_str().unwrap()));
        }
        run_ffmpeg(&plan.args).unwrap_or_else(|e| panic!("Failed {file}: {e} {:?}", plan.args));
        output
    };
    let pixels = |path: &std::path::Path, at: &str| {
        let out = std::process::Command::new(&tool)
            .args(["-loglevel", "error", "-ss", at, "-i"])
            .arg(path)
            .args([
                "-an",
                "-frames:v",
                "1",
                "-pix_fmt",
                "rgb24",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), 320 * 180 * 3);
        move |x: usize, y: usize| {
            let pos = (y * 320 + x) * 3;
            let rgb = &out.stdout[pos..pos + 3];
            assert!(rgb.iter().max().unwrap() > &160);
            rgb.iter().enumerate().max_by_key(|(_, v)| *v).unwrap().0
        }
    };
    let full = render(&edit, ExportPreset::OriginalQuality, "full.mp4");
    let probe = probe_clip(&full).unwrap();
    assert_eq!(
        (probe.width, probe.height, probe.tracks.len()),
        (320, 180, 1)
    );
    assert!((probe.duration_ms - 4000).abs() < 100);
    assert!(
        (probe.fps - 60.).abs() < 0.1,
        "The 30 fps camera must not throttle gameplay: {}",
        probe.fps
    );
    assert_eq!(pixels(&full, "0.2")(293, 160), 2);
    let p = pixels(&full, "1.2");
    assert_eq!(
        (p(40, 150), p(205, 160), p(300, 160), p(293, 75)),
        (2, 1, 0, 2)
    );
    assert_eq!(pixels(&full, "3.1")(277, 150), 2);
    // A seek that cannot be represented exactly in the gameplay time base.
    // The source camera runs from game frame 30 through frame 149, inclusive.
    let mut edge = edit.clone();
    edge.trim_start_ms = 333;
    edge.facecam.as_mut().unwrap().sync_ms = -100;
    let edge = render(&edge, ExportPreset::OriginalQuality, "edge.mp4");
    assert_eq!(pixels(&edge, "0.145")(287, 163), 2);
    assert_eq!(pixels(&edge, "0.160")(287, 163), 0);
    assert_eq!(pixels(&edge, "2.140")(287, 163), 0);
    assert_eq!(pixels(&edge, "2.158")(287, 163), 2);
    edit.trim_start_ms = 300;
    edit.middle_cuts = vec![TimeRangeMs {
        start_ms: 1100,
        end_ms: 2100,
    }];
    edit.facecam.as_mut().unwrap().mirror = true;
    let cut = render(&edit, ExportPreset::Discord10Mb, "discord.mp4");
    assert!((probe_clip(&cut).unwrap().duration_ms - 2700).abs() < 100);
    assert_eq!(pixels(&cut, "1.0")(287, 163), 1);
    assert_eq!(pixels(&cut, "1.6")(287, 163), 2);
    edit.facecam.as_mut().unwrap().visible = false;
    let clean = render(&edit, ExportPreset::Discord25Mb, "clean.mp4");
    assert_eq!(pixels(&clean, "1.0")(287, 163), 2);
    edit.facecam.as_mut().unwrap().visible = true;
    edit.facecam.as_mut().unwrap().sync_ms = 500;
    let moved = render(&edit, ExportPreset::OriginalQuality, "moved.mp4");
    assert_eq!(pixels(&moved, "0.6")(287, 163), 2);
    assert_eq!(pixels(&moved, "1.6")(287, 163), 1);
    render(&edit, ExportPreset::Gif, "loop.gif");
    render(&edit, ExportPreset::AnimatedWebp, "loop.webp");
    edit.middle_cuts.clear();
    edit.trim_start_ms = 1303;
    render(&edit, ExportPreset::AudioMp3, "audio.mp3");
    render(&edit, ExportPreset::LosslessKeyframeCopy, "original.mp4");
    let late = render(&edit, ExportPreset::Discord50Mb, "late.mp4");
    assert_eq!(pixels(&late, "0.1")(287, 163), 1);
    // This trim lands between two camera frames. Include the final
    // camera frame until the 1.797 s cutoff, then show clean gameplay.
    assert_eq!(pixels(&late, "1.759")(287, 163), 1);
    assert_eq!(pixels(&late, "1.82")(287, 163), 2);
    assert_eq!(pixels(&late, "2.2")(287, 163), 2);
    render(&edit, ExportPreset::Gif, "single.gif");
    assert_eq!(before, fs::read(main).unwrap());
}
