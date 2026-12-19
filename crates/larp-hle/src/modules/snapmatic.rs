//! Snapmatic: a copy of each in-game phone photo in `Pictures\VODKA
//! Snapmatic`.
//!
//! The title does not keep a photo in a game save: it writes the file
//! `GA4xx_<id>` (and its thumbnail `GA8xx_<id>`) straight into persistent
//! local storage, in its own `ASAV` wrapper: a header, one JPEG, zeros, and
//! `JEND`. `files.rs` calls [`written`] when the title opens such a file
//! for writing; a detached thread waits for the file to be complete, cuts
//! the JPEG out and writes it, so the title's thread never waits for it.
//! `LARP_SNAPMATIC_EXPORT=0` turns the export off.

use std::ffi::OsString;
use std::io::Write as _;
use std::os::windows::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// Photos being exported now, so a title opening one file twice is not
/// exported twice at once.
static BUSY: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// How long to wait for the title to finish writing a photo, in steps.
const WAIT_STEPS: u32 = 80;
const WAIT_STEP: Duration = Duration::from_millis(250);

/// Exported by default; `LARP_SNAPMATIC_EXPORT=0` (or `off`, `false`, `no`)
/// turns it off.
fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        larp_core::switch::word("LARP_SNAPMATIC_EXPORT", &["0", "off", "false", "no"]).is_none()
    })
}

/// Whether `name` is a full photo file: `GA4`, two digits, `_`, the id.
/// The thumbnail (`GA8..`) shows the same picture, cropped, and is left.
fn is_photo(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() > 6 && b.starts_with(b"GA4") && b[3].is_ascii_digit() && b[4].is_ascii_digit() && b[5] == b'_'
}

/// The JPEG inside a finished photo file: `ASAV` first and `JEND` last,
/// the JPEG from its first start marker to its last end marker.
fn extract(data: &[u8]) -> Option<&[u8]> {
    if !data.starts_with(b"ASAV") || !data.ends_with(b"JEND") {
        return None;
    }
    let start = data.windows(3).position(|w| w == [0xFF, 0xD8, 0xFF])?;
    let end = data.windows(2).rposition(|w| w == [0xFF, 0xD9])? + 2;
    data.get(start..end).filter(|jpeg| jpeg.len() > 3)
}

