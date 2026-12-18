//! Background image loading: EXIF summaries, cached thumbnails and full-size previews.

use crate::exif_edit::{self, Container, Tiff};
use crate::library::{ItemId, Kind};
use eframe::egui;
use image::DynamicImage;
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::SystemTime;

pub const THUMB_PX: u32 = 480;
const CACHE_VERSION: &str = "t2";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ImageInfo {
    /// Displayed size (orientation applied). 0 when unknown.
    pub width: u32,
    pub height: u32,
    pub taken: Option<chrono::NaiveDateTime>,
    pub make: Option<String>,
    pub model: Option<String>,
    pub lens: Option<String>,
    pub iso: Option<u32>,
    pub aperture: Option<f32>,
    pub shutter: Option<String>,
    pub focal: Option<f32>,
    pub orientation: u16,
}

impl ImageInfo {
    pub fn camera(&self) -> Option<String> {
        match (&self.make, &self.model) {
            (Some(make), Some(model)) => {
                let first = make.split_whitespace().next().unwrap_or(make);
                if model.to_lowercase().starts_with(&first.to_lowercase()) {
                    Some(model.clone())
                } else {
                    Some(format!("{} {}", title_case(make), model))
                }
            }
            (None, Some(m)) => Some(m.clone()),
            (Some(m), None) => Some(m.clone()),
            _ => None,
        }
    }
}

