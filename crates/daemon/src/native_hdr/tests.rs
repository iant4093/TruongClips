use super::*;
use anyhow::Result;

fn settings(width: u32, height: u32, white_scale: f32) -> Settings {
    Settings {
        adapter: 0,
        output: 0,
        width,
        height,
        fps: 60,
        white_scale,
        quality: 16,
    }
}

#[test]
fn native_limits_are_strict() {
    let source = |s| Source {
        settings: s,
        monitor: "primary".into(),
    };
    let basic = settings(2560, 1440, 0.2);
    assert!(source(basic).check().is_ok());
    for s in [
        settings(2561, 1440, 0.2),
        settings(2560, 1442, 0.2),
        settings(1920, 1079, 0.2),
        settings(1920, 1080, 0.09),
        settings(2560, 1440, f32::NAN),
        Settings {
            quality: 0,
            ..basic
        },
        Settings {
            fps: u32::MAX,
            ..basic
        },
    ] {
        assert!(source(s).check().is_err());
    }
    assert!(source(settings(1912, 1080, 0.2)).check().is_err());
}

// A deterministic F16 test in the supported linear range, including wide
// gamut negative components, sharp colors, shadow and highlight ramps.
fn pattern(width: u32, height: u32) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((width * height * 8) as usize);
    let mut noise = 37u32;
    for y in 0..height {
        for x in 0..width {
            for c in 0..3 {
                noise = noise.wrapping_mul(1664525).wrapping_add(1013904223);
                let value = match y {
                    0..=31 => (x * 0x4bff / width) as u16,
                    32..=95 if c == (x / 24) % 3 => 0x4400,
                    32..=95 => 0,
                    _ => 0x2800 + ((noise >> 16) % 0x2000) as u16,
                };
                let sign = if y > 95 && noise & 7 == 0 { 0x8000 } else { 0 };
                rgb.extend((value | sign).to_le_bytes());
            }
            // Include partial transparency in otherwise opaque frames.
            let alpha = match y {
                114..=124 => 0x3800_u16,
                125..=130 => 0,
                _ => 0x3c00,
            };
            rgb.extend(alpha.to_le_bytes());
        }
    }
    rgb
}

#[test]
#[ignore = "requires NVIDIA DX11, Vulkan, and FFmpeg. Generated pixels only"]
fn calibrated_widths_match_reference() -> Result<()> {
    for &width in phase::WIDTHS {
        let s = settings(width, 360, 0.2);
        let (reference, _) = reference::calibrate(s)?;
        let mask = phase::mask(width).unwrap();
        assert_eq!(mask, reference, "chroma taps at {width}");
        let gpu = gpu::Gpu::new(s, &mask)?;
        gpu.check_color(&gpu.output()?)?;
    }
    Ok(())
}

#[test]
#[ignore = "requires NVIDIA DX11, Vulkan, and FFmpeg. Generated pixels only"]
fn generated_hdr() -> Result<()> {
    for (w, h, white) in [
        (640, 360, 0.1),
        (1360, 768, 0.25),
        (1680, 1050, 0.3077),
        (1920, 1080, 1.0),
        (2560, 1440, 0.2),
        (2560, 1440, 0.3941),
    ] {
        let config = settings(w, h, white);
        let (calibration, reference) = reference::calibrate(config)?;
        let phase = phase::mask(w).unwrap();
        assert_eq!(phase, calibration);
        let gpu = gpu::Gpu::new(config, &phase)?;
        let out = gpu.output()?;
        gpu.check_color(&out)?;
        let input = gpu.input()?;
        gpu.upload(&input, &reference::swatch(w), 32);
        gpu.convert(&out);
        gpu.verify_swatch(&out, 32, &reference)
            .context("startup swatch")?;
        let frame = pattern(w, h);
        let expected = reference::render(config, h, &frame)?;
        gpu.upload(&input, &frame, h);
        gpu.convert(&out);
        gpu.verify_swatch(&out, h, &expected)
            .context("full-size HDR pattern")?;
        let mut enc = gpu.encoder()?;
        enc.send_texture(&rusty_nvenc::TextureFrame::new(&out.encoder_input, 0))?;
        enc.finish()?;
        let packet = enc.receive_packet()?.unwrap();
        assert!(packet.keyframe && packet.data.len() > 256);
        eprintln!(
            "{w}x{h}, white scale {white}: {} NV12 values within 1 of reference",
            expected.len()
        );
    }
    Ok(())
}

