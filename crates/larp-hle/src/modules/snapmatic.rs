//! Snapmatic: a copy of each in-game phone photo in `Pictures\VODKA
//! Snapmatic`.
//!
//! The title does not keep a photo in a game save: it writes the file
//! `GA4xx_<id>` (and its thumbnail `GA8xx_<id>`) straight into persistent
//! local storage, in its own `ASAV` wrapper: a header, one JPEG, zeros, and
//! `JEND`. `files.rs` calls [`written`] when the title opens such a file
//! for writing and remembers the handle; once the title has closed that
//! handle (or renamed a file into place) a detached thread reads the file
//! once, with every share mode, cuts the JPEG out and writes it. The live
//! file is never polled: that could make the title's own opens fail with a
//! sharing violation. Only paths `files.rs` redirects to the host are seen.
//! `LARP_SNAPMATIC_EXPORT=0` turns the export off.

use std::ffi::OsString;
use std::io::Write as _;
use std::os::windows::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Photos being exported now, so a title opening one file twice is not
/// exported twice at once.
static BUSY: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// How long after opening a photo file the export goes ahead even if the
/// close was not seen.
const LATE: std::time::Duration = std::time::Duration::from_secs(5);

/// Write handles the title holds on photo files, as (handle, host path).
static OPEN: Mutex<Vec<(usize, PathBuf)>> = Mutex::new(Vec::new());

/// Exported by default; `LARP_SNAPMATIC_EXPORT=0` (or `off`, `false`, `no`)
/// turns it off.
fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| is_on(std::env::var_os("LARP_SNAPMATIC_EXPORT").as_deref()))
}

fn is_on(value: Option<&std::ffi::OsStr>) -> bool {
    larp_core::switch::word_in("LARP_SNAPMATIC_EXPORT", value, &["0", "off", "false", "no"]).is_none()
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

/// The columns of a `w`-wide, `h`-high gray image worth keeping: the game
/// pads a photo with a blurred copy of itself, so the photo's edge is a
/// full-height step in a column of otherwise smooth padding. Looks for the
/// strongest horizontal step in each half; a side is trimmed only if the
/// padding outside it is smooth and the step towards the picture is sharp.
/// Returns `first..end`, or `None` when nothing should be cut (no padding
/// found, or less than 30 % of the width would stay).
fn sharp_columns(gray: &[u8], w: usize, h: usize) -> Option<std::ops::Range<usize>> {
    if w < 16 || h == 0 || gray.len() < w * h {
        return None;
    }
    // energy[x]: mean |gray(x+1) - gray(x)| down the column.
    let energy: Vec<f64> = (0..w - 1)
        .map(|x| (0..h).map(|y| (i32::from(gray[y * w + x + 1]) - i32::from(gray[y * w + x])).unsigned_abs() as f64).sum::<f64>() / h as f64)
        .collect();
    let mean = |r: std::ops::Range<usize>| if r.is_empty() { 0.0 } else { energy[r.clone()].iter().sum::<f64>() / r.len() as f64 };
    let peak = |r: std::ops::Range<usize>| r.max_by(|&a, &b| energy[a].total_cmp(&energy[b]));
    let inside = mean(0..w - 1);
    // A step counts when it is sharp, stands well above the padding it
    // borders, and the padding is smooth next to the picture's average.
    let sharp = |step: usize, padding: std::ops::Range<usize>| {
        let outside = mean(padding.clone());
        padding.len() >= 8 && energy[step] >= 8.0 && energy[step] >= 10.0 * outside.max(0.5) && outside <= 0.25 * inside
    };
    let mut first = 0;
    let mut end = w;
    if let Some(l) = peak(0..w / 2).filter(|&l| sharp(l, 0..l)) {
        first = l + 1;
    }
    if let Some(r) = peak(w / 2..w - 1).filter(|&r| sharp(r, r + 1..w - 1)) {
        end = r + 1;
    }
    ((first, end) != (0, w) && (end - first) * 10 >= w * 3).then_some(first..end)
}

/// Re-encodes `jpeg` without its blurred side padding through WIC. `None`
/// when there is nothing to cut or anything fails: the caller then keeps
/// the original.
fn crop_padding(jpeg: &[u8]) -> Option<Vec<u8>> {
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::*;
    // SAFETY: COM on this export thread of ours, balanced below; every
    // buffer is sized from the sizes WIC reports.
    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let out = (|| -> windows::core::Result<Option<(Vec<u8>, usize, usize, usize)>> {
            let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let stream = factory.CreateStream()?;
            stream.InitializeFromMemory(jpeg)?;
            let decoder = factory.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)?;
            let frame = decoder.GetFrame(0)?;
            let bgr = factory.CreateFormatConverter()?;
            bgr.Initialize(&frame, &GUID_WICPixelFormat24bppBGR, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
            let (mut w, mut h) = (0, 0);
            bgr.GetSize(&mut w, &mut h)?;
            let (w, h) = (w as usize, h as usize);
            let stride = w * 3;
            let mut pixels = vec![0u8; stride * h];
            bgr.CopyPixels(std::ptr::null(), stride as u32, &mut pixels)?;
            let gray: Vec<u8> = pixels.chunks_exact(3).map(|p| ((u32::from(p[0]) * 29 + u32::from(p[1]) * 150 + u32::from(p[2]) * 77) >> 8) as u8).collect();
            let Some(keep) = sharp_columns(&gray, w, h) else {
                return Ok(None);
            };
            let (cw, first) = (keep.len(), keep.start);
            let cstride = cw * 3;
            let mut cropped = Vec::with_capacity(cstride * h);
            for row in pixels.chunks_exact(stride) {
                cropped.extend_from_slice(&row[first * 3..(first + cw) * 3]);
            }
            let memory = windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal(Default::default(), true)?;
            let encoder = factory.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())?;
            encoder.Initialize(&memory, WICBitmapEncoderNoCache)?;
            let (mut target, mut options) = (None, None);
            encoder.CreateNewFrame(&mut target, &mut options)?;
            let target = target.ok_or_else(windows::core::Error::empty)?;
            target.Initialize(options.as_ref())?;
            target.SetSize(cw as u32, h as u32)?;
            let mut format = GUID_WICPixelFormat24bppBGR;
            target.SetPixelFormat(&mut format)?;
            target.WritePixels(h as u32, cstride as u32, &cropped)?;
            target.Commit()?;
            encoder.Commit()?;
            let mut stat = Default::default();
            memory.Stat(&mut stat, STATFLAG_NONAME)?;
            let mut data = vec![0u8; stat.cbSize as usize];
            memory.Seek(0, STREAM_SEEK_SET, None)?;
            let mut read = 0;
            memory.Read(data.as_mut_ptr().cast(), data.len() as u32, Some(&mut read)).ok()?;
            data.truncate(read as usize);
            Ok(Some((data, first, cw, w)))
        })();
        if init {
            CoUninitialize();
        }
        match out {
            Ok(Some((data, first, kept, w))) => {
                tracing::info!(first, kept, width = w, "snapmatic: blurred side padding cropped (columns kept / original width)");
                Some(data)
            }
            Ok(None) => {
                tracing::info!("snapmatic: no blurred padding found; photo kept as the title wrote it");
                None
            }
            Err(e) => {
                tracing::warn!(%e, "snapmatic: crop failed; photo kept as the title wrote it");
                None
            }
        }
    }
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

