//! File operations: group rename, capture time shift, lossless rotate, trash.

use crate::exif_edit::{self, Container, Patch, Tiff};
use chrono::NaiveDateTime;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

// ---------------------------------------------------------------------------
// Rename
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub enum ExtCase {
    #[default]
    Keep,
    Lower,
    Upper,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RenameSpec {
    pub template: String,
    pub start: u32,
    pub digits: usize,
    pub ext_case: ExtCase,
}

impl Default for RenameSpec {
    fn default() -> Self {
        Self {
            template: "{date}_{n}".into(),
            start: 1,
            digits: 3,
            ext_case: ExtCase::Lower,
        }
    }
}

pub struct RenameInput {
    pub path: PathBuf,
    pub taken: Option<NaiveDateTime>,
    pub modified: Option<SystemTime>,
    pub camera: Option<String>,
}

pub const TOKENS: &[(&str, &str)] = &[
    ("{n}", "Number"),
    ("{name}", "Name"),
    ("{date}", "Date"),
    ("{time}", "Time"),
    ("{camera}", "Camera"),
    ("{folder}", "Folder"),
];

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '-',
            c if c.is_control() => '-',
            c => c,
        })
        .collect::<String>()
        .trim()
        .trim_matches('.')
        .to_string()
}

fn slug(s: &str) -> String {
    sanitize(s).split_whitespace().collect::<Vec<_>>().join("-")
}

/// Renders the new file name (with extension) for one file.
pub fn render_name(spec: &RenameSpec, index: usize, input: &RenameInput) -> Result<String, String> {
    let stem = input
        .path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = input
        .path
        .extension()
        .map(|e| e.to_string_lossy().to_string())
        .unwrap_or_default();
    let folder = input
        .path
        .parent()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let date = input.taken.or_else(|| {
        input
            .modified
            .map(|m| chrono::DateTime::<chrono::Local>::from(m).naive_local())
    });

    let mut out = String::new();
    let t = &spec.template;
    let mut i = 0;
    while i < t.len() {
        let rest = &t[i..];
        if rest.starts_with('{') {
            if let Some(end) = rest.find('}') {
                let token = &rest[1..end];
                let (name, arg) = match token.split_once(':') {
                    Some((n, a)) => (n, Some(a)),
                    None => (token, None),
                };
                let value = match name {
                    "n" => {
                        let digits = arg.and_then(|a| a.parse().ok()).unwrap_or(spec.digits);
                        format!("{:0width$}", spec.start as usize + index, width = digits.min(12))
                    }
                    "name" => stem.clone(),
                    "date" => {
                        let fmt = arg.unwrap_or("%Y-%m-%d");
                        date.map(|d| d.format(fmt).to_string()).unwrap_or_default()
                    }
                    "time" => date.map(|d| d.format("%H%M%S").to_string()).unwrap_or_default(),
                    "camera" => input.camera.as_deref().map(slug).unwrap_or_default(),
                    "folder" => folder.clone(),
                    other => return Err(format!("Unknown token {{{other}}}")),
                };
                out.push_str(&value);
                i += end + 1;
                continue;
            }
        }
        let c = rest.chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }

    let new_stem = sanitize(&out);
    if new_stem.is_empty() {
        return Err("Empty name".into());
    }
    let ext = match spec.ext_case {
        ExtCase::Keep => ext,
        ExtCase::Lower => ext.to_lowercase(),
        ExtCase::Upper => ext.to_uppercase(),
    };
    Ok(if ext.is_empty() {
        new_stem
    } else {
        format!("{new_stem}.{ext}")
    })
}

pub struct RenamePreview {
    /// (old name, new name or error) per input.
    pub rows: Vec<(String, Result<String, String>)>,
    pub problems: usize,
    pub moves: Vec<(PathBuf, PathBuf)>,
}

