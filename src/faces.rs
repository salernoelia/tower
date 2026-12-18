//! Local face, smile and closed-eye detection.
//!
//! macOS uses Core Image's built-in face detector (`CIDetector`), so there is no model to ship
//! or download. RAW files go through their embedded JPEG preview like everywhere else.

use crate::library::{ItemId, Kind};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};

/// Long edge the image is scaled to before detection. Big enough for faces in group shots.
const DETECT_EDGE: u32 = 1600;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Face {
    /// Normalized box, top-left origin, in display (oriented) space.
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub smile: bool,
    pub eyes_closed: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Faces {
    pub faces: Vec<Face>,
}

impl Faces {
    pub fn count(&self) -> usize {
        self.faces.len()
    }
    pub fn smiling(&self) -> usize {
        self.faces.iter().filter(|f| f.smile).count()
    }
    pub fn blinking(&self) -> usize {
        self.faces.iter().filter(|f| f.eyes_closed).count()
    }
    /// "2 faces · 2 smiling · 1 eyes closed"
    pub fn summary(&self) -> String {
        let n = self.count();
        if n == 0 {
            return "No faces".into();
        }
        let mut parts = vec![if n == 1 { "1 face".to_string() } else { format!("{n} faces") }];
        if self.smiling() > 0 {
            parts.push(if n == 1 { "smiling".into() } else { format!("{} smiling", self.smiling()) });
        }
        if self.blinking() > 0 {
            parts.push(if n == 1 { "eyes closed".into() } else { format!("{} eyes closed", self.blinking()) });
        }
        parts.join("  ·  ")
    }
}

pub const SUPPORTED: bool = cfg!(target_os = "macos");

/// Background indexing run. Dropping it stops the workers after their current image.
pub struct Indexer {
    pub total: usize,
    pub done: Arc<AtomicUsize>,
    pub rx: Receiver<(ItemId, Result<Faces, String>)>,
    cancel: Arc<AtomicBool>,
}

impl Indexer {
    pub fn start(jobs: Vec<(ItemId, PathBuf, Kind)>, ctx: egui::Context) -> Self {
        let total = jobs.len();
        let queue = Arc::new(Mutex::new(VecDeque::from(jobs)));
        let done = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let workers = std::thread::available_parallelism()
            .map(|n| (n.get() / 2).clamp(1, 4))
            .unwrap_or(2);
        for _ in 0..workers.min(total.max(1)) {
            let (queue, done, cancel, tx, ctx) = (queue.clone(), done.clone(), cancel.clone(), tx.clone(), ctx.clone());
            std::thread::spawn(move || loop {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let Some((id, path, kind)) = queue.lock().unwrap().pop_front() else { break };
                let res = detect(&path, kind);
                done.fetch_add(1, Ordering::Relaxed);
                if tx.send((id, res)).is_err() {
                    break;
                }
                ctx.request_repaint();
            });
        }
        Self { total, done, rx, cancel }
    }

    pub fn progress(&self) -> usize {
        self.done.load(Ordering::Relaxed).min(self.total)
    }

    pub fn stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for Indexer {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn detect(path: &Path, kind: Kind) -> Result<Faces, String> {
    let (img, _) = crate::loader::load_oriented(path, kind)?;
    let small = if img.width().max(img.height()) > DETECT_EDGE {
        img.thumbnail(DETECT_EDGE, DETECT_EDGE)
    } else {
        img
    };
    let rgb = small.to_rgb8();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 92)
        .encode_image(&rgb)
        .map_err(|e| e.to_string())?;
    detect_jpeg(&jpeg, rgb.width() as f64, rgb.height() as f64)
}

#[cfg(target_os = "macos")]
fn detect_jpeg(jpeg: &[u8], w: f64, h: f64) -> Result<Faces, String> {
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::Message;
    use objc2_core_image::{
        CIDetector, CIDetectorAccuracy, CIDetectorAccuracyHigh, CIDetectorEyeBlink, CIDetectorSmile,
        CIDetectorTypeFace, CIFaceFeature, CIImage,
    };
    use objc2_foundation::{NSData, NSDictionary, NSNumber, NSString};

    objc2::rc::autoreleasepool(|_| unsafe {
        let acc: Retained<AnyObject> = Retained::cast_unchecked(CIDetectorAccuracyHigh.retain());
        let opts = NSDictionary::<NSString, AnyObject>::from_retained_objects(&[CIDetectorAccuracy], &[acc]);
        let detector = CIDetector::detectorOfType_context_options(CIDetectorTypeFace, None, Some(&opts))
            .ok_or("Face detector unavailable")?;
        let data = NSData::with_bytes(jpeg);
        let image = CIImage::imageWithData(&data).ok_or("Core Image could not read the preview")?;
        let yes: Retained<AnyObject> = Retained::cast_unchecked(NSNumber::new_bool(true));
        let fopts = NSDictionary::<NSString, AnyObject>::from_retained_objects(
            &[CIDetectorSmile, CIDetectorEyeBlink],
            &[yes.clone(), yes],
        );
        let feats = detector.featuresInImage_options(&image, Some(&fopts));
        let mut out = Faces::default();
        for f in feats.iter() {
            let Ok(face) = f.downcast::<CIFaceFeature>() else { continue };
            let b = face.bounds();
            out.faces.push(Face {
                x: (b.origin.x / w) as f32,
                // Core Image has a bottom-left origin.
                y: (1.0 - (b.origin.y + b.size.height) / h) as f32,
                w: (b.size.width / w) as f32,
                h: (b.size.height / h) as f32,
                smile: face.hasSmile(),
                eyes_closed: face.leftEyeClosed() && face.rightEyeClosed(),
            });
        }
        out.faces.sort_by(|a, b| a.x.total_cmp(&b.x));
        Ok(out)
    })
}

#[cfg(not(target_os = "macos"))]
fn detect_jpeg(_: &[u8], _: f64, _: f64) -> Result<Faces, String> {
    Err("Face detection is only available on macOS".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `TOWER_SAMPLES=<dir> cargo test faces_on_samples -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn faces_on_samples() {
        let dir = std::env::var("TOWER_SAMPLES").expect("TOWER_SAMPLES");
        let mut paths: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).collect();
        paths.sort();
        for p in paths {
            let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
            let kind = crate::library::kind_of(&ext);
            if kind == Kind::Other {
                continue;
            }
            let t = std::time::Instant::now();
            match detect(&p, kind) {
                Ok(f) => eprintln!(
                    "{:<24} {:>4}ms faces {} smiling {} eyes-closed {}",
                    p.file_name().unwrap().to_string_lossy(),
                    t.elapsed().as_millis(),
                    f.count(),
                    f.smiling(),
                    f.blinking()
                ),
                Err(e) => eprintln!("{:<24} error {e}", p.file_name().unwrap().to_string_lossy()),
            }
        }
    }
}
