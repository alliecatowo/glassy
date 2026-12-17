//! Turn an explicitly pasted macOS clipboard image into a private PNG path.

use std::fs::Permissions;
use std::io::{self, Cursor, Write};
use std::os::unix::fs::PermissionsExt;

use objc2::rc::autoreleasepool;
use objc2_app_kit::{
    NSBitmapImageFileType, NSBitmapImageRep, NSPasteboard, NSPasteboardTypePNG,
    NSPasteboardTypeTIFF,
};
use objc2_foundation::{NSData, NSDictionary};
use tempfile::{Builder, TempDir};

use super::dragdrop::quote_path_for_shell;

const MAX_PNG_BYTES: usize = 16 * 1024 * 1024;
const MAX_DECODED_BYTES: usize = 64 * 1024 * 1024;

/// Keep pasted attachment paths readable while this terminal instance runs.
/// The directory and every image inside are removed when the app drops it.
#[derive(Default)]
pub(super) struct PastedImages {
    directory: Option<TempDir>,
}

impl PastedImages {
    pub(super) fn input(
        &mut self,
        text: Result<String, arboard::Error>,
        image: impl FnOnce() -> Option<Vec<u8>>,
    ) -> io::Result<Option<String>> {
        match text {
            Ok(text) => return Ok(Some(text)),
            Err(arboard::Error::ContentNotAvailable) => {}
            Err(error) => return Err(io::Error::other(error)),
        }
        let Some(bytes) = image() else {
            return Ok(None);
        };
        validate_png(&bytes)?;
        let directory = match &self.directory {
            Some(existing) => existing,
            None => self.directory.insert(
                Builder::new()
                    .prefix("glassy-paste-")
                    .permissions(Permissions::from_mode(0o700))
                    .tempdir()?,
            ),
        };
        let mut image = Builder::new()
            .prefix("image-")
            .suffix(".png")
            .permissions(Permissions::from_mode(0o600))
            .tempfile_in(directory.path())?;
        if image.path().to_str().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "clipboard image path is not UTF-8",
            ));
        }
        image.write_all(&bytes)?;
        let (_, path) = image.keep()?;
        Ok(Some(quote_path_for_shell(&path)))
    }
}

fn validate_png(bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > MAX_PNG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "clipboard image exceeds the PNG size limit",
        ));
    }
    let decoder = png::Decoder::new_with_limits(
        Cursor::new(bytes),
        png::Limits {
            bytes: MAX_DECODED_BYTES,
        },
    );
    let mut reader = decoder.read_info().map_err(io::Error::other)?;
    let size = reader
        .output_buffer_size()
        .filter(|&size| size <= MAX_DECODED_BYTES)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "clipboard image exceeds the decoded size limit",
            )
        })?;
    reader
        .next_frame(&mut vec![0; size])
        .map_err(io::Error::other)?;
    Ok(())
}

/// Called only after a terminal Paste action reports no text flavor. Use the
/// PNG flavor when available, or convert the native TIFF flavor to PNG.
pub(super) fn read_clipboard_png() -> Option<Vec<u8>> {
    autoreleasepool(|_| {
        // Pasteboard access is synchronous on Glassy's main event-loop thread.
        let pasteboard = unsafe { NSPasteboard::generalPasteboard() };
        if let Some(png) = unsafe { pasteboard.dataForType(NSPasteboardTypePNG) } {
            return (png.len() <= MAX_PNG_BYTES).then(|| png.bytes().to_vec());
        }
        let tiff = unsafe { pasteboard.dataForType(NSPasteboardTypeTIFF) }?;
        tiff_to_png(&tiff)
    })
}

