//! File attachments for Explorer and chat apps. Prepare the entire CF_HDROP
//! before locking the clipboard, then verify its sequence under that lock.
use std::{
    path::Path,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND},
    System::{
        DataExchange::{
            CloseClipboard, EmptyClipboard, GetClipboardSequenceNumber, OpenClipboard,
            SetClipboardData,
        },
        Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE},
    },
    UI::Shell::DROPFILES,
};

const CF_HDROP: u32 = 15;
const BUSY: &str = "Clipboard unavailable. Try copying again.";

pub fn revision() -> Option<i64> {
    // SAFETY: reads the OS counter without opening or reading the clipboard.
    let count = unsafe { GetClipboardSequenceNumber() };
    (count != 0).then_some(i64::from(count))
}

struct Allocation(HGLOBAL);
impl Drop for Allocation {
    fn drop(&mut self) {
        // SAFETY: owned unless SetClipboardData succeeded.
        unsafe {
            let _ = GlobalFree(Some(self.0));
        }
    }
}

struct Open;
impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: created only after OpenClipboard on this same thread.
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn file_name(path: &Path) -> Result<Vec<u16>, &'static str> {
    let raw = path.to_str().ok_or("Invalid file name.")?;
    let cleaned = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        raw.strip_prefix(r"\\?\").unwrap_or(raw).to_string()
    };
    if cleaned.is_empty() || cleaned.contains('\0') {
        return Err("Invalid file name.");
    }
    Ok(cleaned.encode_utf16().chain([0, 0]).collect())
}

fn attachment(path: &Path) -> Result<Allocation, &'static str> {
    let name = file_name(path)?;
    let header = DROPFILES {
        pFiles: std::mem::size_of::<DROPFILES>() as u32,
        fWide: true.into(),
        ..Default::default()
    };
    let offset = std::mem::size_of_val(&header);
    let bytes = offset + std::mem::size_of_val(name.as_slice());
    // SAFETY: a movable block contains exactly one packed DROPFILES and a
    // double-NUL UTF-16 path list. Only transfer ownership after success.
    unsafe {
        let allocation = Allocation(GlobalAlloc(GMEM_MOVEABLE, bytes).map_err(|_| BUSY)?);
        let ptr = GlobalLock(allocation.0).cast::<u8>();
        if ptr.is_null() {
            return Err(BUSY);
        }
        ptr.cast::<DROPFILES>().write_unaligned(header);
        std::ptr::copy_nonoverlapping(name.as_ptr(), ptr.add(offset).cast::<u16>(), name.len());
        let _ = GlobalUnlock(allocation.0);
        Ok(allocation)
    }
}

pub fn copy_file(path: &Path, owner: isize, expected: Option<i64>) -> Result<(), &'static str> {
    if owner == 0 {
        return Err(BUSY);
    }
    let allocation = attachment(path)?;
    // SAFETY: the handle belongs to the invoking app window. This thread owns
    // the open clipboard until _opened drops. Windows takes ownership of
    // the movable allocation only if SetClipboardData succeeds.
    unsafe {
        let deadline = Instant::now() + Duration::from_millis(750);
        while OpenClipboard(Some(HWND(owner as *mut _))).is_err() {
            if Instant::now() >= deadline {
                return Err(BUSY);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _opened = Open;
        if expected.is_some() && expected != revision() {
            return Err("Clipboard changed. Click Copy again to replace it.");
        }
        EmptyClipboard().map_err(|_| BUSY)?;
        let handle = allocation.0;
        SetClipboardData(CF_HDROP, Some(HANDLE(handle.0))).map_err(|_| BUSY)?;
        std::mem::forget(allocation);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_support_unicode_drive_and_network_paths() {
        for (src, name) in [
            (r"\\?\C:\Clips\チーム 👑.mp4", r"C:\Clips\チーム 👑.mp4"),
            (r"\\?\UNC\server\Clips\a b.mp4", r"\\server\Clips\a b.mp4"),
            (r"C:\a[3].mp4", r"C:\a[3].mp4"),
        ] {
            let drop = file_name(Path::new(src)).unwrap();
            assert_eq!(String::from_utf16(&drop).unwrap(), format!("{name}\0\0"));
        }
        assert!(file_name(Path::new("clip\0a")).is_err());
    }

    #[test]
    fn native_file_drop_round_trip() {
        use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
        let sample = Path::new(r"C:\Clips\Siege — 三 👑.mp4");
        let check = |drop: HDROP| {
            let mut chars = [0u16; 256];
            // SAFETY: drop is valid throughout this call and the slice
            // advertises exactly its own capacity to DragQueryFileW.
            unsafe {
                assert_eq!(DragQueryFileW(drop, u32::MAX, None), 1);
                let n = DragQueryFileW(drop, 0, Some(&mut chars)) as usize;
                assert_eq!(
                    String::from_utf16(&chars[..n]).unwrap(),
                    sample.to_str().unwrap()
                );
            }
        };
        let payload = attachment(sample).unwrap();
        let handle = payload.0;
        check(HDROP(handle.0));

        // Only exercise the OS clipboard itself on disposable hosted runners.
        // Local developer machines and self-hosted runners stop at DragQueryFileW.
        if std::env::var("GITHUB_ACTIONS").as_deref() != Ok("true")
            || std::env::var("RUNNER_ENVIRONMENT").as_deref() != Ok("github-hosted")
        {
            return;
        }
        use windows::core::w;
        use windows::Win32::{
            System::DataExchange::GetClipboardData,
            UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP},
        };
        // SAFETY: the hidden owner window lives until the worker exits and
        // the clipboard is closed before releasing it.
        unsafe {
            let window = || {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("STATIC"),
                    None,
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            };
            let owner = window();
            let blocker = window();
            let hwnd = owner.0 as isize;
            copy_file(sample, hwnd, None).unwrap();
            let before = revision().unwrap();
            copy_file(sample, hwnd, Some(before)).unwrap();
            let after = revision().unwrap();
            assert_ne!(before, after);
            assert!(copy_file(Path::new(r"C:\other.mp4"), hwnd, Some(before)).is_err());
            assert_eq!(revision(), Some(after));
            {
                OpenClipboard(Some(blocker)).unwrap();
                let _guard = Open;
                check(HDROP(GetClipboardData(CF_HDROP).unwrap().0));
                let t = Instant::now();
                assert!(std::thread::spawn(move || copy_file(sample, hwnd, None))
                    .join()
                    .unwrap()
                    .is_err());
                assert!(t.elapsed() < Duration::from_secs(3));
            }
            copy_file(sample, hwnd, None).unwrap();
            DestroyWindow(blocker).unwrap();
            DestroyWindow(owner).unwrap();
            println!("Hosted Windows clipboard passed file attachment, changed clipboard, lock timeout and retry");
        }
    }
}