pub fn plan_rename(spec: &RenameSpec, inputs: &[RenameInput]) -> RenamePreview {
    let mut rows = Vec::with_capacity(inputs.len());
    let sources: HashSet<String> = inputs
        .iter()
        .map(|i| i.path.to_string_lossy().to_lowercase())
        .collect();
    let mut dir_listing: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut moves = Vec::new();
    let mut problems = 0;

    for (idx, input) in inputs.iter().enumerate() {
        let old = input
            .path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let dir = input.path.parent().map(Path::to_path_buf).unwrap_or_default();
        let result = render_name(spec, idx, input).and_then(|new| {
            let target = dir.join(&new);
            let key = target.to_string_lossy().to_lowercase();
            if !seen.insert(key.clone()) {
                return Err(format!("{new} is used twice"));
            }
            let listing = dir_listing.entry(dir.clone()).or_insert_with(|| {
                fs::read_dir(&dir)
                    .map(|rd| {
                        rd.flatten()
                            .map(|e| e.path().to_string_lossy().to_lowercase())
                            .collect()
                    })
                    .unwrap_or_default()
            });
            if listing.contains(&key) && !sources.contains(&key) {
                return Err(format!("{new} already exists"));
            }
            Ok(new)
        });
        match &result {
            Ok(new) if *new != old => moves.push((input.path.clone(), dir.join(new))),
            Ok(_) => {}
            Err(_) => problems += 1,
        }
        rows.push((old, result));
    }
    RenamePreview {
        rows,
        problems,
        moves,
    }
}

fn sidecar_moves(moves: &[(PathBuf, PathBuf)]) -> Vec<(PathBuf, PathBuf)> {
    let mut out = Vec::new();
    for (from, to) in moves {
        for ext in ["xmp", "XMP"] {
            let sc = from.with_extension(ext);
            if sc.is_file() {
                let target = to.with_extension(ext);
                if !target.exists() || target.to_string_lossy().eq_ignore_ascii_case(&sc.to_string_lossy()) {
                    out.push((sc, target));
                }
                break;
            }
        }
    }
    out
}

/// Renames via temporary names so swaps and case-only changes never collide.
/// Moves matching `.xmp` sidecars along. Returns every move performed (for undo).
pub fn execute_moves(moves: &[(PathBuf, PathBuf)], with_sidecars: bool) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let mut all = moves.to_vec();
    if with_sidecars {
        all.extend(sidecar_moves(moves));
    }
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let temps: Vec<PathBuf> = all
        .iter()
        .enumerate()
        .map(|(i, (from, _))| {
            from.parent()
                .unwrap_or(Path::new("."))
                .join(format!(".tower-{stamp}-{i}.tmp"))
        })
        .collect();

    for (i, (from, _)) in all.iter().enumerate() {
        if let Err(e) = fs::rename(from, &temps[i]) {
            for j in (0..i).rev() {
                let _ = fs::rename(&temps[j], &all[j].0);
            }
            return Err(format!("Could not rename {}: {e}", from.display()));
        }
    }
    for (i, (_, to)) in all.iter().enumerate() {
        if let Err(e) = fs::rename(&temps[i], to) {
            for j in (0..i).rev() {
                let _ = fs::rename(&all[j].1, &all[j].0);
            }
            for j in i..all.len() {
                let _ = fs::rename(&temps[j], &all[j].0);
            }
            return Err(format!("Could not rename to {}: {e}", to.display()));
        }
    }
    Ok(all)
}

// ---------------------------------------------------------------------------
// In-place writes
// ---------------------------------------------------------------------------

fn write_patches(path: &Path, base: usize, patches: &[Patch]) -> Result<(), String> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    for p in patches {
        f.seek(SeekFrom::Start((base + p.pos) as u64))
            .map_err(|e| e.to_string())?;
        f.write_all(&p.bytes).map_err(|e| e.to_string())?;
    }
    f.sync_all().map_err(|e| e.to_string())
}

/// Replaces a file's content via a temp file in the same folder, keeping permissions.
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.tower-tmp"));
    fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    if let Ok(meta) = fs::metadata(path) {
        let _ = fs::set_permissions(&tmp, meta.permissions());
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}