/// Whether `<name>.jpg` or any `<name>_N.jpg` in `folder` is exactly `jpeg`.
fn already_saved(folder: &Path, name: &str, jpeg: &[u8]) -> bool {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return false;
    };
    entries.flatten().any(|e| {
        let file = e.file_name();
        let file = file.to_string_lossy();
        let same_name = file.strip_prefix(name).and_then(|r| r.strip_suffix(".jpg")).is_some_and(|mid| {
            mid.is_empty() || mid.strip_prefix('_').is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
        });
        same_name
            && e.metadata().is_ok_and(|m| m.len() == jpeg.len() as u64)
            && std::fs::read(e.path()).is_ok_and(|existing| existing == jpeg)
    })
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

/// Reads the closed photo file once, with every share mode so the title is
/// never blocked, and exports it. A file that is not finished is left.
fn export(path: &Path, name: &str) {
    use std::io::Read as _;
    use std::os::windows::fs::OpenOptionsExt as _;
    let mut data = Vec::new();
    let read = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0x7) // FILE_SHARE_READ | WRITE | DELETE
        .open(path)
        .and_then(|mut f| f.read_to_end(&mut data));
    if let Err(e) = read {
        tracing::warn!(name, %e, "snapmatic: not saved; cannot read the closed file");
        return;
    }
    let Some(jpeg) = extract(&data) else {
        tracing::info!(name, bytes = data.len(), "snapmatic: closed file is not a finished photo yet; left");
        return;
    };
    let Some(folder) = super::display::snapmatic_folder() else {
        tracing::warn!(name, "snapmatic: not saved; no pictures folder");
        return;
    };
    let cropped = crop_padding(jpeg);
    save_to(&folder, name, cropped.as_deref().unwrap_or(jpeg));
}

/// The photo name of `host_path` (NUL-terminated or not), when the export
/// is on and it is a photo file.
fn photo(host_path: &[u16]) -> Option<PathBuf> {
    let wide = host_path.strip_suffix(&[0]).unwrap_or(host_path);
    let path = PathBuf::from(OsString::from_wide(wide));
    path.file_name().and_then(|n| n.to_str()).is_some_and(is_photo).then_some(path).filter(|_| enabled())
}

