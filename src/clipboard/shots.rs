//! Win+PrtSc: Windows keeps each one as "Screenshot (12).png" in Pictures\Screenshots.
//!
//! It also puts the picture on the clipboard, but the next one takes its place
//! there: of several taken quickly only the last may ever be read. So the
//! folder is watched too, and every one ends up in the history. The thread
//! sleeps until Windows says that something in the folder changed.
//!
//! Snipping Tool's and our own pictures have a date in their name and are left
//! alone: they are not taken with Win+PrtSc.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use windows::Win32::Foundation::WAIT_OBJECT_0;
use windows::Win32::Storage::FileSystem::{
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FindCloseChangeNotification, FindFirstChangeNotificationW,
    FindNextChangeNotification,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Threading::{INFINITE, WaitForSingleObject};
use windows::Win32::UI::Shell::{FOLDERID_Screenshots, KF_FLAG_CREATE, SHGetKnownFolderPath};
use windows::core::HSTRING;

use super::imaging;
use super::store::MAX_IMAGE_BYTES;
use crate::events::{AppEvent, EventSender};
use crate::log;
use crate::net;

/// Windows is still writing: looked at again after this long, this often.
const AGAIN: Duration = Duration::from_millis(100);
const TRIES: u32 = 50;
/// The folder is gone or can't be watched: tried again after this long.
const LATER: Duration = Duration::from_secs(60);

/// One screenshot as Windows saved it.
pub struct Shot {
    pub png: Vec<u8>,
    /// What `pixels_of` says about it.
    pub pixels: u64,
}

/// Without the picture: events may be logged.
impl std::fmt::Debug for Shot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Shot({} bytes)", self.png.len())
    }
}

/// The number in the name of a picture Win+PrtSc made: some words without a
/// digit (they are in Windows' language), then a number in brackets.
fn number_of(name: &str) -> Option<u64> {
    let (stem, kind) = name.rsplit_once('.')?;
    let (words, n) = stem.strip_suffix(')')?.rsplit_once('(')?;
    let ours = kind.eq_ignore_ascii_case("png") && !words.trim().is_empty() && !words.contains(|c: char| c.is_ascii_digit());
    (ours && n.bytes().all(|b| b.is_ascii_digit())).then(|| n.parse().ok()).flatten()
}

/// The pictures in `dir` that Win+PrtSc made, in the order they were taken.
fn pictures(dir: &Path) -> BTreeSet<(u64, String)> {
    let Ok(all) = std::fs::read_dir(dir) else { return BTreeSet::new() };
    all.flatten().filter_map(|e| e.file_name().into_string().ok()).filter_map(|n| Some((number_of(&n)?, n))).collect()
}

/// A PNG ends with this chunk; before that it isn't written to its end.
fn is_whole(png: &[u8]) -> bool {
    const END: &[u8] = b"IEND\xAE\x42\x60\x82";
    imaging::is_png(png) && png.ends_with(END)
}

fn read_whole(file: &Path) -> Option<Vec<u8>> {
    for _ in 0..TRIES {
        match std::fs::read(file) {
            Ok(png) if is_whole(&png) => return Some(png),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            _ => std::thread::sleep(AGAIN),
        }
    }
    None
}

/// The same number for the same picture, however it was packed. Its
/// transparency doesn't count: the clipboard's copy may not have any.
pub fn pixels_of(png: &[u8]) -> Option<u64> {
    const HEADER: usize = 40;
    const SIZE: std::ops::Range<usize> = 4..12;
    let dib = imaging::png_to_dib(png).ok()?;
    let mix = |h: u64, v: u32| (h ^ u64::from(v)).wrapping_mul(0x0100_0000_01B3);
    let size = dib.get(SIZE)?.chunks_exact(4).fold(0xCBF2_9CE4_8422_2325, |h, b| mix(h, u32::from_le_bytes([b[0], b[1], b[2], b[3]])));
    Some(dib.get(HEADER..)?.chunks_exact(4).fold(size, |h, p| mix(h, u32::from_le_bytes([p[0], p[1], p[2], 0]))))
}

/// Windows makes the folder with the first screenshot; that one counts too,
/// so it is made now.
fn folder() -> Option<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_Screenshots, KF_FLAG_CREATE, None).ok()?;
        let path = p.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(p.0 as *const _));
        path
    }
}