/// Reads the EXIF location of a file. For RAF only the JPEG preview region is read.
fn read_for_exif(path: &Path) -> Result<Vec<u8>, String> {
    fs::read(path).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Time shift
// ---------------------------------------------------------------------------

/// Shifts EXIF capture dates in place. Ok(false) when the file has no EXIF date.
pub fn shift_time(path: &Path, secs: i64) -> Result<bool, String> {
    let data = read_for_exif(path)?;
    let Some(range) = exif_edit::exif_range(&data) else {
        return Ok(false);
    };
    let Some(tiff) = Tiff::new(&data[range.clone()]) else {
        return Ok(false);
    };
    let patches = exif_edit::date_shift_patches(&tiff, secs);
    if patches.is_empty() {
        return Ok(false);
    }
    write_patches(path, range.start, &patches)?;
    Ok(true)
}

#[cfg(test)]
pub fn read_taken(path: &Path) -> Option<NaiveDateTime> {
    let data = read_for_exif(path).ok()?;
    let r = exif_edit::exif_range(&data)?;
    Tiff::new(&data[r])?.date_taken()
}

// ---------------------------------------------------------------------------
// Rotate
// ---------------------------------------------------------------------------

/// Rotates a quarter turn. JPEG, TIFF and RAW change only the EXIF orientation (lossless);
/// PNG, WebP and BMP are re-encoded losslessly.
pub fn rotate(path: &Path, clockwise: bool) -> Result<(), String> {
    let data = fs::read(path).map_err(|e| e.to_string())?;
    let container = exif_edit::container_of(&data);

    if matches!(container, Container::Jpeg | Container::Tiff | Container::Raf) {
        if let Some(range) = exif_edit::exif_range(&data) {
            if let Some(tiff) = Tiff::new(&data[range.clone()]) {
                if let Some(o) = tiff.orientation() {
                    let new = exif_edit::rotate_orientation(o, clockwise);
                    let patches = exif_edit::orientation_patch(&tiff, new)
                        .ok_or("Unsupported orientation tag")?;
                    return write_patches(path, range.start, &patches);
                }
                let new = exif_edit::rotate_orientation(1, clockwise);
                return match container {
                    Container::Jpeg => {
                        let block = exif_edit::with_orientation_entry(&tiff, new)
                            .ok_or("Could not add orientation")?;
                        let out = exif_edit::jpeg_with_exif(&data, &block)
                            .ok_or("EXIF block too large")?;
                        atomic_write(path, &out)
                    }
                    Container::Tiff => {
                        let out = exif_edit::with_orientation_entry(&tiff, new)
                            .ok_or("Could not add orientation")?;
                        atomic_write(path, &out)
                    }
                    _ => Err("This file has no orientation tag to change".into()),
                };
            }
        }
        if container == Container::Jpeg {
            let new = exif_edit::rotate_orientation(1, clockwise);
            let out = exif_edit::jpeg_with_exif(&data, &exif_edit::minimal_tiff_with_orientation(new))
                .ok_or("Could not write EXIF")?;
            return atomic_write(path, &out);
        }
        return Err("No EXIF data to rotate".into());
    }

    let format = image::ImageFormat::from_path(path).map_err(|e| e.to_string())?;
    if !matches!(
        format,
        image::ImageFormat::Png | image::ImageFormat::WebP | image::ImageFormat::Bmp
    ) {
        return Err(format!("Rotating {format:?} files is not supported"));
    }
    if format == image::ImageFormat::WebP && is_lossy_webp(&data) {
        return Err("Lossy WebP can't be rotated without quality loss".into());
    }
    let img = crate::loader::decode(&data)?;
    let img = if clockwise { img.rotate90() } else { img.rotate270() };
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, format).map_err(|e| e.to_string())?;
    atomic_write(path, &out.into_inner())
}

fn is_lossy_webp(data: &[u8]) -> bool {
    data.len() > 16 && &data[12..16] == b"VP8 "
}

// ---------------------------------------------------------------------------
// Trash
// ---------------------------------------------------------------------------

