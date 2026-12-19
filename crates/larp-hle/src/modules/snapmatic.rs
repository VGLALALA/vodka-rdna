//! Snapmatic: a copy of each in-game phone photo in `Pictures\VODKA
//! Snapmatic`.
//!
//! The title does not keep a photo in a game save: it writes the file
//! `GA4xx_<id>` (and its thumbnail `GA8xx_<id>`) straight into persistent
//! local storage, in its own `ASAV` wrapper: a header, one JPEG, zeros, and
//! `JEND`. `files.rs` calls [`opened`] when the title opens such a file for
//! writing, and [`closing`] then [`finished`] when it closes that handle
//! ([`renamed`] when it renames a file into place). A detached thread then
//! reads the file once, cuts the JPEG out, crops it and saves it.
//!
//! Accepted race: the read shares everything, but while it lasts a title
//! open of that file that does not itself share reading fails. The window
//! is one short read of a file the title has just closed, or, for the
//! [`LATE`] export, of a file the title may still hold.
//!
//! `LARP_SNAPMATIC_EXPORT=0` turns the export off, `LARP_SNAPMATIC_CROP=0`
//! only the crop: the JPEG is then saved exactly as the title wrote it.

use std::ffi::OsString;
use std::io::Write as _;
use std::os::windows::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread::JoinHandle;

/// How long after opening a photo file the export goes ahead even if the
/// close was not seen.
const LATE: std::time::Duration = std::time::Duration::from_secs(5);

/// A write handle the title holds on a photo file. Windows reuses handle
/// values, so `id` tells one open from the next.
struct Open {
    id: u64,
    handle: usize,
    path: PathBuf,
}

static OPEN: Mutex<Vec<Open>> = Mutex::new(Vec::new());

/// `OPEN`'s length, so that the title's other `CloseHandle`s take no lock.
static TRACKED: AtomicUsize = AtomicUsize::new(0);

/// Exported by default; `LARP_SNAPMATIC_EXPORT=0` (or `off`, `false`, `no`)
/// turns it off.
pub(super) fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        let name = "LARP_SNAPMATIC_EXPORT";
        is_on(name, std::env::var_os(name).as_deref())
    })
}

/// Cropped by default; `LARP_SNAPMATIC_CROP=0` turns it off. Read once per
/// exported photo, on the export thread.
fn crop_enabled() -> bool {
    let name = "LARP_SNAPMATIC_CROP";
    is_on(name, std::env::var_os(name).as_deref())
}

