//! File identity for a live edit, cache entry or clipboard attachment.
//! Keep this separate from the durable recovery exclusions used on upgrade.
use std::{fs::File, io, path::Path};

pub fn at(path: &Path) -> io::Result<String> {
    of(&File::open(path)?)
}

pub fn of(file: &File) -> io::Result<String> {
    let meta = file.metadata()?;
    let modified = meta
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let id = object(file, &meta)?;
    Ok(format!("{id}-{modified:x}-{:x}", meta.len()))
}

#[cfg(unix)]
fn object(_: &File, meta: &std::fs::Metadata) -> io::Result<String> {
    use std::os::unix::fs::MetadataExt;
    Ok(format!("{:x}-{:x}", meta.dev(), meta.ino()))
}

#[cfg(windows)]
fn object(file: &File, meta: &std::fs::Metadata) -> io::Result<String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the borrowed file remains open throughout the synchronous call
    // and the writable output has the layout required by the Windows API.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0 {
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        if index != 0 {
            return Ok(format!("{:x}-{index:x}", info.dwVolumeSerialNumber));
        }
    }
    // Some network drives do not expose stable indices.
    created(meta)
}

#[cfg(not(any(unix, windows)))]
fn object(_: &File, meta: &std::fs::Metadata) -> io::Result<String> {
    created(meta)
}

#[cfg(not(unix))]
fn created(meta: &std::fs::Metadata) -> io::Result<String> {
    Ok(format!(
        "c{:x}",
        meta.created()?
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_size_and_write_time_are_not_enough_to_reuse_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mp4");
        std::fs::write(&path, b"original").unwrap();
        let original = File::open(&path).unwrap();
        let before = of(&original).unwrap();
        let modified = original.metadata().unwrap().modified().unwrap();
        let renamed = dir.path().join("old.mp4");
        std::fs::rename(&path, &renamed).unwrap();
        assert_eq!(at(&renamed).unwrap(), before);
        std::fs::write(&path, b"replaced").unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            modified
        );
        assert_ne!(at(&path).unwrap(), before);
        assert_eq!(of(&original).unwrap(), before);
    }
}
