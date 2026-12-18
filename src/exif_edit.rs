//! Minimal TIFF/EXIF structure walker used to locate and patch EXIF fields in place.
//!
//! Supports EXIF stored in JPEG (APP1), PNG (`eXIf`), TIFF and TIFF-based RAW files,
//! and Fujifilm RAF (EXIF inside the embedded JPEG preview). All patches are fixed-size
//! overwrites, so the rest of the file stays byte-identical.

use std::ops::Range;

pub const TAG_ORIENTATION: u16 = 0x0112;
pub const TAG_DATETIME: u16 = 0x0132;
pub const TAG_DATETIME_ORIGINAL: u16 = 0x9003;
pub const TAG_DATETIME_DIGITIZED: u16 = 0x9004;
pub const TAG_EXIF_IFD: u16 = 0x8769;
pub const TAG_GPS_IFD: u16 = 0x8825;
pub const TAG_SUB_IFDS: u16 = 0x014A;
pub const TAG_PIXEL_X: u16 = 0xA002;
pub const TAG_PIXEL_Y: u16 = 0xA003;

const DATE_FMT: &str = "%Y:%m:%d %H:%M:%S";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IfdKind {
    Ifd0,
    Chained,
    Exif,
    Gps,
    Sub,
}

#[derive(Debug, Clone, Copy)]
pub struct Entry {
    pub ifd: IfdKind,
    /// Offset of the IFD table this entry belongs to.
    pub ifd_pos: usize,
    pub tag: u16,
    pub typ: u16,
    pub count: u32,
    /// Position of the value bytes, relative to the TIFF header.
    pub value_pos: usize,
}

impl Entry {
    pub fn value_len(&self) -> usize {
        type_size(self.typ) * self.count as usize
    }
}

fn type_size(typ: u16) -> usize {
    match typ {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 | 13 => 4,
        5 | 10 | 12 => 8,
        _ => 0,
    }
}

pub struct Tiff<'a> {
    pub buf: &'a [u8],
    pub le: bool,
}

impl<'a> Tiff<'a> {
    pub fn new(buf: &'a [u8]) -> Option<Self> {
        if buf.len() < 8 {
            return None;
        }
        let le = match &buf[0..2] {
            b"II" => true,
            b"MM" => false,
            _ => return None,
        };
        let t = Tiff { buf, le };
        // 42 = TIFF, 0x4F52 / 0x5352 = Olympus ORF, 0x55 = Panasonic RW2
        match t.u16(2)? {
            42 | 0x4F52 | 0x5352 | 0x55 => Some(t),
            _ => None,
        }
    }

    pub fn u16(&self, pos: usize) -> Option<u16> {
        let b = self.buf.get(pos..pos + 2)?;
        Some(if self.le {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        })
    }

    pub fn u32(&self, pos: usize) -> Option<u32> {
        let b = self.buf.get(pos..pos + 4)?;
        Some(if self.le {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        })
    }

    pub fn ifd0_offset(&self) -> Option<usize> {
        self.u32(4).map(|v| v as usize)
    }

    fn read_ifd(&self, offset: usize, kind: IfdKind, out: &mut Vec<Entry>) -> Option<usize> {
        let n = self.u16(offset)? as usize;
        if n == 0 || n > 1000 {
            return None;
        }
        for i in 0..n {
            let pos = offset + 2 + i * 12;
            let tag = self.u16(pos)?;
            let typ = self.u16(pos + 2)?;
            let count = self.u32(pos + 4)?;
            let size = type_size(typ).checked_mul(count as usize)?;
            if size == 0 {
                continue;
            }
            let value_pos = if size <= 4 { pos + 8 } else { self.u32(pos + 8)? as usize };
            if value_pos.checked_add(size)? > self.buf.len() {
                continue;
            }
            out.push(Entry {
                ifd: kind,
                ifd_pos: offset,
                tag,
                typ,
                count,
                value_pos,
            });
        }
        self.u32(offset + 2 + n * 12).map(|v| v as usize)
    }