/// Logs (info) every open of a `GA4xx`/`GA8xx` file by `api`, whatever the
/// access: which API the title writes photos with.
pub(super) fn seen(api: &str, path: &[u16], access: u32) {
    let wide = path.strip_suffix(&[0]).unwrap_or(path);
    let path = PathBuf::from(OsString::from_wide(wide));
    if path.file_name().and_then(|n| n.to_str()).is_some_and(|n| is_photo(n) || n.starts_with("GA8")) {
        tracing::info!(api, path = %path.display(), access = format_args!("{access:#x}"), "snapmatic: the title opens a photo file");
    }
}

/// The title opened `host_path` for writing and got `handle`.
pub(super) fn opened(handle: usize, host_path: &[u16]) {
    if let Some(path) = photo(host_path) {
        OPEN.lock().unwrap_or_else(|e| e.into_inner()).push((handle, path));
        // Safety net if the close is never seen: one export after a delay.
        let _ = std::thread::Builder::new().name("snapmatic-late".into()).spawn(move || {
            std::thread::sleep(LATE);
            let path = {
                let mut open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
                open.iter().position(|(h, _)| *h == handle).map(|i| open.swap_remove(i).1)
            };
            if let Some(path) = path {
                tracing::info!(path = %path.display(), "snapmatic: handle still open after the delay; exporting what is there");
                finished(path);
            }
        });
    }
}

/// The title closed `handle` (already closed on the host).
pub(super) fn closed(handle: usize) {
    let path = {
        let mut open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        let Some(i) = open.iter().position(|(h, _)| *h == handle) else {
            return;
        };
        open.swap_remove(i).1
    };
    tracing::info!(path = %path.display(), "snapmatic: the title closed the handle");
    finished(path);
}

/// A file was renamed to `host_path`: complete, if it is a photo file.
pub(super) fn renamed(host_path: &[u16]) {
    if let Some(path) = photo(host_path) {
        finished(path);
    }
}

/// Exports the photo file at `path` on a detached thread.
fn finished(path: PathBuf) {
    let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
        return;
    };
    {
        let mut busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
        if busy.contains(&path) {
            return;
        }
        busy.push(path.clone());
    }
    tracing::info!(path = %path.display(), "snapmatic: the title closed a photo file; exporting it");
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
fn a_photo_saved_under_a_suffix_is_not_saved_again() {
    let folder = temp_folder("suffix");
    let photo = [0xFF, 0xD8, 0xFF, 0xE0, 1, 0xFF, 0xD9];
    let other = [0xFF, 0xD8, 0xFF, 0xE0, 2, 0xFF, 0xD9];
    save_to(&folder, "GA412_1", &photo);
    save_to(&folder, "GA412_1", &other); // -> GA412_1_1.jpg
    save_to(&folder, "GA412_1", &other); // same as the suffixed one: kept
    save_to(&folder, "GA412_12", &photo); // another id, its own file
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 3);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn only_a_closed_photo_handle_starts_an_export() {
    // Not a tracked handle: nothing happens.
    closed(0xDEAD);
    assert!(BUSY.lock().unwrap().is_empty());
    let mut open = OPEN.lock().unwrap();
    assert!(open.is_empty());
    open.clear();
}

#[test]
fn the_export_switch_turns_the_export_off() {
    use std::ffi::OsStr;
    assert!(is_on(None));
    assert!(is_on(Some(OsStr::new(""))));
    assert!(!is_on(Some(OsStr::new("0"))));
    assert!(!is_on(Some(OsStr::new("Off"))));
}

#[test]
fn blurred_side_padding_is_cut_at_the_two_sharp_edges() {
    // 100x20: smooth padding (0..30, 70..100), a sharp textured picture between.
    let (w, h) = (100, 20);
    let mut gray = vec![0u8; w * h];
    for y in 0..h {
        for x in 0..w {
            gray[y * w + x] = if (30..70).contains(&x) { 150 + (x % 4) as u8 * 5 + (y % 3) as u8 * 3 } else { (x / 10) as u8 + 100 };
        }
    }
    assert_eq!(sharp_columns(&gray, w, h), Some(30..70));
    // No padding: a picture all the way across is kept whole.
    let flat: Vec<u8> = (0..w * h).map(|i| if (i % w + i / w) % 2 == 0 { 220 } else { 40 }).collect();
    assert_eq!(sharp_columns(&flat, w, h), None);
    // Smooth everywhere: nothing to find.
    assert_eq!(sharp_columns(&vec![128; w * h], w, h), None);
    // A sliver (under 30 % of the width) is doubtful: kept whole.
    let mut narrow = vec![100u8; w * h];
    for y in 0..h {
        for x in 40..60 {
            narrow[y * w + x] = 150 + (x % 4) as u8 * 5 + (y % 3) as u8 * 3;
        }
    }
    assert_eq!(sharp_columns(&narrow, w, h), None);
}