fn is_on(name: &str, value: Option<&std::ffi::OsStr>) -> bool {
    larp_core::switch::word_in(name, value, &["0", "off", "false", "no"]).is_none()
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

/// The columns of a `w`-wide, `h`-high gray image worth keeping. The title
/// centres the picture on a blurred copy of itself, so its two sides are
/// full-height steps, equally far from the image's, that stand out from the
/// smooth padding beyond them. Takes the outermost such pair; `None` when
/// there is none that keeps at least 30 % of the width.
fn sharp_columns(gray: &[u8], w: usize, h: usize) -> Option<std::ops::Range<usize>> {
    if w < 32 || h == 0 || gray.len() < w * h {
        return None;
    }
    // energy[x]: mean |gray(x+1) - gray(x)| down the column.
    let energy: Vec<f64> = (0..w - 1)
        .map(|x| {
            let step = |y: usize| gray[y * w + x].abs_diff(gray[y * w + x + 1]);
            (0..h).map(|y| f64::from(step(y))).sum::<f64>() / h as f64
        })
        .collect();
    let mean = |columns: &[f64]| columns.iter().sum::<f64>() / columns.len() as f64;
    // The weaker of the two steps that bound padding `pad` columns wide.
    let pair = |pad: usize| energy[pad - 1].min(energy[w - pad - 1]);
    let sharp = |step: f64, padding: &[f64]| step >= 4.0 && step >= 10.0 * mean(padding);
    let widest = w * 35 / 100;
    let mut pad = (8..=widest).find(|&pad| {
        sharp(energy[pad - 1], &energy[..pad - 1])
            && sharp(energy[w - pad - 1], &energy[w - pad..])
    })?;
    // JPEG blurs the step over its neighbours: go on to its top.
    while pad < widest && pair(pad + 1) > pair(pad) {
        pad += 1;
    }
    Some(pad..w - pad)
}

/// Re-encodes `jpeg` without its blurred side padding through WIC: a second
/// lossy pass, at [`QUALITY`]. `None` when there is nothing to cut or
/// anything fails: the caller then keeps the original.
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
            Ok(Some((encode_jpeg(&factory, &cropped, cw, h)?, first, cw, w)))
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

/// WIC's `ImageQuality` for the cropped JPEG (its default is 0.9).
const QUALITY: f32 = 0.95;

/// Encodes `w`x`h` packed BGR `pixels` as a JPEG.
///
/// # Safety
/// COM must be initialised on this thread.
unsafe fn encode_jpeg(
    factory: &windows::Win32::Graphics::Imaging::IWICImagingFactory,
    pixels: &[u8],
    w: usize,
    h: usize,
) -> windows::core::Result<Vec<u8>> {
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::StructuredStorage::{CreateStreamOnHGlobal, PROPBAG2};
    use windows::Win32::System::Com::{STATFLAG_NONAME, STREAM_SEEK_SET};
    // SAFETY: the caller initialised COM; `data` is sized from the stream.
    unsafe {
        let memory = CreateStreamOnHGlobal(Default::default(), true)?;
        let encoder = factory.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())?;
        encoder.Initialize(&memory, WICBitmapEncoderNoCache)?;
        let (mut target, mut options) = (None, None);
        encoder.CreateNewFrame(&mut target, &mut options)?;
        let target = target.ok_or_else(windows::core::Error::empty)?;
        let options = options.ok_or_else(windows::core::Error::empty)?;
        let quality = PROPBAG2 {
            pstrName: windows::core::PWSTR(windows::core::w!("ImageQuality").as_ptr().cast_mut()),
            ..Default::default()
        };
        options.Write(1, &quality, &QUALITY.into())?;
        target.Initialize(&options)?;
        target.SetSize(w as u32, h as u32)?;
        let mut format = GUID_WICPixelFormat24bppBGR;
        target.SetPixelFormat(&mut format)?;
        target.WritePixels(h as u32, w as u32 * 3, pixels)?;
        target.Commit()?;
        encoder.Commit()?;
        let mut stat = Default::default();
        memory.Stat(&mut stat, STATFLAG_NONAME)?;
        let mut data = vec![0u8; stat.cbSize as usize];
        memory.Seek(0, STREAM_SEEK_SET, None)?;
        let mut read = 0;
        memory.Read(data.as_mut_ptr().cast(), data.len() as u32, Some(&mut read)).ok()?;
        data.truncate(read as usize);
        Ok(data)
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

/// Reads the photo file at `path` once and saves its JPEG to `folder`. A
/// file that is not finished is left.
fn export(path: &Path, name: &str, folder: impl FnOnce() -> Option<PathBuf>) {
    use std::io::Read as _;
    use std::os::windows::fs::OpenOptionsExt as _;
    // One export at a time: a photo closed twice in a row must find its
    // first copy already saved. Both are read, as the last write counts.
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut data = Vec::new();
    let read = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0x7) // FILE_SHARE_READ | WRITE | DELETE
        .open(path)
        .and_then(|mut f| f.read_to_end(&mut data));
    if let Err(e) = read {
        tracing::warn!(name, %e, "snapmatic: not saved; cannot read the photo file");
        return;
    }
    let Some(jpeg) = extract(&data) else {
        tracing::info!(name, bytes = data.len(), "snapmatic: not a finished photo file yet; left");
        return;
    };
    let Some(folder) = folder() else {
        tracing::warn!(name, "snapmatic: not saved; no pictures folder");
        return;
    };
    let cropped = if crop_enabled() { crop_padding(jpeg) } else { None };
    save_to(&folder, name, cropped.as_deref().unwrap_or(jpeg));
}

/// `path` (NUL-terminated or not) when the export is on and it is a photo
/// file. Every path the title opens for writing comes here, so nothing is
/// allocated before both are known.
fn photo(path: &[u16]) -> Option<PathBuf> {
    if !enabled() {
        return None;
    }
    let path = path.strip_suffix(&[0]).unwrap_or(path);
    let slash = |&c: &u16| c == u16::from(b'\\') || c == u16::from(b'/');
    let name = &path[path.iter().rposition(slash).map_or(0, |i| i + 1)..];
    if !name.starts_with(&b"GA4".map(u16::from)) {
        return None;
    }
    is_photo(&String::from_utf16(name).ok()?).then(|| PathBuf::from(OsString::from_wide(path)))
}

/// The title opened `path` for writing and got `handle`.
pub(super) fn opened(handle: usize, path: &[u16]) {
    let Some(path) = photo(path) else {
        return;
    };
    // SAFETY: plain thread-local accessors. The title may still ask whether
    // its open found an existing file (`ERROR_ALREADY_EXISTS`).
    let last_error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
    tracing::debug!(path = %path.display(), "snapmatic: the title opens a photo file for writing");
    let (id, replaced) = track(handle, path.clone());
    // Its close was missed, so nothing else will export it, unless the title
    // is now writing that same file again.
    if let Some(old) = replaced.filter(|old| *old != path) {
        finished(old);
    }
    // Safety net if the close is never seen: one export after a delay.
    let late = std::thread::Builder::new().name("snapmatic-late".into()).spawn(move || {
        std::thread::sleep(LATE);
        late(id);
    });
    if let Err(e) = late {
        tracing::warn!(%e, "snapmatic: no late export; cannot start its thread");
    }
    // SAFETY: as above.
    unsafe { windows_sys::Win32::Foundation::SetLastError(last_error) };
}

/// Adds an open to `OPEN` and returns its id, with the path of an entry
/// still there for the same handle value: that handle has been closed.
fn track(handle: usize, path: PathBuf) -> (u64, Option<PathBuf>) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let replaced = untrack(|o| o.handle == handle);
    OPEN.lock().unwrap_or_else(|e| e.into_inner()).push(Open { id, handle, path });
    TRACKED.fetch_add(1, Ordering::Release);
    (id, replaced)
}

