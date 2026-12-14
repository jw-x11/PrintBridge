//! Converts raster documents to PDF so that SumatraPDF can print them.
//!
//! AirPrint devices may send Apple's URF format, and IPP Everywhere devices
//! PWG Raster. Both hold run-length encoded pixels. The input comes from the
//! network, so sizes are limited and bad data gives an error.

use std::io::Write;

use anyhow::{Context, Result, bail, ensure};
use flate2::Compression;
use flate2::write::ZlibEncoder;

pub const URF_MAGIC: &[u8] = b"UNIRAST\0";
pub const PWG_MAGIC: &[u8] = b"RaS2";

const MAX_SIDE: u32 = 20_000;
const MAX_PAGE_BYTES: u64 = 200 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_PAGES: usize = 1000;

/// What a page header says.
#[derive(Debug, Clone, Copy)]
struct Page {
    width: u32,
    height: u32,
    dpi: u32,
    /// Bytes per pixel: 1 for gray, 3 for RGB.
    channels: u32,
}

impl Page {
    fn byte_count(&self) -> Result<u64> {
        ensure!(
            (1..=MAX_SIDE).contains(&self.width) && (1..=MAX_SIDE).contains(&self.height),
            "page is {}x{} pixels",
            self.width,
            self.height
        );
        ensure!((50..=2400).contains(&self.dpi), "page is {} dpi", self.dpi);
        let bytes = u64::from(self.width) * u64::from(self.height) * u64::from(self.channels);
        ensure!(bytes <= MAX_PAGE_BYTES, "page is too large");
        Ok(bytes)
    }
}

/// Turns a URF or PWG raster document into a PDF with one image per page.
pub fn to_pdf(data: &[u8]) -> Result<Vec<u8>> {
    let (mut data, is_urf) = if let Some(rest) = data.strip_prefix(URF_MAGIC) {
        // The page count that follows is not needed; pages run to the end.
        (rest.get(4..).context("document is cut short")?, true)
    } else if let Some(rest) = data.strip_prefix(PWG_MAGIC) {
        (rest, false)
    } else {
        bail!("not a URF or PWG raster document");
    };

    let mut pdf = Pdf::new();
    let mut total = 0;
    while !data.is_empty() {
        ensure!(pdf.pages.len() < MAX_PAGES, "too many pages");
        let page = if is_urf {
            urf_header(&mut data)?
        } else {
            pwg_header(&mut data)?
        };
        total += page.byte_count()?;
        ensure!(total <= MAX_TOTAL_BYTES, "document is too large");
        let pixels = decode(&mut data, page)?;
        pdf.add_page(page, &pixels)?;
    }
    ensure!(!pdf.pages.is_empty(), "document has no pages");
    Ok(pdf.finish())
}

fn take<'a>(data: &mut &'a [u8], len: usize) -> Result<&'a [u8]> {
    let (head, tail) = data
        .split_at_checked(len)
        .context("document is cut short")?;
    *data = tail;
    Ok(head)
}

/// The big-endian number at `offset` of a header.
fn number(header: &[u8], offset: usize) -> u32 {
    let mut bytes = [0; 4];
    bytes.copy_from_slice(&header[offset..offset + 4]);
    u32::from_be_bytes(bytes)
}

fn urf_header(data: &mut &[u8]) -> Result<Page> {
    let header = take(data, 32)?;
    let channels = match (header[0], header[1]) {
        (8, 0) => 1,  // W8
        (24, 1) => 3, // SRGB24
        (bits, space) => bail!("unsupported URF color: {bits} bits, space {space}"),
    };
    Ok(Page {
        width: number(header, 12),
        height: number(header, 16),
        dpi: number(header, 20),
        channels,
    })
}

/// A PWG page header is the 1796-byte CUPS raster header.
fn pwg_header(data: &mut &[u8]) -> Result<Page> {
    let header = take(data, 1796)?;
    let (bits_per_pixel, color_space) = (number(header, 388), number(header, 400));
    let channels = match (bits_per_pixel, color_space) {
        (8, 18) => 1,  // sgray_8
        (24, 19) => 3, // srgb_8
        _ => bail!("unsupported PWG color: {bits_per_pixel} bits, space {color_space}"),
    };
    Ok(Page {
        width: number(header, 372),
        height: number(header, 376),
        dpi: number(header, 276),
        channels,
    })
}

/// Expands the pixels of one page. Each group starts with how many times its
/// line repeats, followed by runs that fill the line.
fn decode(data: &mut &[u8], page: Page) -> Result<Vec<u8>> {
    let channels = page.channels as usize;
    let line_len = page.width as usize * channels;
    let mut pixels = Vec::new();
    let mut line = Vec::with_capacity(line_len);
    let mut lines = 0;
    while lines < page.height {
        let repeat = u32::from(take(data, 1)?[0]) + 1;
        ensure!(repeat <= page.height - lines, "too many lines on a page");

        line.clear();
        while line.len() < line_len {
            let code = take(data, 1)?[0];
            match code {
                // One pixel, repeated.
                0..=127 => {
                    let pixel = take(data, channels)?;
                    for _ in 0..=code {
                        line.extend_from_slice(pixel);
                    }
                }
                // White to the end of the line.
                128 => line.resize(line_len, 0xFF),
                // Pixels as they are.
                _ => {
                    let count = 257 - usize::from(code);
                    line.extend_from_slice(take(data, count * channels)?);
                }
            }
            ensure!(line.len() <= line_len, "too many pixels in a line");
        }

        for _ in 0..repeat {
            pixels.extend_from_slice(&line);
        }
        lines += repeat;
    }
    Ok(pixels)
}