fn title_case(s: &str) -> String {
    if s.chars().any(|c| c.is_lowercase()) {
        return s.to_string();
    }
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i == 0 {
            out.push(c);
        } else {
            out.extend(c.to_lowercase());
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

fn read_range(path: &Path, start: u64, len: usize) -> std::io::Result<Vec<u8>> {
    let mut f = fs::File::open(path)?;
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity(len);
    f.take(len as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

fn read_head(path: &Path, len: usize) -> std::io::Result<Vec<u8>> {
    read_range(path, 0, len)
}

/// Bytes `image` can decode for display, plus the TIFF/EXIF block if any.
pub fn read_display_source(path: &Path, kind: Kind) -> Result<(Vec<u8>, Option<Vec<u8>>), String> {
    let head = read_head(path, 96).map_err(|e| e.to_string())?;
    let data = if head.starts_with(b"FUJIFILMCCD-RAW") && head.len() >= 92 {
        // Only read the embedded JPEG, not the 40 MB of sensor data.
        let off = u32::from_be_bytes(head[84..88].try_into().unwrap()) as u64;
        let len = u32::from_be_bytes(head[88..92].try_into().unwrap()) as usize;
        read_range(path, off, len).map_err(|e| e.to_string())?
    } else {
        fs::read(path).map_err(|e| e.to_string())?
    };
    let exif = exif_edit::exif_range(&data).map(|r| data[r].to_vec());
    if kind == Kind::Raw && exif_edit::container_of(&data) == Container::Tiff {
        let r = crate::raw::embedded_preview_range(&data).ok_or("No embedded preview found")?;
        return Ok((data[r].to_vec(), exif));
    }
    Ok((data, exif))
}

fn ascii_field(exif: &exif::Exif, tag: exif::Tag) -> Option<String> {
    let f = exif.get_field(tag, exif::In::PRIMARY)?;
    match &f.value {
        exif::Value::Ascii(v) => {
            let s = v
                .iter()
                .map(|b| String::from_utf8_lossy(b).trim_matches(char::from(0)).trim().to_string())
                .find(|s| !s.is_empty())?;
            Some(s)
        }
        _ => None,
    }
}

fn rational_field(exif: &exif::Exif, tag: exif::Tag) -> Option<(u32, u32)> {
    let f = exif.get_field(tag, exif::In::PRIMARY)?;
    match &f.value {
        exif::Value::Rational(v) => v.first().map(|r| (r.num, r.denom)),
        _ => None,
    }
}

pub fn format_shutter(num: u32, den: u32) -> String {
    if num == 0 || den == 0 {
        return String::new();
    }
    let secs = num as f64 / den as f64;
    if secs >= 0.3 {
        let s = format!("{secs:.1}");
        format!("{}s", s.trim_end_matches(".0"))
    } else {
        format!("1/{}", (1.0 / secs).round() as u64)
    }
}

pub fn info_from_exif(tiff_bytes: &[u8]) -> ImageInfo {
    let mut info = ImageInfo {
        orientation: 1,
        ..Default::default()
    };
    if let Some(t) = Tiff::new(tiff_bytes) {
        info.orientation = t.orientation().filter(|o| (1..=8).contains(o)).unwrap_or(1);
        info.taken = t.date_taken();
    }
    let Ok(exif) = exif::Reader::new().read_raw(tiff_bytes.to_vec()) else {
        return info;
    };
    info.make = ascii_field(&exif, exif::Tag::Make);
    info.model = ascii_field(&exif, exif::Tag::Model);
    info.lens = ascii_field(&exif, exif::Tag::LensModel);
    info.iso = exif
        .get_field(exif::Tag::PhotographicSensitivity, exif::In::PRIMARY)
        .and_then(|f| f.value.get_uint(0));
    info.aperture = rational_field(&exif, exif::Tag::FNumber)
        .filter(|(_, d)| *d != 0)
        .map(|(n, d)| n as f32 / d as f32);
    info.shutter = rational_field(&exif, exif::Tag::ExposureTime)
        .map(|(n, d)| format_shutter(n, d))
        .filter(|s| !s.is_empty());
    info.focal = rational_field(&exif, exif::Tag::FocalLength)
        .filter(|(_, d)| *d != 0)
        .map(|(n, d)| n as f32 / d as f32);
    let px = exif
        .get_field(exif::Tag::PixelXDimension, exif::In::PRIMARY)
        .and_then(|f| f.value.get_uint(0));
    let py = exif
        .get_field(exif::Tag::PixelYDimension, exif::In::PRIMARY)
        .and_then(|f| f.value.get_uint(0));
    if let (Some(w), Some(h)) = (px, py) {
        set_dims(&mut info, w, h);
    }
    info
}

fn set_dims(info: &mut ImageInfo, stored_w: u32, stored_h: u32) {
    if info.orientation >= 5 {
        info.width = stored_h;
        info.height = stored_w;
    } else {
        info.width = stored_w;
        info.height = stored_h;
    }
}

/// Cheap metadata read: only the bytes needed for EXIF and dimensions.
pub fn read_info(path: &Path, kind: Kind) -> ImageInfo {
    let head = read_head(path, 512 * 1024).unwrap_or_default();
    let data = match exif_edit::container_of(&head) {
        Container::Raf => {
            if let Some(r) = exif_edit::raf_jpeg_range_lenient(&head) {
                read_range(path, r.start as u64, 256 * 1024).unwrap_or_default()
            } else {
                head
            }
        }
        Container::Tiff => {
            // IFDs may live anywhere in the file; fall back to a full read when needed.
            let ok = Tiff::new(&head)
                .and_then(|t| t.ifd0_offset())
                .map(|o| o + 4096 < head.len())
                .unwrap_or(false);
            if ok && kind != Kind::Raw {
                head
            } else {
                fs::read(path).unwrap_or(head)
            }
        }
        _ => head,
    };
    let mut info = exif_edit::exif_range(&data)
        .map(|r| info_from_exif(&data[r]))
        .unwrap_or(ImageInfo {
            orientation: 1,
            ..Default::default()
        });
    if info.width == 0 && kind == Kind::Image {
        if let Ok((w, h)) = image::ImageReader::open(path)
            .and_then(|r| r.with_guessed_format())
            .map_err(|e| e.to_string())
            .and_then(|r| r.into_dimensions().map_err(|e| e.to_string()))
        {
            set_dims(&mut info, w, h);
        }
    }
    info
}

/// Some TIFFs (e.g. 16-bit RGBA from Capture One) mark their 4th channel as "unspecified",
/// which the decoder then misreads as RGB with a shifted stride. Marking it as unassociated
/// alpha fixes the layout. Returns the patched copy only when needed.
fn fix_unspecified_extra_sample(bytes: &[u8]) -> Option<Vec<u8>> {
    let tiff = Tiff::new(bytes)?;
    let samples = tiff.find(exif_edit::IfdKind::Ifd0, 0x0115)?;
    if tiff.read_uint(&samples)? != 4 {
        return None;
    }
    let extra = tiff.find(exif_edit::IfdKind::Ifd0, 0x0152)?;
    if extra.typ != 3 || extra.count != 1 || tiff.read_uint(&extra)? != 0 {
        return None;
    }
    let mut copy = bytes.to_vec();
    let value: [u8; 2] = if tiff.le { 2u16.to_le_bytes() } else { 2u16.to_be_bytes() };
    copy[extra.value_pos..extra.value_pos + 2].copy_from_slice(&value);
    Some(copy)
}

pub fn decode(bytes: &[u8]) -> Result<DynamicImage, String> {
    let patched = fix_unspecified_extra_sample(bytes);
    let bytes = patched.as_deref().unwrap_or(bytes);
    let img = decode_raw(bytes)?;
    // The extra channel is not real transparency in these files.
    Ok(if patched.is_some() && img.color().has_alpha() {
        if img.color().bits_per_pixel() > 32 {
            DynamicImage::ImageRgb16(img.to_rgb16())
        } else {
            DynamicImage::ImageRgb8(img.to_rgb8())
        }
    } else {
        img
    })
}

fn decode_raw(bytes: &[u8]) -> Result<DynamicImage, String> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    reader.no_limits();
    reader.decode().map_err(|e| e.to_string())
}

pub fn apply_orientation(img: DynamicImage, orientation: u16) -> DynamicImage {
    match orientation {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate270().fliph(),
        8 => img.rotate270(),
        _ => img,
    }
}

/// Decoded image with orientation applied, plus its info.
pub fn load_oriented(path: &Path, kind: Kind) -> Result<(DynamicImage, ImageInfo), String> {
    let (bytes, exif) = read_display_source(path, kind)?;
    let mut info = exif.as_deref().map(info_from_exif).unwrap_or(ImageInfo {
        orientation: 1,
        ..Default::default()
    });
    let img = decode(&bytes)?;
    if info.width == 0 || kind != Kind::Raw {
        set_dims(&mut info, img.width(), img.height());
    }
    Ok((apply_orientation(img, info.orientation), info))
}

fn to_color_image(img: &DynamicImage) -> egui::ColorImage {
    let rgba = img.to_rgba8();
    egui::ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    )
}

// ---------------------------------------------------------------------------
// Thumbnail disk cache
// ---------------------------------------------------------------------------

pub fn cache_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("tower")
        .join("thumbs")
}

fn cache_key(path: &Path, size: u64, modified: Option<SystemTime>) -> String {
    use sha1::{Digest, Sha1};
    let mtime = modified
        .and_then(|m| m.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let s = format!("{CACHE_VERSION}|{}|{size}|{mtime}", path.display());
    Sha1::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Serialize, Deserialize)]
struct CachedInfo {
    info: ImageInfo,
    alpha: bool,
}

fn cache_load(key: &str) -> Option<(DynamicImage, ImageInfo)> {
    let dir = cache_dir();
    let meta: CachedInfo = serde_json::from_slice(&fs::read(dir.join(format!("{key}.json"))).ok()?).ok()?;
    let ext = if meta.alpha { "png" } else { "jpg" };
    let img = image::open(dir.join(format!("{key}.{ext}"))).ok()?;
    Some((img, meta.info))
}

fn cache_store(key: &str, img: &DynamicImage, info: &ImageInfo) {
    let dir = cache_dir();
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let alpha = img.color().has_alpha();
    let res = if alpha {
        img.to_rgba8().save(dir.join(format!("{key}.png")))
    } else {
        let mut buf = Vec::new();
        let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 85);
        img.to_rgb8()
            .write_with_encoder(enc)
            .and_then(|_| fs::write(dir.join(format!("{key}.jpg")), &buf).map_err(Into::into))
    };
    if res.is_ok() {
        if let Ok(json) = serde_json::to_vec(&CachedInfo {
            info: info.clone(),
            alpha,
        }) {
            let _ = fs::write(dir.join(format!("{key}.json")), json);
        }
    }
}