/// Takes the matching entry out of `OPEN`.
fn untrack(which: impl Fn(&Open) -> bool) -> Option<PathBuf> {
    let mut open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
    let i = open.iter().position(which)?;
    TRACKED.fetch_sub(1, Ordering::Release);
    Some(open.swap_remove(i).path)
}

/// The title is about to close `handle`: the photo file to hand to
/// [`finished`] once it is closed, if it is one.
pub(super) fn closing(handle: usize) -> Option<PathBuf> {
    // Nothing is ever tracked with the export off.
    if TRACKED.load(Ordering::Acquire) == 0 {
        return None;
    }
    untrack(|o| o.handle == handle)
}

/// Exports the open `id` if its close has not been seen.
fn late(id: u64) -> Option<JoinHandle<()>> {
    let path = untrack(|o| o.id == id)?;
    tracing::info!(path = %path.display(), "snapmatic: close not seen; exporting what is there");
    finished(path)
}

/// A file was renamed to `path`: complete, if it is a photo file.
pub(super) fn renamed(path: &[u16]) -> Option<JoinHandle<()>> {
    finished(photo(path)?)
}

/// Exports the photo file at `path` on a detached thread.
pub(super) fn finished(path: PathBuf) -> Option<JoinHandle<()>> {
    let name = path.file_name()?.to_str()?.to_owned();
    tracing::info!(path = %path.display(), "snapmatic: the title closed a photo file; exporting it");
    std::thread::Builder::new()
        .name("snapmatic-export".into())
        .spawn(move || export(&path, &name, super::display::snapmatic_folder))
        .inspect_err(|e| tracing::warn!(%e, "snapmatic: not saved; cannot start the export thread"))
        .ok()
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

// The tests below share `OPEN` with each other: each uses its own handle
// values, and files that do not exist, so that no export saves anything.

#[cfg(test)]
fn wide(path: &str) -> Vec<u16> {
    path.encode_utf16().chain([0]).collect()
}

#[test]
fn an_open_photo_file_is_handed_over_once_when_closed() {
    opened(0xA001, &wide(r"Z:\none\GA412_1"));
    opened(0xA002, &wide(r"Z:\none\GA812_1"));
    opened(0xA003, &wide(r"Z:\none\settings"));
    assert_eq!(closing(0xA001), Some(PathBuf::from(r"Z:\none\GA412_1")));
    assert_eq!(closing(0xA001), None);
    assert_eq!(closing(0xA002), None);
    assert_eq!(closing(0xA003), None);
}

#[test]
fn a_late_export_takes_only_its_own_open() {
    let (a, b) = (PathBuf::from(r"Z:\none\GA412_2"), PathBuf::from(r"Z:\none\GA412_3"));
    // Closed, then the handle value is reused: the first open's late export
    // must leave the second open to its own close.
    let (first, _) = track(0xB001, a.clone());
    assert_eq!(closing(0xB001), Some(a));
    let (second, replaced) = track(0xB001, b.clone());
    assert_eq!(replaced, None);
    assert!(late(first).is_none());
    assert_eq!(closing(0xB001), Some(b.clone()));
    assert!(late(second).is_none());
    // Never closed: the late export takes it, and a later close finds nothing.
    let (third, _) = track(0xB001, b);
    late(third).expect("exported late").join().unwrap();
    assert_eq!(closing(0xB001), None);
}

#[test]
fn a_reused_handle_value_replaces_the_open_whose_close_was_missed() {
    let (a, b) = (PathBuf::from(r"Z:\none\GA412_4"), PathBuf::from(r"Z:\none\GA412_5"));
    let (first, _) = track(0xC001, a.clone());
    let (_, replaced) = track(0xC001, b.clone());
    assert_eq!(replaced, Some(a));
    assert!(late(first).is_none());
    assert_eq!(closing(0xC001), Some(b));
    assert_eq!(closing(0xC001), None);
}

#[test]
fn only_a_file_renamed_to_a_photo_name_is_exported() {
    renamed(&wide(r"Z:\none\GA412_6")).expect("exported").join().unwrap();
    assert!(renamed(&wide("GA412_6")).is_some());
    assert!(renamed(&wide(r"Z:\none\GA812_6")).is_none());
    assert!(renamed(&wide(r"Z:\GA412_6\other")).is_none());
}

#[test]
fn a_photo_closed_twice_in_a_row_is_saved_once() {
    let folder = temp_folder("twice");
    let pictures = folder.join("pictures");
    std::fs::create_dir(&pictures).unwrap();
    let source = folder.join("GA412_7");
    // Not a real JPEG: the crop fails and the bytes are saved as they are.
    let jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 1, 0xFF, 0xD9];
    std::fs::write(&source, photo_file(&jpeg)).unwrap();
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| export(&source, "GA412_7", || Some(pictures.clone())));
        }
    });
    assert_eq!(std::fs::read_dir(&pictures).unwrap().count(), 1);
    assert_eq!(std::fs::read(pictures.join("GA412_7.jpg")).unwrap(), jpeg);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn the_switches_turn_the_export_and_the_crop_off() {
    use std::ffi::OsStr;
    for name in ["LARP_SNAPMATIC_EXPORT", "LARP_SNAPMATIC_CROP"] {
        assert!(is_on(name, None));
        assert!(is_on(name, Some(OsStr::new(""))));
        assert!(!is_on(name, Some(OsStr::new("0"))));
        assert!(!is_on(name, Some(OsStr::new("Off"))));
    }
}