/// Just enough of a PDF writer for full-page images.
struct Pdf {
    out: Vec<u8>,
    /// Where each object starts; object `n` is at index `n - 1`. The first two
    /// are the catalog and page list, written last.
    offsets: Vec<usize>,
    pages: Vec<usize>,
}

impl Pdf {
    fn new() -> Self {
        Self {
            out: b"%PDF-1.4\n".to_vec(),
            offsets: vec![0, 0],
            pages: Vec::new(),
        }
    }

    /// Writes an object and returns its number.
    fn object(&mut self, dictionary: &str, stream: Option<&[u8]>) -> usize {
        self.offsets.push(self.out.len());
        let number = self.offsets.len();
        self.write_object(number, dictionary, stream);
        number
    }

    fn write_object(&mut self, number: usize, dictionary: &str, stream: Option<&[u8]>) {
        self.out
            .extend(format!("{number} 0 obj\n{dictionary}\n").bytes());
        if let Some(stream) = stream {
            self.out.extend(b"stream\n");
            self.out.extend(stream);
            self.out.extend(b"\nendstream\n");
        }
        self.out.extend(b"endobj\n");
    }

    fn add_page(&mut self, page: Page, pixels: &[u8]) -> Result<()> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(pixels)?;
        let compressed = encoder.finish()?;

        let color_space = if page.channels == 1 {
            "/DeviceGray"
        } else {
            "/DeviceRGB"
        };
        let image = self.object(
            &format!(
                "<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace {color_space} \
                 /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>",
                page.width,
                page.height,
                compressed.len()
            ),
            Some(&compressed),
        );

        // PDF measures in points, 72 to the inch.
        let width = f64::from(page.width) * 72.0 / f64::from(page.dpi);
        let height = f64::from(page.height) * 72.0 / f64::from(page.dpi);
        let draw = format!("q {width:.2} 0 0 {height:.2} 0 0 cm /Im0 Do Q");
        let content = self.object(
            &format!("<< /Length {} >>", draw.len()),
            Some(draw.as_bytes()),
        );
        let page = self.object(
            &format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width:.2} {height:.2}] \
                 /Contents {content} 0 R /Resources << /XObject << /Im0 {image} 0 R >> >> >>"
            ),
            None,
        );
        self.pages.push(page);
        Ok(())
    }

    fn finish(mut self) -> Vec<u8> {
        self.offsets[0] = self.out.len();
        self.write_object(1, "<< /Type /Catalog /Pages 2 0 R >>", None);
        self.offsets[1] = self.out.len();
        let kids: Vec<String> = self
            .pages
            .iter()
            .map(|page| format!("{page} 0 R"))
            .collect();
        let list = format!(
            "<< /Type /Pages /Kids [{}] /Count {} >>",
            kids.join(" "),
            kids.len()
        );
        self.write_object(2, &list, None);

        let table = self.out.len();
        let size = self.offsets.len() + 1;
        self.out
            .extend(format!("xref\n0 {size}\n0000000000 65535 f \n").bytes());
        for offset in &self.offsets {
            self.out.extend(format!("{offset:010} 00000 n \n").bytes());
        }
        self.out.extend(
            format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{table}\n%%EOF\n").bytes(),
        );
        self.out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 4x3 gray page: two lines of three black pixels then white, and one of
    /// four different shades.
    const LINES: &[u8] = &[1, 2, 0x00, 128, 0, 253, 0x10, 0x20, 0x30, 0x40];
    const PIXELS: [u8; 12] = [0, 0, 0, 255, 0, 0, 0, 255, 0x10, 0x20, 0x30, 0x40];

    fn urf(width: u32, height: u32, lines: &[u8]) -> Vec<u8> {
        let mut header = [0; 32];
        header[0] = 8;
        header[12..16].copy_from_slice(&width.to_be_bytes());
        header[16..20].copy_from_slice(&height.to_be_bytes());
        header[20..24].copy_from_slice(&300_u32.to_be_bytes());
        [URF_MAGIC, &1_u32.to_be_bytes(), &header, lines].concat()
    }

    fn pwg(lines: &[u8]) -> Vec<u8> {
        let mut header = [0; 1796];
        for (offset, value) in [(276, 300), (372, 4), (376, 3), (388, 8), (400, 18)] {
            header[offset..offset + 4].copy_from_slice(&u32::to_be_bytes(value));
        }
        [PWG_MAGIC, &header, lines].concat()
    }

    #[test]
    fn expands_runs_and_repeated_lines() {
        let page = Page {
            width: 4,
            height: 3,
            dpi: 300,
            channels: 1,
        };
        assert_eq!(decode(&mut &LINES[..], page).unwrap(), PIXELS);
    }

    #[test]
    fn converts_both_formats_to_pdf() {
        for document in [urf(4, 3, LINES), pwg(LINES)] {
            let pdf = to_pdf(&document).unwrap();
            assert!(pdf.starts_with(b"%PDF-"));
            assert!(pdf.ends_with(b"%%EOF\n"));
            let text = String::from_utf8_lossy(&pdf);
            assert!(text.contains("/Width 4 /Height 3 /ColorSpace /DeviceGray"));
            assert!(text.contains("/Count 1"));
        }
    }

    #[test]
    fn rejects_bad_documents() {
        let whole = urf(4, 3, LINES);
        for len in 0..whole.len() {
            assert!(to_pdf(&whole[..len]).is_err(), "accepted {len} bytes");
        }
        assert!(to_pdf(&urf(100_000, 100_000, LINES)).is_err());
        // A run longer than the line, and more lines than the page has.
        assert!(to_pdf(&urf(4, 3, &[0, 9, 0x00])).is_err());
        assert!(to_pdf(&urf(4, 3, &[3, 128])).is_err());
    }
}
