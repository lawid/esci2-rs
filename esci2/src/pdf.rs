//! Minimal PDF writer: one scanned image per page, no dependencies.
//!
//! JPEG pages are embedded as they are (`/DCTDecode`, no re-encoding). PNM
//! pages (P4/P5/P6, 8 or 16 bit) are embedded uncompressed. The page size
//! follows the image resolution, so an A4 scan at any dpi is an A4 page.

use crate::error::{Error, Result};
use std::io::Write;
use std::path::Path;

/// What a JPEG's headers say.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct JpegInfo {
    pub width: u32,
    pub height: u32,
    pub components: u8,
    /// JFIF density in dots per inch, if given.
    pub dpi: Option<(f64, f64)>,
}

/// Parse the frame header (SOF) and JFIF density of a JPEG.
pub fn jpeg_info(data: &[u8]) -> Option<JpegInfo> {
    if data.get(..2) != Some(&[0xFF, 0xD8]) {
        return None;
    }
    let mut dpi = None;
    let mut i = 2;
    while i + 4 <= data.len() {
        if data[i] != 0xFF {
            return None;
        }
        let marker = data[i + 1];
        if marker == 0xFF {
            i += 1;
            continue;
        }
        let len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
        let seg = data.get(i + 4..i + 2 + len)?;
        if marker == 0xE0 && seg.len() >= 12 && &seg[..5] == b"JFIF\0" {
            let (unit, x, y) = (seg[7], u16::from_be_bytes([seg[8], seg[9]]) as f64, u16::from_be_bytes([seg[10], seg[11]]) as f64);
            dpi = match unit {
                1 if x > 0.0 && y > 0.0 => Some((x, y)),
                2 if x > 0.0 && y > 0.0 => Some((x * 2.54, y * 2.54)),
                _ => None,
            };
        }
        if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            if seg.len() < 6 {
                return None;
            }
            let height = u16::from_be_bytes([seg[1], seg[2]]) as u32;
            let width = u16::from_be_bytes([seg[3], seg[4]]) as u32;
            return Some(JpegInfo { width, height, components: seg[5], dpi });
        }
        if marker == 0xDA {
            return None;
        }
        i += 2 + len;
    }
    None
}

#[derive(Clone, Debug)]
enum Data {
    Jpeg {
        components: u8,
    },
    /// Uncompressed samples; `invert` for PBM (1 = black).
    Raw {
        channels: u8,
        bits: u8,
        invert: bool,
    },
}

/// One page image ready to embed.
#[derive(Clone, Debug)]
pub struct PdfImage {
    width: u32,
    height: u32,
    dpi: (f64, f64),
    kind: Data,
    bytes: Vec<u8>,
}

impl PdfImage {
    /// Load a JPEG or PNM file. `default_dpi` is used when the file has no resolution.
    pub fn load(path: &Path, default_dpi: f64) -> Result<PdfImage> {
        let bytes = std::fs::read(path)?;
        PdfImage::from_bytes(bytes, default_dpi).map_err(|e| Error::Protocol(format!("{}: {e}", path.display())))
    }

    pub fn from_bytes(bytes: Vec<u8>, default_dpi: f64) -> std::result::Result<PdfImage, String> {
        if let Some(j) = jpeg_info(&bytes) {
            if j.width == 0 || j.height == 0 || !matches!(j.components, 1 | 3 | 4) {
                return Err(format!("unsupported JPEG ({}x{}, {} components)", j.width, j.height, j.components));
            }
            let dpi = j.dpi.unwrap_or((default_dpi, default_dpi));
            return Ok(PdfImage { width: j.width, height: j.height, dpi, kind: Data::Jpeg { components: j.components }, bytes });
        }
        let (magic, w, h, maxval, off) = parse_pnm(&bytes).ok_or("neither JPEG nor PNM (P4/P5/P6)")?;
        let (channels, bits, invert) = match (magic, maxval) {
            (b'4', _) => (1, 1, true),
            (b'5', 255) => (1, 8, false),
            (b'5', 65535) => (1, 16, false),
            (b'6', 255) => (3, 8, false),
            (b'6', 65535) => (3, 16, false),
            _ => return Err(format!("unsupported PNM P{} maxval {maxval}", magic as char)),
        };
        let row = (w as usize * channels as usize * bits as usize).div_ceil(8);
        let need = row * h as usize;
        let data = bytes.get(off..off + need).ok_or("PNM data truncated")?.to_vec();
        Ok(PdfImage { width: w, height: h, dpi: (default_dpi, default_dpi), kind: Data::Raw { channels, bits, invert }, bytes: data })
    }