/// Removes cache files not touched in 45 days.
pub fn prune_cache() {
    std::thread::spawn(|| {
        let Ok(rd) = fs::read_dir(cache_dir()) else { return };
        let cutoff = SystemTime::now() - std::time::Duration::from_secs(45 * 86400);
        for e in rd.flatten() {
            if let Ok(m) = e.metadata().and_then(|m| m.modified()) {
                if m < cutoff {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
    });
}

fn make_thumb(job: &Job) -> Result<(DynamicImage, ImageInfo), String> {
    let key = cache_key(&job.path, job.size, job.modified);
    if let Some(hit) = cache_load(&key) {
        return Ok(hit);
    }
    let (img, info) = load_oriented(&job.path, job.kind)?;
    let thumb = img.thumbnail(THUMB_PX, THUMB_PX);
    cache_store(&key, &thumb, &info);
    Ok((thumb, info))
}

// ---------------------------------------------------------------------------
// Worker pool
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Job {
    pub id: ItemId,
    pub path: PathBuf,
    pub kind: Kind,
    pub size: u64,
    pub modified: Option<SystemTime>,
}

pub enum Msg {
    Info { id: ItemId, info: ImageInfo },
    Thumb { id: ItemId, image: egui::ColorImage, info: ImageInfo },
    ThumbFailed { id: ItemId },
    Full { id: ItemId, image: egui::ColorImage },
    FullFailed { id: ItemId, error: String },
}

#[derive(Default)]
struct Queue {
    thumbs: VecDeque<Job>,
    infos: VecDeque<Job>,
    fulls: VecDeque<Job>,
    queued_thumbs: HashSet<ItemId>,
}

struct Shared {
    queue: Mutex<Queue>,
    cv: Condvar,
    full_cv: Condvar,
}

pub struct Loader {
    shared: Arc<Shared>,
    pub rx: Receiver<Msg>,
}

impl Loader {
    pub fn new(ctx: egui::Context) -> Self {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue::default()),
            cv: Condvar::new(),
            full_cv: Condvar::new(),
        });
        let (tx, rx) = mpsc::channel();
        let workers = std::thread::available_parallelism()
            .map(|n| n.get() / 2)
            .unwrap_or(2)
            .clamp(2, 6);
        for _ in 0..workers {
            let shared = shared.clone();
            let tx = tx.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || thumb_worker(shared, tx, ctx));
        }
        {
            let shared = shared.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || full_worker(shared, tx, ctx));
        }
        prune_cache();
        Self { shared, rx }
    }

    pub fn clear(&self) {
        let mut q = self.shared.queue.lock().unwrap();
        *q = Queue::default();
    }

    /// Queues thumbnails ahead of everything else; first job is loaded first.
    pub fn request_thumbs(&self, jobs: Vec<Job>) {
        let mut q = self.shared.queue.lock().unwrap();
        for job in jobs.into_iter().rev() {
            if q.queued_thumbs.insert(job.id) {
                q.thumbs.push_front(job);
            } else if let Some(pos) = q.thumbs.iter().position(|j| j.id == job.id) {
                if let Some(j) = q.thumbs.remove(pos) {
                    q.thumbs.push_front(j);
                }
            }
        }
        self.shared.cv.notify_all();
    }

    pub fn request_infos(&self, jobs: Vec<Job>) {
        let mut q = self.shared.queue.lock().unwrap();
        q.infos.extend(jobs);
        self.shared.cv.notify_all();
    }

    /// Replaces the wanted full-size previews; first is most urgent.
    pub fn want_full(&self, jobs: Vec<Job>) {
        let mut q = self.shared.queue.lock().unwrap();
        q.fulls = jobs.into();
        self.shared.full_cv.notify_all();
    }

    pub fn forget_thumb(&self, id: ItemId) {
        let mut q = self.shared.queue.lock().unwrap();
        q.queued_thumbs.remove(&id);
        q.thumbs.retain(|j| j.id != id);
    }
}

