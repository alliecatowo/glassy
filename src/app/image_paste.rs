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

const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_DECODED_BYTES: usize = 64 * 1024 * 1024;
const MAX_TIFF_IFDS: usize = 64;
const MAX_TIFF_IFD_ENTRIES: usize = 4096;

/// Keep pasted attachment paths readable while this terminal instance runs.
/// The directory and every image inside are removed by [`PastedImages::clear`]
/// (called from `exiting()`, because a ⌘Q `terminate:` ends the process
/// without dropping `App`) or, as a fallback, when the store is dropped.
#[derive(Default)]
pub(super) struct PastedImages {
    directory: Option<TempDir>,
}

impl PastedImages {
    /// Remove the private directory and every pasted image inside it. Safe to
    /// call repeatedly; a later paste lazily creates a fresh directory.
    pub(super) fn clear(&mut self) -> io::Result<()> {
        match self.directory.take() {
            Some(directory) => directory.close(),
            None => Ok(()),
        }
    }

    pub(super) fn input(
        &mut self,
        text: Result<String, arboard::Error>,
        image: impl FnOnce() -> io::Result<Option<Vec<u8>>>,
    ) -> io::Result<Option<String>> {
        match text {
            Ok(text) => return Ok(Some(text)),
            Err(arboard::Error::ContentNotAvailable) => {}
            Err(error) => return Err(io::Error::other(error)),
        }
        let Some(bytes) = image()? else {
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
    if bytes.len() > MAX_IMAGE_BYTES {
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
pub(super) fn read_clipboard_png() -> io::Result<Option<Vec<u8>>> {
    autoreleasepool(|_| {
        // Pasteboard access is synchronous on Glassy's main event-loop thread.
        let pasteboard = unsafe { NSPasteboard::generalPasteboard() };
        if let Some(png) = unsafe { pasteboard.dataForType(NSPasteboardTypePNG) } {
            if png.len() > MAX_IMAGE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "clipboard PNG exceeds 16 MiB",
                ));
            }
            return Ok(Some(png.bytes().to_vec()));
        }
        let Some(tiff) = (unsafe { pasteboard.dataForType(NSPasteboardTypeTIFF) }) else {
            return Ok(None);
        };
        tiff_to_png(&tiff)
            .map(Some)
            .ok_or_else(|| invalid_tiff("unsupported or oversized clipboard TIFF"))
    })
}

fn tiff_to_png(tiff: &NSData) -> Option<Vec<u8>> {
    if tiff.is_empty() || tiff.len() > MAX_IMAGE_BYTES {
        return None;
    }
    // AppKit decodes TIFF data while creating the bitmap representation. Inspect
    // the classic TIFF directory dimensions first so a small compressed image
    // is screened against the pixel budget before conversion.
    let tiff_bytes = tiff.bytes();
    let (expected_width, expected_height) = tiff_dimensions(tiff_bytes).ok()?;
    let bitmap = unsafe { NSBitmapImageRep::imageRepWithData(tiff) }?;
    let width = usize::try_from(unsafe { bitmap.pixelsWide() }).ok()?;
    let height = usize::try_from(unsafe { bitmap.pixelsHigh() }).ok()?;
    let row_bytes = usize::try_from(unsafe { bitmap.bytesPerRow() }).ok()?;
    let planes = usize::try_from(unsafe { bitmap.numberOfPlanes() }).ok()?;
    let decoded_bytes = row_bytes.checked_mul(height)?.checked_mul(planes)?;
    if (width, height) != (expected_width, expected_height)
        || decoded_bytes == 0
        || decoded_bytes > MAX_DECODED_BYTES
    {
        return None;
    }
    let png = unsafe {
        bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
    }?;
    (png.len() <= MAX_IMAGE_BYTES).then(|| png.bytes().to_vec())
}

/// Read dimensions from every top-level TIFF image directory without decoding
/// pixel data. Bound directory count, entry count, and the combined decoded size
/// before asking AppKit to construct any bitmap representation.
fn tiff_dimensions(bytes: &[u8]) -> io::Result<(usize, usize)> {
    let little_endian = match bytes.get(0..2) {
        Some(b"II") => true,
        Some(b"MM") => false,
        _ => return Err(invalid_tiff("invalid byte order")),
    };
    if tiff_u16(bytes, 2, little_endian) != Some(42) {
        return Err(invalid_tiff("unsupported TIFF header"));
    }

    let mut ifd_offset = tiff_u32(bytes, 4, little_endian)
        .and_then(|offset| usize::try_from(offset).ok())
        .ok_or_else(|| invalid_tiff("invalid first image directory"))?;
    let mut visited = Vec::new();
    let mut first_dimensions = None;
    let mut total_decoded_bytes = 0usize;

    for _ in 0..MAX_TIFF_IFDS {
        if ifd_offset == 0 || visited.contains(&ifd_offset) {
            return Err(invalid_tiff("invalid image directory chain"));
        }
        visited.push(ifd_offset);

        let entry_count = usize::from(
            tiff_u16(bytes, ifd_offset, little_endian)
                .ok_or_else(|| invalid_tiff("truncated image directory"))?,
        );
        if entry_count > MAX_TIFF_IFD_ENTRIES {
            return Err(invalid_tiff("too many image directory entries"));
        }
        let entries_start = ifd_offset
            .checked_add(2)
            .ok_or_else(|| invalid_tiff("invalid image directory offset"))?;
        let entries_bytes = entry_count
            .checked_mul(12)
            .ok_or_else(|| invalid_tiff("invalid image directory size"))?;
        let entries_end = entries_start
            .checked_add(entries_bytes)
            .ok_or_else(|| invalid_tiff("invalid image directory size"))?;
        let next_ifd = tiff_u32(bytes, entries_end, little_endian)
            .and_then(|offset| usize::try_from(offset).ok())
            .ok_or_else(|| invalid_tiff("truncated image directory"))?;

        let mut width = None;
        let mut height = None;
        let mut sample_bytes = None;
        let mut samples = None;
        for index in 0..entry_count {
            let entry = entries_start + index * 12;
            let tag = tiff_u16(bytes, entry, little_endian)
                .ok_or_else(|| invalid_tiff("truncated image directory entry"))?;
            if !matches!(tag, 256 | 257 | 258 | 277) {
                continue;
            }
            let field_type = tiff_u16(bytes, entry + 2, little_endian)
                .ok_or_else(|| invalid_tiff("truncated image dimension"))?;
            let count = tiff_u32(bytes, entry + 4, little_endian)
                .ok_or_else(|| invalid_tiff("truncated image dimension"))?;
            if tag == 258 {
                // BitsPerSample, up to four SHORT values.
                if sample_bytes.is_some() || field_type != 3 || !(1..=4).contains(&count) {
                    return Err(invalid_tiff("unsupported TIFF sample layout"));
                }
                let offset = if count <= 2 {
                    entry + 8
                } else {
                    tiff_u32(bytes, entry + 8, little_endian)
                        .ok_or_else(|| invalid_tiff("missing sample offset"))?
                        as usize
                };
                let mut max_bytes = 1;
                for i in 0..count as usize {
                    let bits = tiff_u16(bytes, offset + 2 * i, little_endian)
                        .filter(|b| (1..=16).contains(b))
                        .ok_or_else(|| invalid_tiff("unsupported TIFF sample depth"))?;
                    max_bytes = max_bytes.max(usize::from(bits.div_ceil(8)));
                }
                sample_bytes = Some((count as usize, max_bytes));
                continue;
            }
            if count != 1 {
                return Err(invalid_tiff("unsupported image dimension field"));
            }
            let value = match field_type {
                3 => tiff_u16(bytes, entry + 8, little_endian).map(u32::from),
                4 => tiff_u32(bytes, entry + 8, little_endian),
                _ => None,
            }
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| invalid_tiff("unsupported image dimension field"))?;
            if tag == 277 {
                // SamplesPerPixel
                if samples.is_some() || field_type != 3 || !(1..=4).contains(&value) {
                    return Err(invalid_tiff("unsupported TIFF channel count"));
                }
                samples = Some(value);
            } else if tag == 256 {
                if width.is_some() {
                    return Err(invalid_tiff("duplicate image width"));
                }
                width = Some(value);
            } else {
                if height.is_some() {
                    return Err(invalid_tiff("duplicate image height"));
                }
                height = Some(value);
            }
        }

        let dimensions = (
            width.ok_or_else(|| invalid_tiff("missing image width"))?,
            height.ok_or_else(|| invalid_tiff("missing image height"))?,
        );
        // AppKit may expand grayscale or RGB to four channels.
        let (count, depth) = sample_bytes.unwrap_or((1, 1));
        if count != samples.unwrap_or(1) {
            return Err(invalid_tiff("inconsistent TIFF channel metadata"));
        }
        let decoded_bytes = dimensions
            .0
            .checked_mul(dimensions.1)
            .and_then(|pixels| pixels.checked_mul(4 * depth))
            .filter(|&size| size > 0 && size <= MAX_DECODED_BYTES)
            .ok_or_else(|| invalid_tiff("image exceeds the decoded size limit"))?;
        total_decoded_bytes = total_decoded_bytes
            .checked_add(decoded_bytes)
            .filter(|&size| size <= MAX_DECODED_BYTES)
            .ok_or_else(|| invalid_tiff("TIFF exceeds the decoded size limit"))?;
        first_dimensions.get_or_insert(dimensions);

        if next_ifd == 0 {
            return first_dimensions.ok_or_else(|| invalid_tiff("missing image directory"));
        }
        if visited.len() == MAX_TIFF_IFDS {
            return Err(invalid_tiff("too many TIFF images"));
        }
        ifd_offset = next_ifd;
    }
    Err(invalid_tiff("too many TIFF images"))
}

