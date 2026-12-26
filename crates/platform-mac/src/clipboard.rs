//! Write an NSURL directly to the pasteboard, just as Finder does.
use objc2::{rc::autoreleasepool, runtime::ProtocolObject};
use objc2_app_kit::{NSPasteboard, NSPasteboardWriting};
use objc2_foundation::{NSArray, NSString, NSURL};
use std::path::Path;

pub fn revision() -> i64 {
    autoreleasepool(|_| NSPasteboard::generalPasteboard().changeCount() as i64)
}

pub fn copy_file(path: &Path, expected: Option<i64>) -> Result<(), &'static str> {
    autoreleasepool(|_| write_url(&NSPasteboard::generalPasteboard(), path, expected))
}

fn write_url(board: &NSPasteboard, path: &Path, expected: Option<i64>) -> Result<(), &'static str> {
    let text = NSString::from_str(path.to_str().ok_or("Invalid file name.")?);
    let url = NSURL::fileURLWithPath_isDirectory(&text, false);
    let object: &ProtocolObject<dyn NSPasteboardWriting> = ProtocolObject::from_ref(&*url);
    let objects = NSArray::from_slice(&[object]);
    if expected.is_some_and(|v| board.changeCount() as i64 != v) {
        return Err("Clipboard changed. Click Copy again to replace it.");
    }
    board.clearContents();
    if board.writeObjects(&objects) {
        Ok(())
    } else {
        Err("Clipboard unavailable. Try copying again.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_a_single_attachment_and_preserves_newer_contents() {
        autoreleasepool(|_| {
            let board = NSPasteboard::pasteboardWithUniqueName();
            let first = board.changeCount() as i64;
            let path = Path::new("/tmp/Truong Clips/チーム.mp4");
            write_url(&board, path, Some(first)).unwrap();
            let next = board.changeCount();
            assert!(write_url(&board, path, Some(first)).is_err());
            assert_eq!(next, board.changeCount());
            // SAFETY: NSPasteboardTypeFileURL is an immutable AppKit constant.
            let value = board
                .stringForType(unsafe { objc2_app_kit::NSPasteboardTypeFileURL })
                .unwrap();
            assert!(value.to_string().starts_with("file:///tmp/Truong%20Clips/"));
            board.clearContents();
        });
    }
}
