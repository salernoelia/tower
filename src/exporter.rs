//! Resized export, clipboard and file manager helpers.

use crate::exif_edit::{self, Tiff};
use crate::library::Kind;
use std::fs;
use std::path::{Path, PathBuf};

/// Reveal a file in the system file manager (Finder / Explorer) and select it.
pub fn reveal_file_in_finder(path: &Path) -> Result<(), String> {
    let path_str = path.to_string_lossy();

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .args(["-R", &path_str])
            .spawn()
            .map_err(|e| e.to_string())?;
    }

    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .args([format!("/select,{}", path_str)])
            .spawn()
            .map_err(|e| e.to_string())?;
    }

    #[cfg(target_os = "linux")]
    {
        if let Some(parent) = path.parent() {
            std::process::Command::new("xdg-open")
                .arg(parent)
                .spawn()
                .map_err(|e| e.to_string())?;
        }
    }

    Ok(())
}

/// Open a file with its default system handler application.
pub fn open_file_in_default_app(path: &Path) -> Result<(), String> {
    let path_str = path.to_string_lossy();

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&*path_str)
            .spawn()
            .map_err(|e| e.to_string())?;
    }

    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", &path_str])
            .spawn()
            .map_err(|e| e.to_string())?;
    }

    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(&*path_str)
            .spawn()
            .map_err(|e| e.to_string())?;
    }

    Ok(())
}


/// Opens files in a named macOS application.
pub fn open_with(app: &str, paths: &[PathBuf]) -> Result<(), String> {
    if !cfg!(target_os = "macos") {
        return Err(format!("Open in {app} is only available on macOS"));
    }
    let status = std::process::Command::new("open")
        .arg("-a")
        .arg(app)
        .args(paths)
        .status()
        .map_err(|e| e.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{app} is not installed"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub enum ExportFormat {
    #[default]
    Jpeg,
    Png,
    Webp,
}

impl ExportFormat {
    pub fn ext(self) -> &'static str {
        match self {
            ExportFormat::Jpeg => "jpg",
            ExportFormat::Png => "png",
            ExportFormat::Webp => "webp",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            ExportFormat::Jpeg => "JPEG",
            ExportFormat::Png => "PNG",
            ExportFormat::Webp => "WebP (lossless)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub enum MetaMode {
    #[default]
    Strip,
    KeepNoLocation,
    Keep,
}

impl MetaMode {
    pub fn label(self) -> &'static str {
        match self {
            MetaMode::Strip => "Remove all",
            MetaMode::KeepNoLocation => "Keep, remove location",
            MetaMode::Keep => "Keep all",
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ExportOptions {
    pub format: ExportFormat,
    /// Long edge in pixels; None keeps the original size.
    pub long_edge: Option<u32>,
    pub quality: u8,
    pub meta: MetaMode,
    pub dest: PathBuf,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            format: ExportFormat::Jpeg,
            long_edge: Some(2048),
            quality: 88,
            meta: MetaMode::KeepNoLocation,
            dest: dirs::download_dir()
                .or_else(dirs::home_dir)
                .unwrap_or_default()
                .join("Tower Export"),
        }
    }
}

fn unique_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let first = dir.join(format!("{stem}.{ext}"));
    if !first.exists() {
        return first;
    }
    (2..)
        .map(|i| dir.join(format!("{stem} {i}.{ext}")))
        .find(|p| !p.exists())
        .unwrap()
}

/// EXIF block to carry over, adjusted for the exported pixels.
fn exported_exif(path: &Path, kind: Kind, w: u32, h: u32, mode: MetaMode) -> Option<Vec<u8>> {
    if mode == MetaMode::Strip {
        return None;
    }
    let (_, exif) = crate::loader::read_display_source(path, kind).ok()?;
    let mut block = exif?;
    // Whole-file TIFF blocks are too large for a JPEG APP1 segment.
    if block.len() > 60_000 {
        return None;
    }
    let tiff = Tiff::new(&block)?;
    let mut patches = exif_edit::pixel_dims_patches(&tiff, w, h);
    if let Some(p) = exif_edit::orientation_patch(&tiff, 1) {
        patches.extend(p);
    }
    if mode == MetaMode::KeepNoLocation {
        patches.extend(exif_edit::gps_scrub_patches(&tiff));
    }
    exif_edit::apply_patches(&mut block, 0, &patches);
    Some(block)
}

pub fn export_one(path: &Path, kind: Kind, opts: &ExportOptions) -> Result<PathBuf, String> {
    let (mut img, _) = crate::loader::load_oriented(path, kind)?;
    if let Some(edge) = opts.long_edge {
        if img.width().max(img.height()) > edge {
            img = img.resize(edge, edge, image::imageops::FilterType::Lanczos3);
        }
    }
    let mut bytes = Vec::new();
    match opts.format {
        ExportFormat::Jpeg => {
            let rgb = img.to_rgb8();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, opts.quality.clamp(10, 100))
                .encode_image(&rgb)
                .map_err(|e| e.to_string())?;
            if let Some(block) = exported_exif(path, kind, rgb.width(), rgb.height(), opts.meta) {
                if let Some(with) = exif_edit::jpeg_with_exif(&bytes, &block) {
                    bytes = with;
                }
            }
        }
        ExportFormat::Png => {
            img.write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
                .map_err(|e| e.to_string())?;
        }
        ExportFormat::Webp => {
            let rgba = image::DynamicImage::ImageRgba8(img.to_rgba8());
            rgba.write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::WebP)
                .map_err(|e| e.to_string())?;
        }
    }
    fs::create_dir_all(&opts.dest).map_err(|e| e.to_string())?;
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "image".into());
    let out = unique_path(&opts.dest, &stem, opts.format.ext());
    fs::write(&out, bytes).map_err(|e| e.to_string())?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exif_edit::tests::{sample_tiff, tiny_jpeg};

    #[test]
    fn export_resizes_and_scrubs_location() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("big.jpg");
        let img = image::RgbImage::from_pixel(400, 200, image::Rgb([10, 20, 30]));
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
            .encode_image(&img)
            .unwrap();
        let _ = tiny_jpeg();
        fs::write(&src, exif_edit::jpeg_with_exif(&jpeg, &sample_tiff(true)).unwrap()).unwrap();

        let opts = ExportOptions {
            long_edge: Some(100),
            dest: dir.path().join("out"),
            ..Default::default()
        };
        let out = export_one(&src, Kind::Image, &opts).unwrap();
        let data = fs::read(&out).unwrap();
        let decoded = image::load_from_memory(&data).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (100, 50));
        let r = exif_edit::exif_range(&data).unwrap();
        let t = Tiff::new(&data[r]).unwrap();
        assert!(t.date_taken().is_some());
        assert_eq!(t.entries().iter().filter(|e| e.ifd == exif_edit::IfdKind::Gps).count(), 0);
        let info = crate::loader::info_from_exif(&data[exif_edit::exif_range(&data).unwrap()]);
        assert_eq!((info.width, info.height), (100, 50));

        let second = export_one(&src, Kind::Image, &opts).unwrap();
        assert!(second.to_string_lossy().ends_with("big 2.jpg"));

        let stripped = export_one(
            &src,
            Kind::Image,
            &ExportOptions {
                meta: MetaMode::Strip,
                format: ExportFormat::Png,
                ..opts
            },
        )
        .unwrap();
        assert!(stripped.extension().unwrap() == "png");
    }
}