#[test]
fn frame_clock_has_no_accumulated_roundoff() {
    for fps in [15, 24, 30, 59, 60, 90, 120] {
        let frames = 3600 * u64::from(fps);
        assert_eq!(stream::tick(frames, fps).as_secs_f64(), 3600.);
        let d = stream::tick(frames + 1, fps) - stream::tick(frames, fps);
        assert!((d.as_secs_f64() - 1. / f64::from(fps)).abs() < 1e-9);
    }
}

#[test]
#[ignore = "requires NVIDIA DX11 and NVENC. Uses generated input only"]
fn slow_muxer_does_not_freeze_capture_and_broken_pipes_are_reported() -> Result<()> {
    use std::io::{self, Write};
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::time::{Duration, Instant};

    struct Mux {
        blocked: Sender<()>,
        resumed: Receiver<()>,
        packets: usize,
        fail: bool,
    }
    impl Write for Mux {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            if self.packets == 0 {
                self.blocked.send(()).unwrap();
                // The capture loop must still take the next frame even
                // though the muxer has not consumed this packet yet.
                self.resumed.recv_timeout(Duration::from_secs(2)).unwrap();
            }
            if self.fail && self.packets == 2 {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            self.packets += 1;
            Ok(())
        }
    }
    let s = settings(640, 360, 0.2);
    let gpu = gpu::Gpu::new(s, &phase::mask(s.width).unwrap())?;
    let input = gpu.input()?;
    gpu.upload(&input, &pattern(s.width, s.height), s.height);
    let pool = (0..stream::SLOTS)
        .map(|_| gpu.output())
        .collect::<Result<Vec<_>>>()?;
    for fail in [false, true] {
        let (blocked, incoming) = channel();
        let (reply, resumed) = channel();
        let mut mux = Mux {
            blocked,
            resumed,
            packets: 0,
            fail,
        };
        let stop = AtomicBool::default();
        let mut frames = 1;
        gpu.bind(&input);
        let result = stream::encode(
            &gpu,
            &pool,
            gpu.encoder()?,
            &stop,
            &mut mux,
            Instant::now(),
            |_, _| {
                if incoming.try_recv().is_ok() {
                    reply.send(()).unwrap();
                }
                if frames == 30 {
                    stop.store(true, Ordering::Release);
                    return Ok(false);
                }
                frames += 1;
                gpu.bind(&input);
                Ok(true)
            },
        );
        if fail {
            let error = result.unwrap_err().downcast::<io::Error>()?;
            assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        } else {
            result?;
            assert!(mux.packets >= frames);
        }
    }
    Ok(())
}

/// Exercises a stall longer than the native clock watchdog without recycling
/// a still-owned GPU texture, skipping packet bytes or opening the desktop.
#[test]
#[ignore = "requires NVIDIA DX11 and NVENC. Generated pixels only"]
fn delayed_output_preserves_capture_clock_and_packet_order() -> Result<()> {
    use std::io::{self, Write};
    use std::time::{Duration, Instant};
    struct BlockedOutput {
        packets: u64,
    }
    impl Write for BlockedOutput {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            if self.packets == 0 {
                std::thread::sleep(Duration::from_millis(3300));
            }
            self.packets += 1;
            Ok(())
        }
    }
    let s = settings(640, 360, 0.2);
    let gpu = gpu::Gpu::new(s, &phase::mask(s.width).unwrap())?;
    let input = gpu.input()?;
    gpu.upload(&input, &pattern(s.width, s.height), s.height);
    gpu.bind(&input);
    let pool = (0..stream::SLOTS)
        .map(|_| gpu.output())
        .collect::<Result<Vec<_>>>()?;
    let mut dest = BlockedOutput { packets: 0 };
    let stop = AtomicBool::default();
    let mut acquired = 1;
    let encoder = gpu.encoder()?;
    let start = Instant::now();
    stream::encode(&gpu, &pool, encoder, &stop, &mut dest, start, |_, _| {
        if start.elapsed() >= Duration::from_secs(4) {
            stop.store(true, Ordering::Release);
            return Ok(false);
        }
        acquired += 1;
        gpu.bind(&input);
        Ok(true)
    })?;
    eprintln!("delayed output: {acquired} fresh, {} packets", dest.packets);
    assert!(dest.packets >= 239 && acquired >= 228);
    Ok(())
}