    /// Page size in PDF points (1/72 inch).
    pub fn size_pt(&self) -> (f64, f64) {
        (self.width as f64 * 72.0 / self.dpi.0, self.height as f64 * 72.0 / self.dpi.1)
    }

    fn dict(&self) -> String {
        let (cs, bits, filter, decode) = match self.kind {
            Data::Jpeg { components } => {
                let cs = match components {
                    1 => "/DeviceGray",
                    4 => "/DeviceCMYK",
                    _ => "/DeviceRGB",
                };
                // Adobe CMYK JPEGs are stored inverted.
                (cs, 8, " /Filter /DCTDecode", if components == 4 { " /Decode [1 0 1 0 1 0 1 0]" } else { "" })
            }
            Data::Raw { channels, bits, invert } => {
                (if channels == 1 { "/DeviceGray" } else { "/DeviceRGB" }, bits, "", if invert { " /Decode [1 0]" } else { "" })
            }
        };
        format!(
            "<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace {cs} /BitsPerComponent {bits}{filter}{decode} /Length {} >>",
            self.width,
            self.height,
            self.bytes.len()
        )
    }
}

/// Pixel size of a JPEG or PNM image.
pub fn image_size(bytes: &[u8]) -> Option<(u32, u32)> {
    jpeg_info(bytes).map(|j| (j.width, j.height)).or_else(|| parse_pnm(bytes).map(|(_, w, h, _, _)| (w, h)))
}

/// `(magic digit, width, height, maxval, data offset)`.
fn parse_pnm(b: &[u8]) -> Option<(u8, u32, u32, u32, usize)> {
    if b.first() != Some(&b'P') || !matches!(b.get(1), Some(b'4' | b'5' | b'6')) {
        return None;
    }
    let magic = b[1];
    let mut i = 2;
    let mut fields = Vec::new();
    let need = if magic == b'4' { 2 } else { 3 };
    while fields.len() < need {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b'#') {
            if b[i] == b'#' {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            } else {
                i += 1;
            }
        }
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        fields.push(std::str::from_utf8(&b[start..i]).ok()?.parse::<u32>().ok()?);
    }
    // Exactly one whitespace byte separates the header from the data.
    i += 1;
    Some((magic, fields[0], fields[1], fields.get(2).copied().unwrap_or(1), i))
}