    /// Walk IFD0 (and chained IFDs), plus EXIF, GPS and SubIFDs.
    pub fn entries(&self) -> Vec<Entry> {
        let mut out = Vec::new();
        let mut visited = Vec::new();
        let mut queue: Vec<(usize, IfdKind)> = Vec::new();
        if let Some(off) = self.ifd0_offset() {
            queue.push((off, IfdKind::Ifd0));
        }
        while let Some((off, kind)) = queue.pop() {
            if off < 8 || off >= self.buf.len() || visited.contains(&off) || visited.len() > 64 {
                continue;
            }
            visited.push(off);
            let start = out.len();
            let next = self.read_ifd(off, kind, &mut out);
            if matches!(kind, IfdKind::Ifd0 | IfdKind::Chained) {
                if let Some(n) = next.filter(|n| *n != 0) {
                    queue.push((n, IfdKind::Chained));
                }
            }
            let new_entries: Vec<Entry> = out[start..].to_vec();
            for e in new_entries {
                match e.tag {
                    TAG_EXIF_IFD if kind == IfdKind::Ifd0 => {
                        if let Some(v) = self.u32(e.value_pos) {
                            queue.push((v as usize, IfdKind::Exif));
                        }
                    }
                    TAG_GPS_IFD if kind == IfdKind::Ifd0 => {
                        if let Some(v) = self.u32(e.value_pos) {
                            queue.push((v as usize, IfdKind::Gps));
                        }
                    }
                    TAG_SUB_IFDS => {
                        for i in 0..(e.count as usize).min(16) {
                            if let Some(v) = self.u32(e.value_pos + i * 4) {
                                queue.push((v as usize, IfdKind::Sub));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        out
    }

    pub fn find(&self, ifd: IfdKind, tag: u16) -> Option<Entry> {
        self.entries().into_iter().find(|e| e.ifd == ifd && e.tag == tag)
    }

    pub fn read_ascii(&self, e: &Entry) -> Option<String> {
        let bytes = self.buf.get(e.value_pos..e.value_pos + e.value_len())?;
        let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
        Some(String::from_utf8_lossy(&bytes[..end]).trim().to_string())
    }

    pub fn read_uint(&self, e: &Entry) -> Option<u32> {
        match e.typ {
            3 => self.u16(e.value_pos).map(u32::from),
            4 => self.u32(e.value_pos),
            1 | 7 => self.buf.get(e.value_pos).map(|b| u32::from(*b)),
            _ => None,
        }
    }

    pub fn orientation(&self) -> Option<u16> {
        let e = self.find(IfdKind::Ifd0, TAG_ORIENTATION)?;
        self.read_uint(&e).map(|v| v as u16)
    }

    pub fn date_taken(&self) -> Option<chrono::NaiveDateTime> {
        let entries = self.entries();
        for (ifd, tag) in [
            (IfdKind::Exif, TAG_DATETIME_ORIGINAL),
            (IfdKind::Exif, TAG_DATETIME_DIGITIZED),
            (IfdKind::Ifd0, TAG_DATETIME),
        ] {
            if let Some(e) = entries.iter().find(|e| e.ifd == ifd && e.tag == tag) {
                if let Some(s) = self.read_ascii(e) {
                    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(&s, DATE_FMT) {
                        return Some(dt);
                    }
                }
            }
        }
        None
    }

    fn encode_u16(&self, v: u16) -> [u8; 2] {
        if self.le {
            v.to_le_bytes()
        } else {
            v.to_be_bytes()
        }
    }

    fn encode_u32(&self, v: u32) -> [u8; 4] {
        if self.le {
            v.to_le_bytes()
        } else {
            v.to_be_bytes()
        }
    }
}

/// A fixed-size overwrite, relative to the start of whatever buffer it was computed for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Patch {
    pub pos: usize,
    pub bytes: Vec<u8>,
}

pub fn apply_patches(buf: &mut [u8], base: usize, patches: &[Patch]) {
    for p in patches {
        let start = base + p.pos;
        buf[start..start + p.bytes.len()].copy_from_slice(&p.bytes);
    }
}

/// Patches that set IFD0 Orientation. None if the tag is missing.
pub fn orientation_patch(tiff: &Tiff, value: u16) -> Option<Vec<Patch>> {
    let e = tiff.find(IfdKind::Ifd0, TAG_ORIENTATION)?;
    let bytes = match e.typ {
        3 => tiff.encode_u16(value).to_vec(),
        4 => tiff.encode_u32(u32::from(value)).to_vec(),
        _ => return None,
    };
    Some(vec![Patch {
        pos: e.value_pos,
        bytes,
    }])
}

/// Patches that shift all EXIF date fields by `secs`. Returns empty if no dates.
pub fn date_shift_patches(tiff: &Tiff, secs: i64) -> Vec<Patch> {
    let mut patches = Vec::new();
    for e in tiff.entries() {
        let relevant = matches!(
            (e.ifd, e.tag),
            (IfdKind::Ifd0, TAG_DATETIME)
                | (IfdKind::Exif, TAG_DATETIME_ORIGINAL)
                | (IfdKind::Exif, TAG_DATETIME_DIGITIZED)
        );
        if !relevant || e.typ != 2 || e.count < 19 {
            continue;
        }
        let Some(s) = tiff.read_ascii(&e) else { continue };
        let Ok(dt) = chrono::NaiveDateTime::parse_from_str(&s, DATE_FMT) else {
            continue;
        };
        let shifted = dt + chrono::Duration::seconds(secs);
        let text = shifted.format(DATE_FMT).to_string();
        if text.len() != 19 {
            continue;
        }
        patches.push(Patch {
            pos: e.value_pos,
            bytes: text.into_bytes(),
        });
    }
    patches
}

/// Patches that set EXIF PixelXDimension / PixelYDimension where present.
pub fn pixel_dims_patches(tiff: &Tiff, w: u32, h: u32) -> Vec<Patch> {
    let mut patches = Vec::new();
    for e in tiff.entries() {
        let v = match (e.ifd, e.tag) {
            (IfdKind::Exif, TAG_PIXEL_X) => w,
            (IfdKind::Exif, TAG_PIXEL_Y) => h,
            _ => continue,
        };
        let bytes = match e.typ {
            3 if v <= u32::from(u16::MAX) => tiff.encode_u16(v as u16).to_vec(),
            4 => tiff.encode_u32(v).to_vec(),
            _ => continue,
        };
        patches.push(Patch {
            pos: e.value_pos,
            bytes,
        });
    }
    patches
}

/// Patches that empty the GPS IFD: zeroes every value and sets the entry count to 0.
pub fn gps_scrub_patches(tiff: &Tiff) -> Vec<Patch> {
    let mut patches = Vec::new();
    let Some(ptr) = tiff.find(IfdKind::Ifd0, TAG_GPS_IFD) else {
        return patches;
    };
    let Some(off) = tiff.u32(ptr.value_pos).map(|v| v as usize) else {
        return patches;
    };
    let Some(n) = tiff.u16(off).map(|v| v as usize) else {
        return patches;
    };
    for e in tiff.entries().into_iter().filter(|e| e.ifd == IfdKind::Gps) {
        if e.value_len() > 4 {
            patches.push(Patch {
                pos: e.value_pos,
                bytes: vec![0; e.value_len()],
            });
        }
    }
    let table_len = 2 + n * 12 + 4;
    if off + table_len <= tiff.buf.len() {
        patches.push(Patch {
            pos: off,
            bytes: vec![0; table_len],
        });
    }
    patches
}

/// Returns a new TIFF block with IFD0 relocated to the end and an Orientation entry added.
/// Every other offset stays valid because nothing before the end moves.
pub fn with_orientation_entry(tiff: &Tiff, value: u16) -> Option<Vec<u8>> {
    let ifd0 = tiff.ifd0_offset()?;
    let n = tiff.u16(ifd0)? as usize;
    let next = tiff.u32(ifd0 + 2 + n * 12)?;
    let mut entries: Vec<[u8; 12]> = Vec::with_capacity(n + 1);
    for i in 0..n {
        let pos = ifd0 + 2 + i * 12;
        let mut raw = [0u8; 12];
        raw.copy_from_slice(tiff.buf.get(pos..pos + 12)?);
        let tag = tiff.u16(pos)?;
        if tag == TAG_ORIENTATION {
            return None;
        }
        entries.push(raw);
    }
    let mut new_entry = [0u8; 12];
    new_entry[0..2].copy_from_slice(&tiff.encode_u16(TAG_ORIENTATION));
    new_entry[2..4].copy_from_slice(&tiff.encode_u16(3));
    new_entry[4..8].copy_from_slice(&tiff.encode_u32(1));
    new_entry[8..10].copy_from_slice(&tiff.encode_u16(value));
    entries.push(new_entry);
    let tag_of = |e: &[u8; 12]| {
        if tiff.le {
            u16::from_le_bytes([e[0], e[1]])
        } else {
            u16::from_be_bytes([e[0], e[1]])
        }
    };
    entries.sort_by_key(tag_of);

    let mut out = tiff.buf.to_vec();
    if out.len() % 2 == 1 {
        out.push(0);
    }
    let new_off = out.len();
    out.extend_from_slice(&tiff.encode_u16(entries.len() as u16));
    for e in &entries {
        out.extend_from_slice(e);
    }
    out.extend_from_slice(&tiff.encode_u32(next));
    let off_bytes = tiff.encode_u32(new_off as u32);
    out[4..8].copy_from_slice(&off_bytes);
    Some(out)
}

/// A minimal big-endian TIFF block holding only an Orientation tag.
pub fn minimal_tiff_with_orientation(value: u16) -> Vec<u8> {
    let mut v = Vec::with_capacity(26);
    v.extend_from_slice(b"MM\0\x2a\0\0\0\x08");
    v.extend_from_slice(&1u16.to_be_bytes());
    v.extend_from_slice(&TAG_ORIENTATION.to_be_bytes());
    v.extend_from_slice(&3u16.to_be_bytes());
    v.extend_from_slice(&1u32.to_be_bytes());
    v.extend_from_slice(&value.to_be_bytes());
    v.extend_from_slice(&[0, 0]);
    v.extend_from_slice(&0u32.to_be_bytes());
    v
}

// ---------------------------------------------------------------------------
// Containers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Jpeg,
    Png,
    Tiff,
    Raf,
    Other,
}

pub fn container_of(data: &[u8]) -> Container {
    if data.starts_with(&[0xFF, 0xD8]) {
        Container::Jpeg
    } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Container::Png
    } else if data.starts_with(b"FUJIFILMCCD-RAW") {
        Container::Raf
    } else if Tiff::new(data).is_some() {
        Container::Tiff
    } else {
        Container::Other
    }
}

/// JPEG APP1 EXIF segment: (segment marker start, TIFF range).
pub fn jpeg_exif_segment(data: &[u8]) -> Option<(usize, Range<usize>)> {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut pos = 2;
    while pos + 4 <= data.len() {
        if data[pos] != 0xFF {
            return None;
        }
        let marker = data[pos + 1];
        if marker == 0xFF {
            pos += 1;
            continue;
        }
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            pos += 2;
            continue;
        }
        if marker == 0xDA || marker == 0xD9 {
            return None;
        }
        let len = u16::from_be_bytes([data[pos + 2], data[pos + 3]]) as usize;
        if len < 2 || pos + 2 + len > data.len() {
            return None;
        }
        let body = pos + 4;
        if marker == 0xE1 && data[body..pos + 2 + len].starts_with(b"Exif\0\0") {
            return Some((pos, body + 6..pos + 2 + len));
        }
        pos += 2 + len;
    }
    None
}

/// Where to insert a new APP1 segment: after SOI and a leading APP0 (JFIF) if present.
fn jpeg_app1_insert_pos(data: &[u8]) -> usize {
    if data.len() > 6 && data[2] == 0xFF && data[3] == 0xE0 {
        let len = u16::from_be_bytes([data[4], data[5]]) as usize;
        return (4 + len).min(data.len());
    }
    2
}

pub fn jpeg_with_exif(data: &[u8], tiff: &[u8]) -> Option<Vec<u8>> {
    let seg_len = tiff.len() + 2 + 6;
    if seg_len > 0xFFFF {
        return None;
    }
    let mut seg = Vec::with_capacity(seg_len + 2);
    seg.extend_from_slice(&[0xFF, 0xE1]);
    seg.extend_from_slice(&(seg_len as u16).to_be_bytes());
    seg.extend_from_slice(b"Exif\0\0");
    seg.extend_from_slice(tiff);

    let mut out = Vec::with_capacity(data.len() + seg.len());
    if let Some((start, range)) = jpeg_exif_segment(data) {
        out.extend_from_slice(&data[..start]);
        out.extend_from_slice(&seg);
        out.extend_from_slice(&data[range.end..]);
    } else {
        let at = jpeg_app1_insert_pos(data);
        out.extend_from_slice(&data[..at]);
        out.extend_from_slice(&seg);
        out.extend_from_slice(&data[at..]);
    }
    Some(out)
}

fn png_exif_range(data: &[u8]) -> Option<Range<usize>> {
    let mut pos = 8;
    while pos + 8 <= data.len() {
        let len = u32::from_be_bytes(data[pos..pos + 4].try_into().ok()?) as usize;
        let kind = &data[pos + 4..pos + 8];
        let body = pos + 8;
        if body + len > data.len() {
            return None;
        }
        if kind == b"eXIf" {
            return Some(body..body + len);
        }
        if kind == b"IEND" {
            return None;
        }
        pos = body + len + 4;
    }
    None
}

/// Range of the embedded JPEG inside a RAF file.
pub fn raf_jpeg_range(data: &[u8]) -> Option<Range<usize>> {
    if !data.starts_with(b"FUJIFILMCCD-RAW") || data.len() < 92 {
        return None;
    }
    let off = u32::from_be_bytes(data[84..88].try_into().ok()?) as usize;
    let len = u32::from_be_bytes(data[88..92].try_into().ok()?) as usize;
    if off + len > data.len() || !data[off..].starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    Some(off..off + len)
}

/// Range of the embedded JPEG from the RAF header alone (no bounds check against file size).
pub fn raf_jpeg_range_lenient(head: &[u8]) -> Option<Range<usize>> {
    if !head.starts_with(b"FUJIFILMCCD-RAW") || head.len() < 92 {
        return None;
    }
    let off = u32::from_be_bytes(head[84..88].try_into().ok()?) as usize;
    let len = u32::from_be_bytes(head[88..92].try_into().ok()?) as usize;
    Some(off..off + len)
}

/// Absolute range of the TIFF/EXIF block of a file, if it has one.
pub fn exif_range(data: &[u8]) -> Option<Range<usize>> {
    match container_of(data) {
        Container::Jpeg => jpeg_exif_segment(data).map(|(_, r)| r),
        Container::Png => png_exif_range(data),
        Container::Tiff => Some(0..data.len()),
        Container::Raf => {
            let jr = raf_jpeg_range(data)?;
            let (_, r) = jpeg_exif_segment(&data[jr.clone()])?;
            Some(jr.start + r.start..jr.start + r.end)
        }
        Container::Other => None,
    }
}

/// Orientation after rotating the displayed image a quarter turn.
pub fn rotate_orientation(o: u16, clockwise: bool) -> u16 {
    let cw = |o: u16| match o {
        1 => 6,
        6 => 3,
        3 => 8,
        8 => 1,
        2 => 7,
        7 => 4,
        4 => 5,
        5 => 2,
        _ => 6,
    };
    if clockwise {
        cw(o)
    } else {
        cw(cw(cw(o)))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Builds a little-endian TIFF with IFD0 {Orientation, DateTime, ExifIFD, GPS}
    /// and EXIF {DateTimeOriginal, PixelX, PixelY}, GPS {LatitudeRef, Latitude}.
    pub fn sample_tiff(with_orientation: bool) -> Vec<u8> {
        let mut b: Vec<u8> = Vec::new();
        b.extend_from_slice(b"II\x2a\0");
        b.extend_from_slice(&8u32.to_le_bytes());
        let ifd0_n: u16 = if with_orientation { 4 } else { 3 };
        let ifd0_len = 2 + ifd0_n as usize * 12 + 4;
        let exif_off = 8 + ifd0_len;
        let exif_len = 2 + 3 * 12 + 4;
        let gps_off = exif_off + exif_len;
        let gps_len = 2 + 2 * 12 + 4;
        let data_off = gps_off + gps_len;
        let dt0 = data_off;
        let dt1 = dt0 + 20;
        let lat = dt1 + 20;

        let entry = |b: &mut Vec<u8>, tag: u16, typ: u16, count: u32, val: u32| {
            b.extend_from_slice(&tag.to_le_bytes());
            b.extend_from_slice(&typ.to_le_bytes());
            b.extend_from_slice(&count.to_le_bytes());
            b.extend_from_slice(&val.to_le_bytes());
        };
        b.extend_from_slice(&ifd0_n.to_le_bytes());
        if with_orientation {
            entry(&mut b, TAG_ORIENTATION, 3, 1, 1);
        }
        entry(&mut b, TAG_DATETIME, 2, 20, dt0 as u32);
        entry(&mut b, TAG_EXIF_IFD, 4, 1, exif_off as u32);
        entry(&mut b, TAG_GPS_IFD, 4, 1, gps_off as u32);
        b.extend_from_slice(&0u32.to_le_bytes());

        b.extend_from_slice(&3u16.to_le_bytes());
        entry(&mut b, TAG_DATETIME_ORIGINAL, 2, 20, dt1 as u32);
        entry(&mut b, TAG_PIXEL_X, 4, 1, 6000);
        entry(&mut b, TAG_PIXEL_Y, 4, 1, 4000);
        b.extend_from_slice(&0u32.to_le_bytes());

        b.extend_from_slice(&2u16.to_le_bytes());
        entry(&mut b, 0x0001, 2, 2, u32::from_le_bytes([b'N', 0, 0, 0]));
        entry(&mut b, 0x0002, 5, 3, lat as u32);
        b.extend_from_slice(&0u32.to_le_bytes());

        b.extend_from_slice(b"2026:11:27 23:30:00\0");
        b.extend_from_slice(b"2026:11:27 23:30:00\0");
        for v in [47u32, 1, 22, 1, 30, 1] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b
    }

    pub fn tiny_jpeg() -> Vec<u8> {
        let img = image::RgbImage::from_pixel(4, 2, image::Rgb([200, 100, 50]));
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90)
            .encode_image(&img)
            .unwrap();
        out
    }

    #[test]
    fn reads_and_patches_orientation() {
        let mut buf = sample_tiff(true);
        let t = Tiff::new(&buf).unwrap();
        assert_eq!(t.orientation(), Some(1));
        let p = orientation_patch(&t, 6).unwrap();
        apply_patches(&mut buf, 0, &p);
        assert_eq!(Tiff::new(&buf).unwrap().orientation(), Some(6));
    }

    #[test]
    fn shifts_dates_across_midnight() {
        let mut buf = sample_tiff(true);
        let t = Tiff::new(&buf).unwrap();
        let p = date_shift_patches(&t, 3600);
        assert_eq!(p.len(), 2);
        apply_patches(&mut buf, 0, &p);
        let t = Tiff::new(&buf).unwrap();
        assert_eq!(
            t.date_taken().unwrap().to_string(),
            "2026-11-28 00:30:00"
        );
    }

    #[test]
    fn scrubs_gps() {
        let mut buf = sample_tiff(true);
        let t = Tiff::new(&buf).unwrap();
        assert_eq!(t.entries().iter().filter(|e| e.ifd == IfdKind::Gps).count(), 2);
        let p = gps_scrub_patches(&t);
        apply_patches(&mut buf, 0, &p);
        let t = Tiff::new(&buf).unwrap();
        assert_eq!(t.entries().iter().filter(|e| e.ifd == IfdKind::Gps).count(), 0);
        assert!(!buf.windows(4).any(|w| w == 47u32.to_le_bytes()));
        assert!(t.date_taken().is_some());
    }

    #[test]
    fn adds_missing_orientation_entry() {
        let buf = sample_tiff(false);
        let t = Tiff::new(&buf).unwrap();
        assert_eq!(t.orientation(), None);
        let out = with_orientation_entry(&t, 8).unwrap();
        let t2 = Tiff::new(&out).unwrap();
        assert_eq!(t2.orientation(), Some(8));
        assert!(t2.date_taken().is_some());
        assert_eq!(t2.entries().iter().filter(|e| e.ifd == IfdKind::Gps).count(), 2);
    }

    #[test]
    fn jpeg_exif_roundtrip() {
        let jpeg = tiny_jpeg();
        assert!(jpeg_exif_segment(&jpeg).is_none());
        let with = jpeg_with_exif(&jpeg, &minimal_tiff_with_orientation(6)).unwrap();
        let r = exif_range(&with).unwrap();
        assert_eq!(Tiff::new(&with[r]).unwrap().orientation(), Some(6));
        let decoded = image::load_from_memory(&with).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (4, 2));

        let replaced = jpeg_with_exif(&with, &sample_tiff(true)).unwrap();
        let r = exif_range(&replaced).unwrap();
        assert!(Tiff::new(&replaced[r]).unwrap().date_taken().is_some());
        assert!(image::load_from_memory(&replaced).is_ok());
    }

    #[test]
    fn orientation_rotation_cycles() {
        for o in 1..=8u16 {
            let mut x = o;
            for _ in 0..4 {
                x = rotate_orientation(x, true);
            }
            assert_eq!(x, o);
            assert_eq!(rotate_orientation(rotate_orientation(o, true), false), o);
        }
        assert_eq!(rotate_orientation(1, true), 6);
        assert_eq!(rotate_orientation(1, false), 8);
    }
}