// Exercise a continuously changing image even on a locked or idle desktop.
// No duplication, screen data, microphone or facecam. Copy a panning 16-bit
// texture on the GPU and exercise the production clock, shader and encoder.
#[test]
#[ignore = "requires a hardware NVIDIA device. Generates a moving 1440p frame"]
fn motion_hdr() -> Result<()> {
    for fps in [30, 60, 120] {
        measure_motion(fps)?;
    }
    Ok(())
}

fn measure_motion(fps: u32) -> Result<()> {
    let s = Settings {
        fps,
        ..settings(2560, 1440, 0.2)
    };
    let secs = 3;
    let distinct = render_motion(s, secs, std::io::sink(), || {})?;
    let requested = u64::from(fps) * secs;
    eprintln!("{fps} fps, {distinct} of {requested} generated frames submitted");
    assert!(distinct * 100 >= requested * 95);
    Ok(())
}

// Forward the real worker progress to the in-process synthetic mux test.
std::thread_local! {
    pub(crate) static REPORTS: std::cell::RefCell<Option<std::sync::mpsc::Sender<String>>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) fn render_motion(
    s: Settings,
    secs: u64,
    writer: impl std::io::Write + Send,
    ready: impl FnOnce(),
) -> Result<u64> {
    use std::time::{Duration, Instant};
    use windows::Win32::Graphics::Direct3D11::D3D11_BOX;
    let phase = phase::mask(s.width).unwrap();
    let gpu = gpu::Gpu::new(s, &phase)?;
    stream::prioritize_capture();
    let pool = (0..stream::SLOTS)
        .map(|_| gpu.output())
        .collect::<Result<Vec<_>>>()?;
    let enc = gpu.encoder()?;
    let input = gpu.input()?;
    let img = gpu.input()?;
    gpu.upload(&input, &pattern(s.width, s.height), s.height);
    // SAFETY: same format and dimensions, different textures.
    unsafe {
        gpu.context.CopyResource(&img.texture, &input.texture);
    }
    gpu.bind(&input);
    let mut distinct = 1u64;
    let mut x = 0;
    let stop = AtomicBool::default();
    let _task = stream::CaptureTask::enter();
    ready();
    let start = Instant::now();
    stream::encode(&gpu, &pool, enc, &stop, writer, start, |_, _| {
        if start.elapsed() >= Duration::from_secs(secs) {
            stop.store(true, Ordering::Release);
            return Ok(false);
        }
        distinct += 1;
        x = (x + 12) % s.width;
        for (left, right, dst) in [(x, s.width, 0), (0, x, s.width - x)] {
            if left == right {
                continue;
            }
            let area = D3D11_BOX {
                left,
                right,
                top: 0,
                front: 0,
                back: 1,
                bottom: s.height,
            };
            // SAFETY: both horizontal spans fit in their respective images.
            unsafe {
                gpu.context.CopySubresourceRegion(
                    &input.texture,
                    0,
                    dst,
                    0,
                    0,
                    &img.texture,
                    0,
                    Some(&area),
                );
            }
        }
        gpu.bind(&input);
        Ok(true)
    })?;
    Ok(distinct)
}

#[test]
fn dxgi_wait_is_bounded_by_the_next_tick() {
    use std::time::Duration;
    for fps in 15..=120 {
        let period = stream::tick(1, fps);
        let budget = stream::wait_ms(fps, Duration::ZERO);
        if fps <= 60 {
            assert!((15..=25).contains(&budget));
        } else {
            // Reserve half a high-refresh interval for HDR + NVENC.
            assert_eq!(budget, (period / 2).as_millis() as u32);
            assert_eq!(stream::wait_ms(fps, period / 2), 0);
        }
        assert!(Duration::from_millis(u64::from(budget)) < period);
        assert_eq!(stream::wait_ms(fps, period), 0);
    }
    assert_eq!(stream::wait_ms(60, Duration::from_millis(8)), 7);
    assert_eq!(stream::wait_ms(120, Duration::ZERO), 4);
    assert_eq!(stream::wait_ms(120, Duration::from_millis(3)), 1);
}