/// Write `pages` as a PDF to `out` (via a temp file and rename).
pub fn write(out: &Path, pages: &[PdfImage]) -> Result<()> {
    if pages.is_empty() {
        return Err(Error::Protocol("no pages for the PDF".into()));
    }
    let mut buf: Vec<u8> = Vec::new();
    let mut offsets: Vec<usize> = Vec::new();
    buf.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");
    let n = pages.len();
    // Objects: 1 catalog, 2 pages, then per page: page, content, image.
    let obj = |buf: &mut Vec<u8>, offsets: &mut Vec<usize>, body: &[u8]| {
        offsets.push(buf.len());
        buf.extend_from_slice(format!("{} 0 obj\n", offsets.len()).as_bytes());
        buf.extend_from_slice(body);
        buf.extend_from_slice(b"\nendobj\n");
    };
    obj(&mut buf, &mut offsets, b"<< /Type /Catalog /Pages 2 0 R >>");
    let kids: Vec<String> = (0..n).map(|k| format!("{} 0 R", 3 + 3 * k)).collect();
    obj(&mut buf, &mut offsets, format!("<< /Type /Pages /Kids [{}] /Count {n} >>", kids.join(" ")).as_bytes());
    for (k, p) in pages.iter().enumerate() {
        let (page, content, image) = (3 + 3 * k, 4 + 3 * k, 5 + 3 * k);
        let (w, h) = p.size_pt();
        obj(
            &mut buf,
            &mut offsets,
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {w:.2} {h:.2}] /Resources << /XObject << /Im0 {image} 0 R >> >> /Contents {content} 0 R >>"
            )
            .as_bytes(),
        );
        let draw = format!("q {w:.2} 0 0 {h:.2} 0 0 cm /Im0 Do Q");
        obj(&mut buf, &mut offsets, format!("<< /Length {} >>\nstream\n{draw}\nendstream", draw.len()).as_bytes());
        debug_assert_eq!(offsets.len(), page + 1);
        let mut body = format!("{}\nstream\n", p.dict()).into_bytes();
        body.extend_from_slice(&p.bytes);
        body.extend_from_slice(b"\nendstream");
        obj(&mut buf, &mut offsets, &body);
    }
    let xref = buf.len();
    buf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes());
    for o in &offsets {
        buf.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    buf.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", offsets.len() + 1).as_bytes());

    let tmp = out.with_extension("pdf.tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(&buf)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, out)?;
    Ok(())
}

/// Load `files` (JPEG/PNM) and write them to `out` as one PDF.
pub fn write_files(out: &Path, files: &[std::path::PathBuf], default_dpi: f64) -> Result<()> {
    let pages = files.iter().map(|f| PdfImage::load(f, default_dpi)).collect::<Result<Vec<_>>>()?;
    write(out, &pages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pnm_pages_and_structure() {
        let dir = std::env::temp_dir().join(format!("esci2-pdf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 300 dpi A4-ish grey page and a 1-bit page with a comment in the header.
        let mut grey = b"P5\n# made by a test\n2480 3508\n255\n".to_vec();
        grey.extend(std::iter::repeat_n(200u8, 2480 * 3508));
        let mut mono = b"P4\n16 2\n".to_vec();
        mono.extend([0xFF, 0x00, 0x0F, 0xF0]);
        let a = PdfImage::from_bytes(grey, 300.0).unwrap();
        let (w, h) = a.size_pt();
        assert!((w - 595.2).abs() < 0.1 && (h - 841.92).abs() < 0.1, "{w}x{h}");
        let b = PdfImage::from_bytes(mono, 300.0).unwrap();
        assert!(b.dict().contains("/BitsPerComponent 1") && b.dict().contains("/Decode [1 0]"));
        let out = dir.join("t.pdf");
        write(&out, &[a, b]).unwrap();
        let pdf = std::fs::read(&out).unwrap();
        let find = |needle: &[u8]| pdf.windows(needle.len()).rposition(|w| w == needle).unwrap();
        assert!(pdf.starts_with(b"%PDF-1.4"));
        find(b"/Count 2");
        // xref offsets point at the objects.
        let sx = find(b"startxref\n") + 10;
        let xref_at: usize = std::str::from_utf8(&pdf[sx..]).unwrap().lines().next().unwrap().parse().unwrap();
        let table = std::str::from_utf8(&pdf[xref_at..]).unwrap();
        let entries: Vec<&str> = table.lines().skip(3).take(8).collect();
        assert_eq!(entries.len(), 8);
        for (k, line) in entries.iter().enumerate() {
            let off: usize = line[..10].parse().unwrap();
            assert!(pdf[off..].starts_with(format!("{} 0 obj", k + 1).as_bytes()), "object {}", k + 1);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn jpeg_header() {
        // SOI, APP0 JFIF 300 dpi, SOF0 (h 3508, w 2480, 3 comps), SOS
        let mut j = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        j.extend(b"JFIF\0");
        j.extend([1, 1, 1, 0x01, 0x2C, 0x01, 0x2C, 0, 0]);
        j.extend([0xFF, 0xC0, 0x00, 0x11, 0x08, 0x0D, 0xB4, 0x09, 0xB0, 0x03, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0]);
        j.extend([0xFF, 0xDA, 0x00, 0x02, 0xFF, 0xD9]);
        let i = jpeg_info(&j).unwrap();
        assert_eq!((i.width, i.height, i.components, i.dpi), (2480, 3508, 3, Some((300.0, 300.0))));
        let p = PdfImage::from_bytes(j, 200.0).unwrap();
        assert!(p.dict().contains("/DCTDecode") && p.dict().contains("/DeviceRGB"));
    }
}