/// Moves a file to the system trash. Returns where it ended up when the OS reports it.
#[cfg(target_os = "macos")]
pub fn trash(path: &Path) -> Result<Option<PathBuf>, String> {
    use objc2::rc::Retained;
    use objc2_foundation::{NSFileManager, NSString, NSURL};
    let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
    let fm = NSFileManager::defaultManager();
    let mut out: Option<Retained<NSURL>> = None;
    fm.trashItemAtURL_resultingItemURL_error(&url, Some(&mut out))
        .map_err(|e| e.localizedDescription().to_string())?;
    Ok(out.and_then(|u| u.path()).map(|p| PathBuf::from(p.to_string())))
}

#[cfg(not(target_os = "macos"))]
pub fn trash(path: &Path) -> Result<Option<PathBuf>, String> {
    trash::delete(path).map_err(|e| e.to_string())?;
    Ok(None)
}

/// Puts a trashed file back where it was.
pub fn restore(trashed: Option<&Path>, original: &Path) -> Result<(), String> {
    if original.exists() {
        return Err(format!("{} already exists", original.display()));
    }
    if let Some(t) = trashed {
        return fs::rename(t, original).map_err(|e| e.to_string());
    }
    restore_from_os_trash(original)
}

#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android"))))]
fn restore_from_os_trash(original: &Path) -> Result<(), String> {
    let items = trash::os_limited::list().map_err(|e| e.to_string())?;
    let item = items
        .into_iter()
        .filter(|i| i.original_path() == original)
        .max_by_key(|i| i.time_deleted)
        .ok_or("Not found in trash")?;
    trash::os_limited::restore_all([item]).map_err(|e| e.to_string())
}

