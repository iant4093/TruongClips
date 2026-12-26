//! Local video-only camera inputs. Never fall back to a device index or the
//! system default when a selected device disappears or its name is ambiguous.
use crate::ffmpeg::{build_background_command, locate_binary, run_binary_cancellable_background};
use std::ffi::OsString;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use truongclips_core::facecam::CameraDevice;

pub fn background_ffmpeg(args: &[String]) -> Result<Command, String> {
    let bin = locate_binary("ffmpeg").ok_or("FFmpeg is missing. Reinstall TruongClips.")?;
    Ok(build_background_command(
        &bin,
        &args.iter().map(OsString::from).collect::<Vec<_>>(),
    ))
}

fn parse_devices(log: &str, mac: bool) -> Vec<CameraDevice> {
    let mut devices: Vec<CameraDevice> = Vec::new();
    let mut video = false;
    let mut last_video = false;
    for line in log.lines() {
        let text = line.split_once("] ").map_or(line, |(_, s)| s).trim();
        if mac {
            if text.contains("AVFoundation video devices:") {
                video = true;
            } else if text.contains("AVFoundation audio devices:") {
                video = false;
            } else if video {
                let Some((index, name)) = text.strip_prefix('[').and_then(|s| s.split_once("] "))
                else {
                    continue;
                };
                let name = name.trim();
                // AVFoundation also accepts screen sources, decimal indices and "default".
                if index.parse::<u32>().is_ok()
                    && !name.starts_with("Capture screen")
                    && !name.starts_with("default")
                    && !name.starts_with(['+', '-'])
                    && !name.starts_with(|c: char| c.is_ascii_digit())
                    && name != "none"
                {
                    devices.push(CameraDevice {
                        id: name.into(),
                        name: name.into(),
                    });
                }
            }
        } else if let Some(name) = text
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix("\" (video)"))
        {
            devices.push(CameraDevice {
                id: name.into(),
                name: name.into(),
            });
            last_video = true;
        } else {
            if last_video {
                if let Some(id) = text
                    .strip_prefix("Alternative name \"")
                    .and_then(|s| s.strip_suffix('"'))
                {
                    // DirectShow replaces ':' in a moniker with '_' so duplicate friendly
                    // names can still be selected without adding an audio input.
                    if !id.is_empty() && !id.contains(':') {
                        devices.last_mut().unwrap().id = id.to_string();
                    }
                }
            }
            last_video = false;
        }
    }
    let known = devices.clone();
    devices.retain(|d| {
        !d.id.contains(':')
            && !d.id.is_empty()
            && !d.name.is_empty()
            && d.id.len() <= 1024
            && d.name.len() <= 1024
            && !d.id.chars().chain(d.name.chars()).any(char::is_control)
            && known
                .iter()
                .filter(|item| {
                    if mac {
                        item.id.starts_with(&d.id)
                    } else {
                        item.id == d.id
                    }
                })
                .count()
                == 1
    });
    devices
}

pub fn list_cameras(cancel: Option<&AtomicBool>) -> Result<Vec<CameraDevice>, String> {
    let mac = cfg!(target_os = "macos");
    let (format, input) = if mac {
        ("avfoundation", "")
    } else if cfg!(windows) {
        ("dshow", "dummy")
    } else {
        return Err("Cameras require Windows or macOS.".into());
    };
    let bin = locate_binary("ffmpeg").ok_or("FFmpeg is missing. Reinstall TruongClips.")?;
    let args = [
        "-hide_banner",
        "-nostdin",
        "-f",
        format,
        "-list_devices",
        "true",
        "-i",
        input,
    ]
    .map(OsString::from);
    // The list-devices command deliberately exits with a nonzero status.
    let (_, _, log) = run_binary_cancellable_background(
        &bin,
        &args,
        Duration::from_secs(8),
        cancel,
        0,
        128 * 1024,
    )
    .map_err(|e| e.to_string())?;
    Ok(parse_devices(&String::from_utf8_lossy(&log), mac))
}

fn input_for(device: &CameraDevice, mac: bool) -> Vec<String> {
    let mut args = [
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
    ]
    .map(String::from)
    .to_vec();
    if mac {
        args.extend([
            "-f".into(),
            "avfoundation".into(),
            "-framerate".into(),
            "30".into(),
            "-i".into(),
            format!("{}:none", device.id),
        ]);
    } else {
        args.extend([
            "-f".into(),
            "dshow".into(),
            "-rtbufsize".into(),
            "8M".into(),
            "-use_video_device_timestamps".into(),
            "0".into(),
            "-i".into(),
            format!("video={}", device.id),
        ]);
    }
    args.extend(["-map", "0:v:0", "-an", "-sn", "-dn"].map(String::from));
    args
}

/// Request the actual output format from DirectShow. This bounds USB and
/// decode work even if the driver's default is e.g. 1080p60. Never resample
/// below the stored 640x360 image. Some webcams support only 4:3 or MJPEG.
pub fn native_camera_mode(input: &[String]) -> Option<Vec<String>> {
    if !input.windows(2).any(|w| w == ["-f", "dshow"]) {
        return None;
    }
    let pos = input.iter().position(|a| a == "-i")?;
    let mut args = input.to_vec();
    args.splice(
        pos..pos,
        ["-video_size", "640x360", "-framerate", "30"].map(String::from),
    );
    Some(args)
}