fn tiff_to_png(tiff: &NSData) -> Option<Vec<u8>> {
    if tiff.len() > MAX_PNG_BYTES {
        return None;
    }
    let bitmap = unsafe { NSBitmapImageRep::imageRepWithData(tiff) }?;
    let width = usize::try_from(unsafe { bitmap.pixelsWide() }).ok()?;
    let height = usize::try_from(unsafe { bitmap.pixelsHigh() }).ok()?;
    let decoded_bytes = width.checked_mul(height)?.checked_mul(4)?;
    if decoded_bytes == 0 || decoded_bytes > MAX_DECODED_BYTES {
        return None;
    }
    let png = unsafe {
        bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
    }?;
    (png.len() <= MAX_PNG_BYTES).then(|| png.bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use alacritty_terminal::term::TermMode;
    use alacritty_terminal::tty::Shell;
    use alacritty_terminal::vte::ansi::CursorShape;

    use super::*;
    use crate::pty::{EventProxy, Pty};

    fn synthetic_png() -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, 2, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut png = encoder.write_header().unwrap();
        png.write_image_data(&[255, 0, 0, 255, 0, 128, 255, 255])
            .unwrap();
        png.finish().unwrap();
        bytes
    }

    #[test]
    fn synthetic_tiff_converts_to_png_without_a_pasteboard() {
        autoreleasepool(|_| {
            let source = NSData::with_bytes(&synthetic_png());
            let bitmap = unsafe { NSBitmapImageRep::imageRepWithData(&source) }.unwrap();
            let tiff = unsafe { bitmap.TIFFRepresentation() }.unwrap();
            let converted = tiff_to_png(&tiff).unwrap();
            validate_png(&converted).unwrap();
            let mut reader = png::Decoder::new(Cursor::new(converted))
                .read_info()
                .unwrap();
            let mut bytes = vec![0; reader.output_buffer_size().unwrap()];
            let frame = reader.next_frame(&mut bytes).unwrap();
            assert_eq!((frame.width, frame.height), (2, 1));
        });
    }

    #[test]
    fn text_and_unavailable_sources_leave_no_image_files() {
        let mut store = PastedImages::default();
        let good = store
            .input(Ok("ordinary text".into()), || panic!("text must win"))
            .unwrap();
        assert_eq!(good.as_deref(), Some("ordinary text"));
        assert!(
            store
                .input(Err(arboard::Error::ContentNotAvailable), || None)
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .input(Err(arboard::Error::ContentNotAvailable), || Some(
                    b"not a png".to_vec()
                ))
                .is_err()
        );
        assert!(store.directory.is_none());
    }

    #[test]
    fn synthetic_image_is_private_and_arrives_at_real_pty_as_a_bracketed_path() {
        let fixture = synthetic_png();
        let mut store = PastedImages::default();
        let input = store
            .input(Err(arboard::Error::ContentNotAvailable), || {
                Some(fixture.clone())
            })
            .unwrap()
            .unwrap();
        let parent = store.directory.as_ref().unwrap().path().to_owned();
        let image = std::fs::read_dir(&parent)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(image.extension().and_then(|s| s.to_str()), Some("png"));
        assert_eq!(std::fs::read(&image).unwrap(), fixture);
        assert_eq!(input, quote_path_for_shell(&image));
        assert_eq!(
            std::fs::metadata(&parent).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&image).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let child_home = tempfile::tempdir().unwrap();
        let output = child_home.path().join("received");
        let mut expected = b"\x1b[200~".to_vec();
        expected.extend_from_slice(input.as_bytes());
        expected.extend_from_slice(b"\x1b[201~");
        let path_string = |path: &Path| path.to_str().unwrap().to_owned();
        let (tx, rx) = mpsc::channel();
        let command = Shell::new("/bin/sh".into(), vec!["-c".into(),
            "stty raw -echo || exit 1; printf '\\033[?2004h'; dd of=\"$1\" bs=1 count=\"$2\" 2>/dev/null".into(),
            "glassy-image-paste-test".into(), path_string(&output), expected.len().to_string()]);
        let pty = Pty::spawn_with_proxy(
            EventProxy::from_sender(tx, 1),
            80,
            24,
            10,
            20,
            Some(command),
            Some(child_home.path().to_owned()),
            128,
            "",
            CursorShape::Block,
            false,
            HashMap::from([
                ("HOME".into(), path_string(child_home.path())),
                ("ZDOTDIR".into(), path_string(child_home.path())),
                ("HISTFILE".into(), "/dev/null".into()),
            ]),
        )
        .unwrap();
        let timeout = Instant::now() + Duration::from_secs(5);
        while !pty.term.lock().mode().contains(TermMode::BRACKETED_PASTE) {
            assert!(
                Instant::now() < timeout,
                "synthetic PTY did not negotiate bracketed paste"
            );
            let _ = rx.recv_timeout(Duration::from_millis(20));
        }
        pty.paste(&input, true);
        loop {
            if let Ok(received) = std::fs::read(&output)
                && received.len() == expected.len()
            {
                assert_eq!(received, expected);
                break;
            }
            assert!(
                Instant::now() < timeout,
                "the real PTY did not receive the image path"
            );
            let _ = rx.recv_timeout(Duration::from_millis(20));
        }
        drop(pty);
        drop(store);
        assert!(
            !parent.exists(),
            "application-owned image directory should be removed"
        );
    }
}