#[cfg(target_os = "macos")]
fn restore_from_os_trash(_original: &Path) -> Result<(), String> {
    Err("Restore it from the Trash in Finder".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exif_edit::tests::{sample_tiff, tiny_jpeg};

    fn input(path: &Path) -> RenameInput {
        RenameInput {
            path: path.to_path_buf(),
            taken: NaiveDateTime::parse_from_str("2026-11-27 14:05:09", "%Y-%m-%d %H:%M:%S").ok(),
            modified: None,
            camera: Some("FUJIFILM X-T5".into()),
        }
    }

    #[test]
    fn renders_tokens() {
        let spec = RenameSpec {
            template: "{folder}_{date}_{time}_{camera}_{n}_{name}".into(),
            start: 7,
            digits: 3,
            ext_case: ExtCase::Lower,
        };
        let name = render_name(&spec, 2, &input(Path::new("/shoots/studio/DSCF0001.RAF"))).unwrap();
        assert_eq!(name, "studio_2026-11-27_140509_FUJIFILM-X-T5_009_DSCF0001.raf");
        let spec = RenameSpec {
            template: "{date:%y%m%d}-{n:2}".into(),
            ..Default::default()
        };
        assert_eq!(render_name(&spec, 0, &input(Path::new("/a/b.JPG"))).unwrap(), "261127-01.jpg");
        let spec = RenameSpec {
            template: "a/b:{bogus}".into(),
            ..Default::default()
        };
        assert!(render_name(&spec, 0, &input(Path::new("/a/b.jpg"))).is_err());
    }

    #[test]
    fn rename_swaps_and_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.jpg");
        let b = dir.path().join("b.jpg");
        fs::write(&a, b"A").unwrap();
        fs::write(&b, b"B").unwrap();
        fs::write(dir.path().join("a.xmp"), b"XA").unwrap();
        fs::write(dir.path().join("other.jpg"), b"O").unwrap();

        // b,a -> {n}: swap via temp names
        let spec = RenameSpec {
            template: "{name}x".into(),
            ..Default::default()
        };
        let plan = plan_rename(&spec, &[input(&a), input(&b)]);
        assert_eq!(plan.problems, 0);
        let done = execute_moves(&plan.moves, true).unwrap();
        assert_eq!(done.len(), 3);
        assert_eq!(fs::read(dir.path().join("ax.jpg")).unwrap(), b"A");
        assert_eq!(fs::read(dir.path().join("ax.xmp")).unwrap(), b"XA");

        // Undo
        let back: Vec<_> = done.iter().map(|(f, t)| (t.clone(), f.clone())).collect();
        execute_moves(&back, false).unwrap();
        assert_eq!(fs::read(&a).unwrap(), b"A");
        assert_eq!(fs::read(dir.path().join("a.xmp")).unwrap(), b"XA");

        // Swap names
        let spec = RenameSpec {
            template: "{n}".into(),
            start: 1,
            digits: 1,
            ext_case: ExtCase::Keep,
        };
        let (one, two) = (dir.path().join("1.jpg"), dir.path().join("2.jpg"));
        execute_moves(&[(a.clone(), two.clone()), (b.clone(), one.clone())], false).unwrap();
        let plan = plan_rename(&spec, &[input(&two), input(&one)]);
        assert_eq!(plan.problems, 0);
        execute_moves(&plan.moves, false).unwrap();
        assert_eq!(fs::read(&one).unwrap(), b"A");
        assert_eq!(fs::read(&two).unwrap(), b"B");

        // Conflict with a file outside the batch
        let spec = RenameSpec {
            template: "other".into(),
            ext_case: ExtCase::Keep,
            ..Default::default()
        };
        let plan = plan_rename(&spec, &[input(&one)]);
        assert_eq!(plan.problems, 1);
        // Duplicate within the batch
        let plan = plan_rename(&spec, &[input(&one), input(&two)]);
        assert!(plan.problems >= 1);
    }

    #[test]
    fn rotate_and_shift_jpeg_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.jpg");
        let jpeg = exif_edit::jpeg_with_exif(&tiny_jpeg(), &sample_tiff(true)).unwrap();
        fs::write(&p, &jpeg).unwrap();
        let len = jpeg.len();

        rotate(&p, true).unwrap();
        let data = fs::read(&p).unwrap();
        assert_eq!(data.len(), len);
        let r = exif_edit::exif_range(&data).unwrap();
        assert_eq!(Tiff::new(&data[r]).unwrap().orientation(), Some(6));
        rotate(&p, false).unwrap();
        rotate(&p, false).unwrap();
        let data = fs::read(&p).unwrap();
        let r = exif_edit::exif_range(&data).unwrap();
        assert_eq!(Tiff::new(&data[r]).unwrap().orientation(), Some(8));

        assert!(shift_time(&p, -86400).unwrap());
        assert_eq!(read_taken(&p).unwrap().to_string(), "2026-11-26 23:30:00");
        assert_eq!(fs::read(&p).unwrap().len(), len);
        assert!(image::open(&p).is_ok());
    }

    #[test]
    fn rotate_jpeg_without_exif_and_png() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("plain.jpg");
        fs::write(&p, tiny_jpeg()).unwrap();
        rotate(&p, true).unwrap();
        let data = fs::read(&p).unwrap();
        let r = exif_edit::exif_range(&data).unwrap();
        assert_eq!(Tiff::new(&data[r]).unwrap().orientation(), Some(6));
        assert!(!shift_time(&p, 10).unwrap());

        let png = dir.path().join("x.png");
        image::RgbaImage::from_pixel(4, 2, image::Rgba([1, 2, 3, 255])).save(&png).unwrap();
        rotate(&png, true).unwrap();
        let img = image::open(&png).unwrap();
        assert_eq!((img.width(), img.height()), (2, 4));
    }

    /// Moves a temp file to the real Trash and back: `cargo test trash_roundtrip -- --ignored`
    #[test]
    #[ignore]
    fn trash_roundtrip() {
        let dir = tempfile::tempdir_in(dirs::home_dir().unwrap()).unwrap();
        let p = dir.path().join("tower-trash-test.txt");
        fs::write(&p, b"x").unwrap();
        let at = trash(&p).unwrap();
        assert!(!p.exists());
        println!("trashed to {at:?}");
        restore(at.as_deref(), &p).unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"x");
    }
}

