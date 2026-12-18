//! Contact sheet PDF: a grid of images with file names, built with lopdf.

use crate::library::Kind;
use lopdf::{dictionary, Document, Object, Stream};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub enum PageSize {
    #[default]
    A4,
    Letter,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SheetOptions {
    pub title: String,
    pub columns: u32,
    pub page: PageSize,
    pub landscape: bool,
    pub captions: bool,
}

impl Default for SheetOptions {
    fn default() -> Self {
        Self {
            title: String::new(),
            columns: 4,
            page: PageSize::A4,
            landscape: false,
            captions: true,
        }
    }
}

const MARGIN: f32 = 36.0;
const GAP: f32 = 12.0;
const CAPTION: f32 = 8.0;
const DPI: f32 = 200.0;

fn page_dims(opts: &SheetOptions) -> (f32, f32) {
    let (w, h) = match opts.page {
        PageSize::A4 => (595.28, 841.89),
        PageSize::Letter => (612.0, 792.0),
    };
    if opts.landscape {
        (h, w)
    } else {
        (w, h)
    }
}

/// WinAnsi-encoded, escaped PDF string literal.
fn pdf_text(s: &str) -> Vec<u8> {
    let mut out = vec![b'('];
    for c in s.chars() {
        let b = match c as u32 {
            0x20..=0x7E => c as u8,
            0xA0..=0xFF => c as u32 as u8,
            0x2013 => 0x96,
            0x2014 => 0x97,
            0x2022 => 0x95,
            0x2026 => 0x85,
            _ => b'?',
        };
        if matches!(b, b'(' | b')' | b'\\') {
            out.push(b'\\');
        }
        out.push(b);
    }
    out.push(b')');
    out
}

/// Approximate Helvetica width, good enough to truncate captions.
fn text_width(s: &str, size: f32) -> f32 {
    s.chars()
        .map(|c| match c {
            'i' | 'j' | 'l' | '.' | ',' | ':' | ';' | '!' | '|' | '\'' => 0.25,
            'f' | 't' | 'r' | 'I' | ' ' | '-' | '(' | ')' => 0.35,
            'm' | 'w' | 'M' | 'W' => 0.85,
            c if c.is_uppercase() => 0.68,
            c if c.is_ascii_digit() => 0.556,
            _ => 0.53,
        })
        .sum::<f32>()
        * size
}

fn fit_text(s: &str, size: f32, max: f32) -> String {
    if text_width(s, size) <= max {
        return s.to_string();
    }
    let mut chars: Vec<char> = s.chars().collect();
    while !chars.is_empty() {
        chars.remove(chars.len() / 2);
        let candidate: String = {
            let mid = chars.len() / 2;
            let (a, b) = chars.split_at(mid);
            format!("{}…{}", a.iter().collect::<String>(), b.iter().collect::<String>())
        };
        if text_width(&candidate, size) <= max {
            return candidate;
        }
    }
    String::new()
}

pub fn build(
    files: &[(PathBuf, Kind)],
    opts: &SheetOptions,
    out: &Path,
    progress: impl Fn(usize),
) -> Result<usize, String> {
    let (pw, ph) = page_dims(opts);
    let cols = opts.columns.clamp(1, 12) as usize;
    let cell_w = (pw - 2.0 * MARGIN - (cols as f32 - 1.0) * GAP) / cols as f32;
    let box_h = cell_w * 0.75;
    let caption_h = if opts.captions { CAPTION + 6.0 } else { 0.0 };
    let row_h = box_h + caption_h + GAP;
    let title_h = if opts.title.trim().is_empty() { 0.0 } else { 30.0 };
    let footer_h = 14.0;
    let first_top = ph - MARGIN - title_h;
    let rows_first = (((first_top - MARGIN - footer_h + GAP) / row_h).floor() as usize).max(1);
    let rows_other = ((((ph - 2.0 * MARGIN) - footer_h + GAP) / row_h).floor() as usize).max(1);

    let mut pages: Vec<Vec<usize>> = Vec::new();
    let mut i = 0;
    while i < files.len() {
        let per = cols * if pages.is_empty() { rows_first } else { rows_other };
        pages.push((i..(i + per).min(files.len())).collect());
        i += per;
    }
    if pages.is_empty() {
        return Err("No images".into());
    }

    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
        "Encoding" => "WinAnsiEncoding",
    });
    let px = (cell_w.max(box_h) / 72.0 * DPI).round() as u32;
    let total_pages = pages.len();
    let mut kids: Vec<Object> = Vec::new();
    let mut done = 0;
    let mut placed = 0;

    for (page_no, indices) in pages.iter().enumerate() {
        let mut content: Vec<u8> = Vec::new();
        let mut xobjects = lopdf::Dictionary::new();
        let top = if page_no == 0 { first_top } else { ph - MARGIN };

        if page_no == 0 && title_h > 0.0 {
            content.extend_from_slice(b"BT /F1 14 Tf 0.1 g ");
            content.extend_from_slice(format!("{MARGIN} {} Td ", ph - MARGIN - 14.0).as_bytes());
            content.extend_from_slice(&pdf_text(&fit_text(opts.title.trim(), 14.0, pw - 2.0 * MARGIN)));
            content.extend_from_slice(b" Tj ET\n");
        }

        for (slot, &idx) in indices.iter().enumerate() {
            let (path, kind) = &files[idx];
            let (row, col) = (slot / cols, slot % cols);
            let x0 = MARGIN + col as f32 * (cell_w + GAP);
            let y_top = top - row as f32 * row_h;
            let box_y = y_top - box_h;

            match crate::loader::load_oriented(path, *kind) {
                Ok((img, _)) => {
                    let img = img.thumbnail(px, px).to_rgb8();
                    let (iw, ih) = (img.width(), img.height());
                    let mut jpeg = Vec::new();
                    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 82)
                        .encode_image(&img)
                        .map_err(|e| e.to_string())?;
                    let stream = Stream::new(
                        dictionary! {
                            "Type" => "XObject",
                            "Subtype" => "Image",
                            "Width" => iw as i64,
                            "Height" => ih as i64,
                            "ColorSpace" => "DeviceRGB",
                            "BitsPerComponent" => 8,
                            "Filter" => "DCTDecode",
                        },
                        jpeg,
                    )
                    .with_compression(false);
                    let img_id = doc.add_object(stream);
                    let name = format!("Im{slot}");
                    xobjects.set(name.as_bytes().to_vec(), img_id);

                    let scale = (cell_w / iw as f32).min(box_h / ih as f32);
                    let (dw, dh) = (iw as f32 * scale, ih as f32 * scale);
                    let dx = x0 + (cell_w - dw) / 2.0;
                    let dy = box_y + (box_h - dh) / 2.0;
                    content.extend_from_slice(
                        format!("q {dw:.2} 0 0 {dh:.2} {dx:.2} {dy:.2} cm /{name} Do Q\n").as_bytes(),
                    );
                    placed += 1;
                }
                Err(_) => {
                    content.extend_from_slice(
                        format!("q 0.9 g {x0:.2} {box_y:.2} {cell_w:.2} {box_h:.2} re f Q\n").as_bytes(),
                    );
                }
            }

            if opts.captions {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                content.extend_from_slice(format!("BT /F1 {CAPTION} Tf 0.35 g {x0:.2} {:.2} Td ", box_y - CAPTION - 2.0).as_bytes());
                content.extend_from_slice(&pdf_text(&fit_text(&name, CAPTION, cell_w)));
                content.extend_from_slice(b" Tj ET\n");
            }
            done += 1;
            progress(done);
        }

        if total_pages > 1 {
            let label = format!("{} / {}", page_no + 1, total_pages);
            let w = text_width(&label, 7.0);
            content.extend_from_slice(format!("BT /F1 7 Tf 0.5 g {:.2} {:.2} Td ", pw - MARGIN - w, MARGIN - 4.0).as_bytes());
            content.extend_from_slice(&pdf_text(&label));
            content.extend_from_slice(b" Tj ET\n");
        }

        let content_id = doc.add_object(Stream::new(dictionary! {}, content));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), Object::Real(pw), Object::Real(ph)],
            "Contents" => content_id,
            "Resources" => dictionary! {
                "Font" => dictionary! { "F1" => font_id },
                "XObject" => xobjects,
            },
        });
        kids.push(page_id.into());
    }

    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Count" => kids.len() as i64,
            "Kids" => kids,
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    doc.compress();
    doc.save(out).map_err(|e| e.to_string())?;
    Ok(placed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_multi_page_pdf() {
        let dir = tempfile::tempdir().unwrap();
        let mut files = Vec::new();
        for i in 0..30 {
            let p = dir.path().join(format!("img_{i:02}(x).png"));
            image::RgbImage::from_pixel(60 + i, 40, image::Rgb([i as u8 * 8, 90, 160]))
                .save(&p)
                .unwrap();
            files.push((p, Kind::Image));
        }
        let out = dir.path().join("sheet.pdf");
        let opts = SheetOptions {
            title: "Studio – Atelier".into(),
            columns: 4,
            ..Default::default()
        };
        let placed = build(&files, &opts, &out, |_| {}).unwrap();
        assert_eq!(placed, 30);
        let doc = Document::load(&out).unwrap();
        assert!(doc.get_pages().len() >= 2);
    }

    #[test]
    fn caption_truncation() {
        let s = fit_text("a_very_long_file_name_that_does_not_fit.jpg", 8.0, 60.0);
        assert!(s.contains('…'));
        assert!(text_width(&s, 8.0) <= 60.0);
    }
}