pub fn camera_input(
    device: &CameraDevice,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<String>, String> {
    let selected = list_cameras(cancel)?
        .into_iter()
        .find(|cam| cam.id == device.id)
        .ok_or("Selected camera unavailable. Reconnect it or choose another camera in Settings.")?;
    Ok(input_for(&selected, cfg!(target_os = "macos")))
}

pub const CAMERA_FILTER: &str = "scale=640:360:force_original_aspect_ratio=increase:flags=fast_bilinear,crop=640:360,setsar=1,format=yuv420p";

/// One deliberate preview frame only. No cache file, camera audio, or recurring probe.
pub fn test_frame(device: &CameraDevice, cancel: Option<&AtomicBool>) -> Result<Vec<u8>, String> {
    let args = camera_input(device, cancel)?;
    // Preview the same framing negotiated by live capture. A driver that
    // rejects 360p gets its default mode, unless the preview was cancelled.
    if let Some(native) = native_camera_mode(&args) {
        let result = test_frame_from(native, cancel);
        if result.is_ok() || cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
            return result;
        }
    }
    test_frame_from(args, cancel)
}

fn test_frame_from(mut args: Vec<String>, cancel: Option<&AtomicBool>) -> Result<Vec<u8>, String> {
    let bin = locate_binary("ffmpeg").ok_or("FFmpeg is missing.")?;
    args.extend(
        [
            "-vf",
            CAMERA_FILTER,
            "-frames:v",
            "1",
            "-threads:v",
            "1",
            "-q:v",
            "5",
            "-f",
            "image2pipe",
            "-c:v",
            "mjpeg",
            "pipe:1",
        ]
        .map(String::from),
    );
    let (status, jpeg, _) = run_binary_cancellable_background(
        &bin,
        &args.iter().map(OsString::from).collect::<Vec<_>>(),
        Duration::from_secs(10),
        cancel,
        512 * 1024,
        1024,
    )
    .map_err(|e| e.to_string())?;
    if status.success() && jpeg.starts_with(&[0xff, 0xd8]) && jpeg.ends_with(&[0xff, 0xd9]) {
        Ok(jpeg)
    } else {
        Err("Could not open this camera. Check camera access and close other camera apps.".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preview_returns_one_bounded_jpeg_without_recording_audio_or_writing_a_file() {
        if locate_binary("ffmpeg").is_none() {
            return;
        }
        let args = [
            "-hide_banner",
            "-nostdin",
            "-filter_threads",
            "1",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=800x600:r=30:d=0.3",
            "-an",
        ]
        .map(String::from)
        .to_vec();
        let jpeg = test_frame_from(args, None).unwrap();
        assert!((1024..512 * 1024).contains(&jpeg.len()));
        assert_eq!(jpeg.windows(2).filter(|w| *w == [0xff, 0xd8]).count(), 1);
    }

    #[test]
    fn dshow_uses_exact_camera_ids_and_never_requests_audio() {
        let items = parse_devices(
            r#"[dshow @ 001] "Webcam" (video)
[dshow @ 001]   Alternative name "@device_pnp_A"
[dshow @ 001] "Webcam" (video)
[dshow @ 001]   Alternative name "@device_pnp_B"
[dshow @ 001] "Mic" (audio)
[dshow @ 001]   Alternative name "@device_cm_audio"
[dshow @ 001] "cam:audio=Mic" (video)"#,
            false,
        );
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].name, "Webcam");
        assert_eq!(items[1].id, "@device_pnp_B");
        let args = input_for(&items[0], false);
        let native = native_camera_mode(&args).unwrap();
        assert!(native.windows(6).any(|w| w
            == [
                "-video_size",
                "640x360",
                "-framerate",
                "30",
                "-i",
                "video=@device_pnp_A"
            ]));
        assert!(native.iter().any(|s| s == "-an"));
        assert!(args.iter().any(|s| s == "video=@device_pnp_A"));
        assert!(!args.iter().any(|s| s.contains("audio=")));
        assert!(args.iter().any(|s| s == "-an"));
    }

    #[test]
    fn avfoundation_filters_screens_ambiguous_names_and_audio() {
        let items=parse_devices("[AVFoundation indev @ 0] AVFoundation video devices:\n[AVFoundation indev @ 0] [0] iPhone Camera\n[AVFoundation indev @ 0] [1] USB\n[AVFoundation indev @ 0] [2] USB\n[AVFoundation indev @ 0] [3] Capture screen 0\n[AVFoundation indev @ 0] [4] 1\n[AVFoundation indev @ 0] AVFoundation audio devices:\n[AVFoundation indev @ 0] [0] Mic",true);
        assert_eq!(items.len(), 1);
        let args = input_for(&items[0], true);
        assert!(native_camera_mode(&args).is_none());
        assert!(args.iter().any(|s| s == "iPhone Camera:none"));
    }
}
