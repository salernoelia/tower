//! Embedded JPEG preview extraction for camera RAW files (pure Rust, no decoding of sensor data).

use crate::exif_edit::{raf_jpeg_range, Tiff};
use std::ops::Range;

pub const RAW_EXTS: &[&str] = &[
    "raf", "dng", "cr2", "nef", "nrw", "arw", "srf", "sr2", "orf", "rw2", "pef", "srw", "3fr",
    "iiq", "erf", "mef", "mos", "kdc", "dcr", "rwl",
];

pub fn is_raw_ext(ext: &str) -> bool {
    RAW_EXTS.contains(&ext)
}

/// True if the JPEG uses a frame type `image` can decode (baseline / extended / progressive),
/// as opposed to lossless JPEG used for raw sensor data.
fn is_displayable_jpeg(data: &[u8]) -> bool {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return false;
    }
    let mut pos = 2;
    while pos + 4 <= data.len() {
        if data[pos] != 0xFF {
            return false;
        }
        let m = data[pos + 1];
        if m == 0xFF {
            pos += 1;
            continue;
        }
        if matches!(m, 0xC0 | 0xC1 | 0xC2) {
            return true;
        }
        if matches!(m, 0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF | 0xDA | 0xD9) {
            return false;
        }
        if (0xD0..=0xD7).contains(&m) || m == 0x01 || m == 0xD8 {
            pos += 2;
            continue;
        }
        let len = u16::from_be_bytes([data[pos + 2], data[pos + 3]]) as usize;
        pos += 2 + len;
    }
    false
}

/// Range of the largest decodable embedded JPEG preview.
pub fn embedded_preview_range(data: &[u8]) -> Option<Range<usize>> {
    if let Some(r) = raf_jpeg_range(data) {
        return Some(r);
    }
    let tiff = Tiff::new(data)?;
    let entries = tiff.entries();
    let mut candidates: Vec<Range<usize>> = Vec::new();

    // Pair up offset/length tags that live in the same IFD table.
    for e in &entries {
        let find_pair = |tag: u16| {
            entries
                .iter()
                .find(|x| x.tag == tag && x.ifd_pos == e.ifd_pos)
                .copied()
        };
        match e.tag {
            // JPEGInterchangeFormat / Length
            0x0201 => {
                if let (Some(off), Some(len_e)) = (tiff.read_uint(e), find_pair(0x0202)) {
                    if let Some(len) = tiff.read_uint(&len_e) {
                        candidates.push(off as usize..off as usize + len as usize);
                    }
                }
            }
            // StripOffsets with JPEG compression
            0x0111 if e.count == 1 => {
                let compression = find_pair(0x0103).and_then(|c| tiff.read_uint(&c));
                if matches!(compression, Some(6) | Some(7)) {
                    if let (Some(off), Some(len_e)) = (tiff.read_uint(e), find_pair(0x0117)) {
                        if let Some(len) = tiff.read_uint(&len_e) {
                            candidates.push(off as usize..off as usize + len as usize);
                        }
                    }
                }
            }
            // Panasonic JpgFromRaw blob
            0x002E if e.typ == 7 => {
                candidates.push(e.value_pos..e.value_pos + e.value_len());
            }
            _ => {}
        }
    }

    candidates
        .into_iter()
        .filter(|r| r.end <= data.len() && r.len() > 1024)
        .filter(|r| is_displayable_jpeg(&data[r.clone()]))
        .max_by_key(|r| r.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_raf_preview() {
        let jpeg = crate::exif_edit::tests::tiny_jpeg();
        let mut raf = Vec::new();
        raf.extend_from_slice(b"FUJIFILMCCD-RAW 0201FF000000X-T3");
        raf.resize(84, 0);
        let off = 100u32;
        raf.extend_from_slice(&off.to_be_bytes());
        raf.extend_from_slice(&(jpeg.len() as u32).to_be_bytes());
        raf.resize(off as usize, 0);
        raf.extend_from_slice(&jpeg);
        let r = embedded_preview_range(&raf).unwrap();
        assert_eq!(&raf[r], &jpeg[..]);
    }

    #[test]
    fn rejects_lossless_jpeg() {
        let lossless = [0xFF, 0xD8, 0xFF, 0xC3, 0x00, 0x02];
        assert!(!is_displayable_jpeg(&lossless));
        assert!(is_displayable_jpeg(&crate::exif_edit::tests::tiny_jpeg()));
    }
}