fn thumb_worker(shared: Arc<Shared>, tx: Sender<Msg>, ctx: egui::Context) {
    loop {
        let (job, is_thumb) = {
            let mut q = shared.queue.lock().unwrap();
            loop {
                if let Some(j) = q.thumbs.pop_front() {
                    break (j, true);
                }
                if let Some(j) = q.infos.pop_front() {
                    break (j, false);
                }
                q = shared.cv.wait(q).unwrap();
            }
        };
        let msg = if is_thumb {
            let res = std::panic::catch_unwind(|| make_thumb(&job));
            {
                let mut q = shared.queue.lock().unwrap();
                q.queued_thumbs.remove(&job.id);
            }
            match res {
                Ok(Ok((img, info))) => Msg::Thumb {
                    id: job.id,
                    image: to_color_image(&img),
                    info,
                },
                _ => Msg::ThumbFailed { id: job.id },
            }
        } else {
            Msg::Info {
                id: job.id,
                info: read_info(&job.path, job.kind),
            }
        };
        if tx.send(msg).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

fn full_worker(shared: Arc<Shared>, tx: Sender<Msg>, ctx: egui::Context) {
    loop {
        let job = {
            let mut q = shared.queue.lock().unwrap();
            loop {
                if let Some(j) = q.fulls.pop_front() {
                    break j;
                }
                q = shared.full_cv.wait(q).unwrap();
            }
        };
        let max_side = ctx.input(|i| i.max_texture_side).clamp(2048, 16384) as u32;
        let res = std::panic::catch_unwind(|| {
            load_oriented(&job.path, job.kind).map(|(img, _)| {
                if img.width() > max_side || img.height() > max_side {
                    img.resize(max_side, max_side, image::imageops::FilterType::Triangle)
                } else {
                    img
                }
            })
        });
        let msg = match res {
            Ok(Ok(img)) => Msg::Full {
                id: job.id,
                image: to_color_image(&img),
            },
            Ok(Err(error)) => Msg::FullFailed { id: job.id, error },
            Err(_) => Msg::FullFailed {
                id: job.id,
                error: "Decoder crashed".into(),
            },
        };
        if tx.send(msg).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_rgba16_tiff_with_unspecified_extra_sample() {
        // Build a 2x2 uncompressed 16-bit RGBA TIFF with ExtraSamples = 0.
        let mut b: Vec<u8> = b"II\x2a\0\x08\0\0\0".to_vec();
        let tags: [(u16, u16, u32, u32); 11] = [
            (256, 4, 1, 2), (257, 4, 1, 2), (258, 3, 4, 0), (259, 3, 1, 1), (262, 3, 1, 2),
            (273, 4, 1, 0), (277, 3, 1, 4), (278, 4, 1, 2), (279, 4, 1, 32),
            (284, 3, 1, 1), (338, 3, 1, 0),
        ];
        let ifd_len = 2 + tags.len() * 12 + 4;
        let bits_off = 8 + ifd_len;
        let data_off = bits_off + 8;
        b.extend_from_slice(&(tags.len() as u16).to_le_bytes());
        for (t, ty, c, v) in tags {
            let v = match t { 258 => bits_off as u32, 273 => data_off as u32, _ => v };
            b.extend_from_slice(&t.to_le_bytes());
            b.extend_from_slice(&ty.to_le_bytes());
            b.extend_from_slice(&c.to_le_bytes());
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(&0u32.to_le_bytes());
        for _ in 0..4 { b.extend_from_slice(&16u16.to_le_bytes()); }
        for px in 0..4u16 {
            for ch in [px * 10000, 20000, 30000, 65535u16] {
                b.extend_from_slice(&ch.to_le_bytes());
            }
        }
        let img = decode(&b).unwrap();
        assert_eq!((img.width(), img.height()), (2, 2));
        assert!(!img.color().has_alpha());
        let rgb = img.to_rgb16();
        assert_eq!(rgb.get_pixel(1, 0).0, [10000, 20000, 30000]);
        assert_eq!(rgb.get_pixel(0, 1).0, [20000, 20000, 30000]);
    }

    #[test]
    fn shutter_formatting() {
        assert_eq!(format_shutter(1, 250), "1/250");
        assert_eq!(format_shutter(10, 4000), "1/400");
        assert_eq!(format_shutter(2, 1), "2s");
        assert_eq!(format_shutter(5, 10), "0.5s");
    }

    #[test]
    fn info_from_synthetic_exif() {
        let tiff = crate::exif_edit::tests::sample_tiff(true);
        let info = info_from_exif(&tiff);
        assert_eq!(info.orientation, 1);
        assert_eq!((info.width, info.height), (6000, 4000));
        assert_eq!(info.taken.unwrap().to_string(), "2026-11-27 23:30:00");
    }
}

#[cfg(test)]
mod sample_tests {
    use super::*;
    use crate::library::kind_of;

    /// Runs against real files: `TOWER_SAMPLES=/path cargo test samples -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn samples() {
        let Ok(dir) = std::env::var("TOWER_SAMPLES") else { return };
        for e in fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
            let kind = kind_of(&ext);
            if !kind.is_visual() {
                continue;
            }
            let t = std::time::Instant::now();
            let info = read_info(&p, kind);
            let t_info = t.elapsed();
            let t = std::time::Instant::now();
            let res = load_oriented(&p, kind);
            let t_load = t.elapsed();
            match res {
                Ok((img, full)) => println!(
                    "{:<20} info {:>5.1}ms load {:>6.1}ms  img {}x{}  info {}x{} o{} {:?} {:?} {:?} f/{:?} {:?} iso {:?} {:?}mm | full {}x{}",
                    p.file_name().unwrap().to_string_lossy(),
                    t_info.as_secs_f64() * 1000.0,
                    t_load.as_secs_f64() * 1000.0,
                    img.width(), img.height(), info.width, info.height, info.orientation,
                    info.taken, info.camera(), info.lens, info.aperture, info.shutter, info.iso, info.focal,
                    full.width, full.height,
                ),
                Err(e) => println!("{:<20} FAILED {e}", p.file_name().unwrap().to_string_lossy()),
            }
        }
    }

    #[test]
    #[ignore]
    fn raf_edits_on_copy() {
        let Ok(dir) = std::env::var("TOWER_SAMPLES") else { return };
        let src = std::path::Path::new(&dir).join("XT5A2162.RAF");
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("copy.RAF");
        fs::copy(&src, &p).unwrap();
        let before = fs::read(&p).unwrap();
        let info0 = read_info(&p, Kind::Raw);
        crate::ops::rotate(&p, true).unwrap();
        let info1 = read_info(&p, Kind::Raw);
        assert_eq!(info1.orientation, crate::exif_edit::rotate_orientation(info0.orientation, true));
        assert!(crate::ops::shift_time(&p, 3600).unwrap());
        let info2 = read_info(&p, Kind::Raw);
        assert_eq!(info2.taken.unwrap() - info0.taken.unwrap(), chrono::Duration::hours(1));
        let after = fs::read(&p).unwrap();
        assert_eq!(before.len(), after.len());
        let diff = before.iter().zip(&after).filter(|(a, b)| a != b).count();
        println!("orientation {} -> {}, taken {:?} -> {:?}, bytes changed: {diff}", info0.orientation, info1.orientation, info0.taken, info2.taken);
        assert!(diff < 64);
        let (img, _) = load_oriented(&p, Kind::Raw).unwrap();
        assert_eq!((img.width(), img.height()), (4416, 2944));
    }

    #[test]
    #[ignore]
    fn real_tiff_renders() {
        let Ok(dir) = std::env::var("TOWER_SAMPLES") else { return };
        let p = std::path::Path::new(&dir).join("XT5A2179.tif");
        let t = std::time::Instant::now();
        let (img, info) = load_oriented(&p, Kind::Image).unwrap();
        println!("loaded {}x{} {:?} in {:?}, info {}x{}", img.width(), img.height(), img.color(), t.elapsed(), info.width, info.height);
        img.thumbnail(700, 700).to_rgb8().save(std::env::var("TOWER_OUT").unwrap()).unwrap();
    }
}

