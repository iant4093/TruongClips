//! Test-only renderer for the original FFmpeg path. Only synthetic FP16
//! inputs are used here, never desktop pixels.
use super::Settings;
use anyhow::{ensure, Context, Result};
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(super) fn swatch(width: u32) -> Vec<u8> {
    let mut data = Vec::with_capacity(width as usize * 32 * 8);
    for y in 0..32 {
        for x in 0..width {
            let rgb = match y {
                0..=7 => [0, 0, if (x + 2) % 8 >= 4 { 0x3800 } else { 0 }],
                8..=15 => [0, 0, 0x3800],
                // Grays including deep shadows and values above SDR white.
                16..=23 => [(x % 256 * 77) as u16; 3],
                24..=27 => [0x4200, 0x3400, 0x3800],
                _ => [0, 0, 0],
            };
            for val in [rgb[0], rgb[1], rgb[2], 0x3c00u16] {
                data.extend(val.to_le_bytes());
            }
        }
    }
    data
}

pub(super) fn render(settings: Settings, height: u32, bytes: &[u8]) -> Result<Vec<u8>> {
    let ffmpeg = truongclips_media::locate_binary("ffmpeg").context("missing converter")?;
    let size = format!("{}x{height}", settings.width);
    let filter = format!(
        "libplacebo=format=nv12:colorspace=bt709:color_primaries=bt709:color_trc=bt709:\
         range=tv:tonemapping=bt.2390:contrast={:.4}:peak_detect=false:dithering=none:\
         downscaler=bilinear:upscaler=bilinear:deband=false,format=vulkan,hwdownload,format=nv12",
        settings.white_scale,
    );
    // No media from the display or audio devices is sent through these pipes.
    let mut child = Command::new(ffmpeg)
        .creation_flags(0x0800_0000)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-init_hw_device",
            "vulkan=tc:NVIDIA,disable_multiplane=1",
            "-filter_hw_device",
            "tc",
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgbaf16le",
            "-video_size",
            &size,
            "-color_primaries",
            "bt709",
            "-color_trc",
            "linear",
            "-colorspace",
            "rgb",
            "-color_range",
            "pc",
            "-i",
            "pipe:0",
            "-vf",
            &filter,
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    // A stuck Vulkan driver must not hold the session open, including
    // when it blocks before reading the first byte of the synthetic strip.
    let mut input = child.stdin.take().context("missing calibration input")?;
    let output = child.stdout.take().context("missing calibration output")?;
    let len = (settings.width * height * 3 / 2) as usize;
    let now = Instant::now();
    std::thread::scope(|scope| -> Result<Vec<u8>> {
        let io = scope.spawn(move || -> std::io::Result<_> {
            input.write_all(bytes)?;
            drop(input);
            let mut pixels = Vec::with_capacity(len);
            output.take(len as u64 + 1).read_to_end(&mut pixels)?;
            Ok(pixels)
        });
        let status = loop {
            match child.try_wait() {
                Ok(Some(exit)) => break exit,
                Ok(None) if now.elapsed() < Duration::from_millis(3500) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    anyhow::bail!("reference conversion did not finish");
                }
            }
        };
        let pixels = io
            .join()
            .map_err(|_| anyhow::anyhow!("calibration I/O stopped"))??;
        ensure!(
            status.success() && pixels.len() == len,
            "reference conversion failed"
        );
        Ok(pixels)
    })
}

pub(super) fn calibrate(s: Settings) -> Result<([u32; 64], Vec<u8>)> {
    let width = s.width as usize;
    ensure!(
        width > 0 && width <= 4096 && width.is_multiple_of(8),
        "unsupported chroma grid"
    );
    let pixels = render(s, 32, &swatch(s.width))?;
    let mut phase = [0u32; 64];
    let delta = f32::from(pixels[37 * width]) - 128.0;
    ensure!(delta > 30.0, "invalid blue reference");
    for col in 0..width / 2 {
        let mixed = (f32::from(pixels[33 * width + col * 2]) - 128.0) / delta;
        let (base, sign) = [(0., 1.), (7. / 12., 1.), (1., -1.), (5. / 12., -1.)][col % 4];
        let offset = (mixed - base) * sign;
        if offset.abs() < 0.045 {
            phase[col / 32] |= 1 << (col % 32);
        } else {
            ensure!(
                (offset - 1. / 6.).abs() < 0.045,
                "unsupported chroma sampling"
            );
        }
    }
    Ok((phase, pixels))
}
