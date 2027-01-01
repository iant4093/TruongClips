//! Direct3D 11 desktop duplication, linear HDR conversion and NVENC.
//! Desktop pixels stay on the GPU. Only a synthetic color strip is read back.
mod gpu;
pub(crate) mod packet;
mod phase;
#[cfg(test)]
mod reference;
mod stream;

use anyhow::{ensure, Context, Result};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Settings {
    pub adapter: u32,
    pub output: u32,
    pub width: u32,
    pub height: u32,
    pub white_scale: f32,
    pub fps: u32,
    pub quality: u8,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Source {
    pub settings: Settings,
    pub monitor: String,
}

impl Source {
    pub(crate) fn check(&self) -> Result<()> {
        let s = self.settings;
        ensure!(
            phase::mask(s.width).is_some()
                && (360..=1440).contains(&s.height)
                && s.height.is_multiple_of(2)
                && (0.1..=1.0).contains(&s.white_scale)
                && (14..=38).contains(&s.quality)
                && (15..=120).contains(&s.fps)
                && self.monitor.len() <= 32
                && !self.monitor.is_empty(),
            "unsupported desktop capture format"
        );
        Ok(())
    }
}

/// Runs in an isolated child, with no IPC server, library, device listeners,
/// or preferences. The parent owns the capture and all three standard pipes.
pub fn run() -> Result<()> {
    use std::io::Read;
    use std::os::windows::io::AsHandle;
    use windows::Win32::{
        Storage::FileSystem::{GetFileType, FILE_TYPE_PIPE},
        System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
    };
    for stream in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: GetStdHandle returns a borrowed handle. Never close it.
        ensure!(
            unsafe { GetFileType(GetStdHandle(stream)?) } == FILE_TYPE_PIPE,
            "native worker needs recorder pipes"
        );
    }
    let source: Source = serde_json::from_str(
        &std::env::args()
            .nth(2)
            .context("missing capture settings")?,
    )?;
    source.check()?;
    let stop = Arc::new(AtomicBool::new(false));
    let input = stop.clone();
    std::thread::Builder::new()
        .name("capture-stop".into())
        .spawn(move || {
            let _ = std::io::stdin().read_exact(&mut [0]);
            input.store(true, Ordering::Release);
        })?;
    // H.264 is binary. Avoid stdout's line buffering and extra writes on
    // embedded newlines. Own only the duplicate, never the process handle.
    let pipe = std::io::stdout().as_handle().try_clone_to_owned()?;
    stream::capture(&source, &stop, std::fs::File::from(pipe))
}

#[cfg(test)]
pub(crate) mod tests;
