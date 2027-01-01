//! Private worker -> FFmpeg pipe. Give the scheduler a timestamp before
//! it interleaves the five audio streams. An output bitstream filter alone
//! runs too late when the pipe opened after the capture clock started.
//!
//! We use IVF's length and tick fields with an explicit H.264 codec override
//! on the receiving side. This is never an on-disk format. The payload is the
//! original Annex B access unit, with no additional copy or pixel readback.
use super::Settings;
use std::io::{self, Write};

pub(crate) fn send(
    writer: &mut impl Write,
    settings: Settings,
    tick: u64,
    data: &[u8],
) -> io::Result<()> {
    let size = u32::try_from(data.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "video packet too large"))?;
    let mut header = [0u8; 44];
    let start = if tick == 0 {
        // Version 0. The frame count is unknown for a live stream.
        header[..12].copy_from_slice(b"DKIF\0\0\x20\0H264");
        header[12..14].copy_from_slice(&(settings.width as u16).to_le_bytes());
        header[14..16].copy_from_slice(&(settings.height as u16).to_le_bytes());
        header[16..20].copy_from_slice(&settings.fps.to_le_bytes());
        header[20..24].copy_from_slice(&1u32.to_le_bytes());
        0
    } else {
        32
    };
    header[32..36].copy_from_slice(&size.to_le_bytes());
    header[36..].copy_from_slice(&tick.to_le_bytes());
    writer.write_all(&header[start..])?;
    writer.write_all(data)?;
    writer.flush()
}

#[test]
fn packets_carry_the_capture_clock_without_touching_annex_b() {
    let s = Settings {
        adapter: 0,
        output: 0,
        width: 2560,
        height: 1440,
        fps: 120,
        quality: 16,
        white_scale: 0.2,
    };
    let mut stream = Vec::new();
    let first = [0, 0, 0, 1, 0x67, 0x42];
    let second = vec![7u8; 70_000];
    send(&mut stream, s, 0, &first).unwrap();
    send(&mut stream, s, 1 << 34, &second).unwrap();
    assert_eq!(&stream[..4], b"DKIF");
    assert_eq!(&stream[8..12], b"H264");
    assert_eq!(&stream[12..16], &[0, 10, 160, 5]);
    assert_eq!(&stream[16..24], &[120, 0, 0, 0, 1, 0, 0, 0]);
    let mut p = &stream[32..];
    for (tick, frame) in [(0u64, first.as_slice()), (1 << 34, second.as_slice())] {
        assert_eq!(&p[..4], &(frame.len() as u32).to_le_bytes());
        assert_eq!(&p[4..12], &tick.to_le_bytes());
        assert_eq!(&p[12..12 + frame.len()], frame);
        p = &p[12 + frame.len()..];
    }
    assert!(p.is_empty());
}