/// A photo file that does not overwrite an existing one: `<name>.jpg`, then
/// `<name>_1.jpg`, `<name>_2.jpg`, and so on, reserved with an exclusive
/// create. Returns the empty file, open, for the caller to write; `None`
/// if none can be created.
fn photo_path(folder: &Path, name: &str) -> Option<(PathBuf, std::fs::File)> {
    for n in 0.. {
        let path = if n == 0 {
            folder.join(format!("{name}.jpg"))
        } else {
            folder.join(format!("{name}_{n}.jpg"))
        };
        match std::fs::File::create_new(&path) {
            Ok(file) => return Some((path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                tracing::warn!(path = %path.display(), %e, "snapmatic: cannot create the file");
                return None;
            }
        }
    }
    unreachable!("every photo file name is taken")
}

/// Whether `<name>.jpg` is already in `folder` with exactly `jpeg`.
fn already_saved(folder: &Path, name: &str, jpeg: &[u8]) -> bool {
    let path = folder.join(format!("{name}.jpg"));
    std::fs::metadata(&path).is_ok_and(|m| m.len() == jpeg.len() as u64)
        && std::fs::read(&path).is_ok_and(|existing| existing == jpeg)
}

/// Writes `jpeg` to `folder`: an identical file already there is kept, a
/// different one gets a free `_N` suffix, a failed write leaves no file.
fn save_to(folder: &Path, name: &str, jpeg: &[u8]) {
    if already_saved(folder, name, jpeg) {
        tracing::info!(name, "snapmatic: photo already saved; identical file kept");
        return;
    }
    let Some((path, mut file)) = photo_path(folder, name) else {
        return;
    };
    if let Err(e) = file.write_all(jpeg) {
        drop(file);
        let _ = std::fs::remove_file(&path);
        tracing::warn!(name, %e, "snapmatic: not saved");
        return;
    }
    tracing::info!(path = %path.display(), bytes = jpeg.len(), "snapmatic: photo saved");
}

/// Waits for the photo file at `path` to be complete, then exports it.
fn export(path: &Path, name: &str) {
    let mut seen = String::from("not read yet");
    for _ in 0..WAIT_STEPS {
        match std::fs::read(path) {
            Ok(data) => {
                if let Some(jpeg) = extract(&data) {
                    let Some(folder) = super::display::snapmatic_folder() else {
                        tracing::warn!(name, "snapmatic: not saved; no pictures folder");
                        return;
                    };
                    save_to(&folder, name, jpeg);
                    return;
                }
                seen = format!("{} bytes, not a finished photo file yet", data.len());
            }
            Err(e) => seen = format!("cannot read it: {e}"),
        }
        std::thread::sleep(WAIT_STEP);
    }
    tracing::warn!(name, %seen, "snapmatic: not saved; the file never became a finished photo");
}

/// The title opened `host_path` (a host path, NUL-terminated or not) for
/// writing. A photo file starts an export on a detached thread.
pub(super) fn written(host_path: &[u16]) {
    let wide = host_path.strip_suffix(&[0]).unwrap_or(host_path);
    let path = PathBuf::from(OsString::from_wide(wide));
    let Some(name) = path.file_name().and_then(|n| n.to_str()).filter(|n| is_photo(n)) else {
        return;
    };
    if !enabled() {
        return;
    }
    let name = name.to_owned();
    {
        let mut busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
        if busy.contains(&path) {
            return;
        }
        busy.push(path.clone());
    }
    tracing::info!(path = %path.display(), "snapmatic: the title is writing a photo file; exporting it once finished");
    let job = path.clone();
    let spawned = std::thread::Builder::new().name("snapmatic-export".into()).spawn(move || {
        export(&job, &name);
        BUSY.lock().unwrap_or_else(|e| e.into_inner()).retain(|p| *p != job);
    });
    if let Err(e) = spawned {
        tracing::warn!(%e, "snapmatic: not saved; cannot start the export thread");
        BUSY.lock().unwrap_or_else(|e| e.into_inner()).retain(|p| *p != path);
    }
}

#[cfg(test)]
fn temp_folder(what: &str) -> PathBuf {
    let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let folder = std::env::temp_dir().join(format!("larp-snapmatic-{what}-{}-{unique}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

#[cfg(test)]
fn photo_file(jpeg: &[u8]) -> Vec<u8> {
    let mut data = b"ASAV\x02\0\0\0 header".to_vec();
    data.extend_from_slice(jpeg);
    data.extend_from_slice(&[0; 32]);
    data.extend_from_slice(b"JEND");
    data
}

#[test]
fn only_full_photo_files_are_photos() {
    assert!(is_photo("GA412_87346658"));
    assert!(is_photo("GA411_1"));
    assert!(!is_photo("GA812_87346658"));
    assert!(!is_photo("GA41_1"));
    assert!(!is_photo("GA412_"));
    assert!(!is_photo("settings"));
}

#[test]
fn the_jpeg_is_cut_out_of_a_finished_photo_file_only() {
    let jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3, 0xFF, 0xD9];
    assert_eq!(extract(&photo_file(&jpeg)), Some(&jpeg[..]));
    // Still being written: no `JEND` yet, or no end marker yet.
    let mut unfinished = photo_file(&jpeg);
    unfinished.truncate(unfinished.len() - 4);
    assert_eq!(extract(&unfinished), None);
    assert_eq!(extract(&photo_file(&jpeg[..8])), None);
    assert_eq!(extract(b"not a photo file JEND"), None);
}

#[test]
fn an_identical_photo_is_not_written_twice_and_a_new_one_is_not_overwritten() {
    let folder = temp_folder("dedup");
    let photo = [0xFF, 0xD8, 0xFF, 0xE0, 1, 0xFF, 0xD9];
    save_to(&folder, "GA412_1", &photo);
    save_to(&folder, "GA412_1", &photo);
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
    let other = [0xFF, 0xD8, 0xFF, 0xE0, 2, 0xFF, 0xD9];
    save_to(&folder, "GA412_1", &other);
    assert_eq!(std::fs::read(folder.join("GA412_1.jpg")).unwrap(), photo);
    assert_eq!(std::fs::read(folder.join("GA412_1_1.jpg")).unwrap(), other);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn the_export_switch_turns_the_export_off() {
    // SAFETY: the only test that reads LARP_SNAPMATIC_EXPORT, and no other
    // thread asks for it, so the cached answer is ours.
    unsafe { std::env::set_var("LARP_SNAPMATIC_EXPORT", "0") };
    assert!(!enabled());
}