#[test]
fn a_real_jpeg_is_cropped_the_same_way_every_time() {
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::*;
    let (w, h) = (320, 64);
    let mut pixels = Vec::new();
    for y in 0..h {
        for x in 0..w {
            let v = if (80..240).contains(&x) { 180 + (x / 4 % 2 + y / 4 % 2) as u8 * 20 } else { 90 };
            pixels.extend_from_slice(&[v; 3]);
        }
    }
    // SAFETY: COM on this test's own thread.
    let jpeg = unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).unwrap();
        encode_jpeg(&factory, &pixels, w, h).unwrap()
    };
    let cropped = crop_padding(&jpeg).expect("padding found");
    assert_eq!(crop_padding(&jpeg).as_ref(), Some(&cropped));
    // The frame header: FF C0, length (2), precision (1), height, width.
    let at = cropped.windows(2).position(|b| b == [0xFF, 0xC0]).unwrap();
    assert_eq!(cropped[at + 5..at + 9], [0, 64, 0, 160]);
    // Quality 0.95 was applied: the first quantiser step is 16 at quality
    // 50, 3 at the encoder's default 90 and 2 at 95.
    let table = cropped.windows(2).position(|b| b == [0xFF, 0xDB]).unwrap();
    assert_eq!(cropped[table + 5], 2);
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
    // A stronger edge inside the picture is not its side.
    for y in 0..h {
        gray[y * w + 60] = 255;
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