fn tiff_u16(bytes: &[u8], offset: usize, little_endian: bool) -> Option<u16> {
    let pair: [u8; 2] = bytes.get(offset..offset.checked_add(2)?)?.try_into().ok()?;
    Some(if little_endian {
        u16::from_le_bytes(pair)
    } else {
        u16::from_be_bytes(pair)
    })
}

fn tiff_u32(bytes: &[u8], offset: usize, little_endian: bool) -> Option<u32> {
    let word: [u8; 4] = bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?;
    Some(if little_endian {
        u32::from_le_bytes(word)
    } else {
        u32::from_be_bytes(word)
    })
}

fn invalid_tiff(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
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

    fn tiff_with_dimensions(width: u32, height: u32, little_endian: bool) -> Vec<u8> {
        let mut bytes = Vec::new();

        if little_endian {
            bytes.extend_from_slice(b"II");
        } else {
            bytes.extend_from_slice(b"MM");
        }
        push_tiff_u16(&mut bytes, 42, little_endian);
        push_tiff_u32(&mut bytes, 8, little_endian);
        push_tiff_u16(&mut bytes, 2, little_endian);
        push_tiff_u16(&mut bytes, 256, little_endian);
        push_tiff_u16(&mut bytes, 4, little_endian);
        push_tiff_u32(&mut bytes, 1, little_endian);
        push_tiff_u32(&mut bytes, width, little_endian);
        push_tiff_u16(&mut bytes, 257, little_endian);
        push_tiff_u16(&mut bytes, 4, little_endian);
        push_tiff_u32(&mut bytes, 1, little_endian);
        push_tiff_u32(&mut bytes, height, little_endian);
        push_tiff_u32(&mut bytes, 0, little_endian);
        bytes
    }

    fn push_tiff_u16(bytes: &mut Vec<u8>, value: u16, little_endian: bool) {
        let encoded = if little_endian {
            value.to_le_bytes()
        } else {
            value.to_be_bytes()
        };
        bytes.extend_from_slice(&encoded);
    }

    fn push_tiff_u32(bytes: &mut Vec<u8>, value: u32, little_endian: bool) {
        let encoded = if little_endian {
            value.to_le_bytes()
        } else {
            value.to_be_bytes()
        };
        bytes.extend_from_slice(&encoded);
    }

    #[test]
    fn tiff_preflight_reads_both_byte_orders_and_rejects_oversized_pixels() {
        assert_eq!(
            tiff_dimensions(&tiff_with_dimensions(640, 480, true)).unwrap(),
            (640, 480)
        );
        assert_eq!(
            tiff_dimensions(&tiff_with_dimensions(640, 480, false)).unwrap(),
            (640, 480)
        );
        assert!(tiff_dimensions(&tiff_with_dimensions(20_000_000, 1, true)).is_err());
    }

    #[test]
    fn tiff_preflight_accounts_for_high_depth_and_rejects_duplicate_tags() {
        let mut bytes = tiff_with_dimensions(4000, 3000, true);
        bytes[8..10].copy_from_slice(&3u16.to_le_bytes());
        bytes.splice(34..34, [2, 1, 3, 0, 1, 0, 0, 0, 8, 0, 0, 0]);
        assert_eq!(tiff_dimensions(&bytes).unwrap(), (4000, 3000));
        bytes[42] = 16;
        assert!(tiff_dimensions(&bytes).is_err());
        bytes[42] = 32;
        assert!(tiff_dimensions(&bytes).is_err());
        bytes[42] = 8;
        bytes[34] = 0;
        assert!(tiff_dimensions(&bytes).is_err());
        let mut cyclic = tiff_with_dimensions(1, 1, true);
        cyclic[34..38].copy_from_slice(&8u32.to_le_bytes());
        assert!(tiff_dimensions(&cyclic).is_err());
    }

    #[test]
    fn tiff_preflight_rejects_truncated_and_excessive_directory_chains() {
        let mut truncated = tiff_with_dimensions(2, 1, true);
        truncated.pop();
        assert!(tiff_dimensions(&truncated).is_err());

        let mut chained = tiff_with_dimensions(2, 1, true);
        let next_ifd = chained.len() as u32;
        chained[34..38].copy_from_slice(&next_ifd.to_le_bytes());
        chained.extend_from_slice(&tiff_with_dimensions(20_000_000, 1, true)[8..]);
        assert!(tiff_dimensions(&chained).is_err());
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
                .input(Err(arboard::Error::ContentNotAvailable), || Ok(None))
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .input(Err(arboard::Error::ContentNotAvailable), || Ok(Some(
                    b"not a png".to_vec()
                )))
                .is_err()
        );
        assert!(
            store
                .input(Err(arboard::Error::ContentNotAvailable), || Err(
                    invalid_tiff("unsupported TIFF")
                ))
                .is_err()
        );
        assert!(store.directory.is_none());
    }

    #[test]
    fn clear_removes_pasted_images_without_dropping_the_store() {
        // ⌘Q runs `exiting()` but never drops `App`, so cleanup must not rely
        // on `Drop`: the store stays alive across `clear()` here.
        let mut store = PastedImages::default();
        store.clear().unwrap();
        let fixture = synthetic_png();
        store
            .input(Err(arboard::Error::ContentNotAvailable), || {
                Ok(Some(fixture.clone()))
            })
            .unwrap()
            .unwrap();
        let parent = store.directory.as_ref().unwrap().path().to_owned();
        assert!(parent.exists());
        store.clear().unwrap();
        assert!(!parent.exists(), "clear must remove the image directory");
        assert!(store.directory.is_none());
        store.clear().unwrap();

        // A paste after clearing still works, in a fresh private directory.
        store
            .input(Err(arboard::Error::ContentNotAvailable), || {
                Ok(Some(fixture.clone()))
            })
            .unwrap()
            .unwrap();
        let fresh = store.directory.as_ref().unwrap().path().to_owned();
        assert!(fresh.exists());
        store.clear().unwrap();
        assert!(!fresh.exists());
    }

    #[test]
    fn synthetic_image_is_private_and_arrives_at_real_pty_as_a_bracketed_path() {
        let fixture = synthetic_png();
        let mut store = PastedImages::default();
        let input = store
            .input(Err(arboard::Error::ContentNotAvailable), || {
                Ok(Some(fixture.clone()))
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