/// Tells of every screenshot from now on, for as long as the app runs.
pub fn spawn(tx: EventSender) {
    net::spawn("screenshots-watch", move || {
        loop {
            match folder() {
                Some(dir) => watch(&dir, |shot| tx.send(AppEvent::ScreenshotKept(shot))),
                None => log::debug("there is no folder for screenshots"),
            }
            std::thread::sleep(LATER);
        }
    });
}

/// Gives each new screenshot in `dir` to `tell`; ends when the folder can't
/// be watched any more.
fn watch(dir: &Path, mut tell: impl FnMut(Shot)) {
    unsafe {
        let change = match FindFirstChangeNotificationW(&HSTRING::from(dir.as_os_str()), false, FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE) {
            Ok(h) => h,
            Err(e) => return log::debug(&format!("screenshots can't be watched: {e}")),
        };
        let mut known = pictures(dir);
        while WaitForSingleObject(change, INFINITE) == WAIT_OBJECT_0 {
            // Asked for the next change before looking, so none is missed.
            if FindNextChangeNotification(change).is_err() {
                break;
            }
            let now = pictures(dir);
            for (_, name) in now.difference(&known) {
                let Some(png) = read_whole(&dir.join(name)).filter(|p| p.len() <= MAX_IMAGE_BYTES) else { continue };
                if let Some(pixels) = pixels_of(&png) {
                    tell(Shot { png, pixels });
                }
            }
            known = now;
        }
        let _ = FindCloseChangeNotification(change);
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::clipboard::watch::{bmp_from_dib, dib_from_bgra};

    /// A small picture in one colour.
    pub fn picture(shade: u8, alpha: u8) -> Vec<u8> {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let px: Vec<u8> = std::iter::repeat_n([shade, 20, 30, alpha], 8 * 4).flatten().collect();
        imaging::to_png(&bmp_from_dib(&dib_from_bgra(8, 4, &px)).unwrap()).unwrap()
    }

    #[test]
    fn only_what_win_prtsc_made_counts() {
        assert_eq!(number_of("Screenshot (1).png"), Some(1));
        assert_eq!(number_of("Screenshot (204).PNG"), Some(204));
        assert_eq!(number_of("Captura de pantalla (3).png"), Some(3));
        assert_eq!(number_of("屏幕截图(7).png"), Some(7));
        for other in ["Screenshot 2026-12-31 151203.png", "Screenshot 2026-12-31 151203 (1).png", "Screenshot 2026-12-07 at 03.45.12.png", "Screenshot (1).jpg", "Screenshot ().png", "(1).png", "Screenshot (a).png", "x"] {
            assert_eq!(number_of(other), None, "{other}");
        }
    }

    #[test]
    fn a_picture_still_being_written_is_not_whole() {
        let png = picture(1, 255);
        assert!(is_whole(&png));
        assert!(!is_whole(&png[..png.len() - 1]) && !is_whole(&[]));
    }

    #[test]
    fn the_same_pixels_are_known_again_without_their_transparency() {
        assert_eq!(pixels_of(&picture(1, 255)), pixels_of(&picture(1, 0)));
        assert_ne!(pixels_of(&picture(1, 255)), pixels_of(&picture(2, 255)));
        assert_eq!(pixels_of(b"no picture"), None);
    }

    #[test]
    fn ten_screenshots_in_a_row_are_all_told_of_in_order() {
        let dir = std::env::temp_dir().join(format!("np-shots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Screenshot (1).png"), picture(0, 255)).unwrap();
        let (tell, told) = std::sync::mpsc::channel();
        let there = dir.clone();
        std::thread::spawn(move || {
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            }
            watch(&there, |s| {
                let _ = tell.send(s.pixels);
            });
        });
        std::thread::sleep(Duration::from_millis(500));
        let all: Vec<Vec<u8>> = (10..20).map(|n| picture(n, 255)).collect();
        for (n, png) in all.iter().enumerate() {
            // In two steps, as a slow disk would.
            let file = dir.join(format!("Screenshot ({}).png", n + 2));
            std::fs::write(&file, &png[..20]).unwrap();
            std::thread::sleep(Duration::from_millis(30));
            std::fs::write(&file, png).unwrap();
        }
        std::fs::write(dir.join("Screenshot 2026-12-31 151203.png"), picture(99, 255)).unwrap();
        let got: Vec<u64> = (0..10).map(|_| told.recv_timeout(Duration::from_secs(20)).unwrap()).collect();
        assert_eq!(got, all.iter().map(|p| pixels_of(p).unwrap()).collect::<Vec<_>>(), "not the one that was there before");
        assert!(told.recv_timeout(Duration::from_millis(500)).is_err(), "and nothing else");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
