//! Pure-Rust decoder for Apple AirPrint `image/urf` (`UNIRAST\0`) raster streams.
//!
//! AirPrint iOS/macOS clients frequently send `image/urf` instead of PDF.
//! This decoder parses the 8-byte `UNIRAST\0` header and each 32-byte big-endian
//! page header followed by PackBits-compressed scanlines (W8, RGB24, or CMYK32),
//! returning 8-bit grayscale bitmaps ready for label geometry detection and cropping.

use std::fmt;

use crate::geometry::GrayBitmap;

pub const URF_MAGIC: &[u8; 8] = b"UNIRAST\0";

/// Maximum sane decoded page dimensions and aggregate pixel budget sized for the 512 MiB
/// container memory limit (accounting for tmpfs spool, input buffer, decoded pages, and PDF output).
const MAX_DIM: usize = 20_000;
const MAX_PAGES: usize = 64;
const MAX_PAGE_PIXELS: usize = 36_000_000;
const MAX_TOTAL_PIXELS: usize = 48_000_000;

#[derive(Debug, Clone)]
pub struct UrfPage {
    pub bitmap: GrayBitmap,
    pub dpi: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UrfError {
    InvalidMagic,
    TruncatedHeader { page: usize },
    UnsupportedFormat { bpp: u8, colorspace: u8 },
    InvalidDimensions { width: u32, height: u32 },
    TooManyPages { count: usize },
    MemoryLimitExceeded { total_pixels: usize },
    TruncatedStream { page: usize, row: usize },
}

impl fmt::Display for UrfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidMagic => write!(f, "not a UNIRAST stream"),
            Self::TruncatedHeader { page } => write!(f, "truncated URF page {page} header"),
            Self::UnsupportedFormat { bpp, colorspace } => {
                write!(
                    f,
                    "unsupported URF format: bpp={bpp}, colorspace={colorspace}"
                )
            }
            Self::InvalidDimensions { width, height } => {
                write!(f, "invalid URF page dimensions: {width}x{height}")
            }
            Self::TooManyPages { count } => {
                write!(
                    f,
                    "URF stream exceeds maximum page limit ({count} > {MAX_PAGES})"
                )
            }
            Self::MemoryLimitExceeded { total_pixels } => {
                write!(
                    f,
                    "URF stream exceeds aggregate pixel budget ({total_pixels} > {MAX_TOTAL_PIXELS})"
                )
            }
            Self::TruncatedStream { page, row } => {
                write!(f, "truncated URF PackBits stream on page {page} row {row}")
            }
        }
    }
}

impl std::error::Error for UrfError {}

#[derive(Clone, Copy)]
enum PixelFormat {
    Gray8,
    Rgb24,
    Cmyk32,
}

impl PixelFormat {
    fn from_header(bpp: u8, colorspace: u8) -> Result<Self, UrfError> {
        // CUPS URF color spaces: 0=sW, 1=sRGB, 2=CIELab, 3=AdobeRGB, 4=DeviceW, 5=DeviceRGB, 6=DeviceCMYK.
        match (bpp, colorspace) {
            (8, 0 | 4) => Ok(Self::Gray8),
            (24, 1 | 3 | 5) => Ok(Self::Rgb24),
            (32, 6) => Ok(Self::Cmyk32),
            _ => Err(UrfError::UnsupportedFormat { bpp, colorspace }),
        }
    }

    fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Gray8 => 1,
            Self::Rgb24 => 3,
            Self::Cmyk32 => 4,
        }
    }

    #[inline]
    fn to_luma(self, px: &[u8]) -> u8 {
        match self {
            Self::Gray8 => px[0],
            Self::Rgb24 => {
                // ITU-R BT.601 integer approximation: (77*R + 150*G + 29*B) >> 8
                ((77u32 * u32::from(px[0]) + 150u32 * u32::from(px[1]) + 29u32 * u32::from(px[2]))
                    >> 8) as u8
            }
            Self::Cmyk32 => {
                let k = 255u32 - u32::from(px[3]);
                let r = ((255u32 - u32::from(px[0])) * k) / 255;
                let g = ((255u32 - u32::from(px[1])) * k) / 255;
                let b = ((255u32 - u32::from(px[2])) * k) / 255;
                ((77 * r + 150 * g + 29 * b) >> 8) as u8
            }
        }
    }
}

/// Decode all pages in an Apple `UNIRAST\0` byte stream into 8-bit grayscale bitmaps.
pub fn decode_urf(data: &[u8]) -> Result<Vec<UrfPage>, UrfError> {
    if data.len() < 12 || &data[..8] != URF_MAGIC {
        return Err(UrfError::InvalidMagic);
    }

    let page_count = u32::from_be_bytes([data[8], data[9], data[10], data[11]]) as usize;
    if page_count > MAX_PAGES {
        return Err(UrfError::TooManyPages { count: page_count });
    }
    let mut pos = 12usize;
    let mut pages = Vec::with_capacity(page_count.min(16));
    let mut total_pixels = 0usize;

    let mut page_idx = 0usize;
    while (page_count == 0 && pos < data.len()) || page_idx < page_count {
        if page_idx >= MAX_PAGES {
            return Err(UrfError::TooManyPages {
                count: page_idx + 1,
            });
        }
        if pos + 32 > data.len() {
            if page_count == 0 && pos == data.len() {
                break;
            }
            return Err(UrfError::TruncatedHeader { page: page_idx });
        }

        let hdr = &data[pos..pos + 32];
        pos += 32;

        let bpp = hdr[0];
        let colorspace = hdr[1];
        let width_u32 = u32::from_be_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
        let height_u32 = u32::from_be_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]);
        let dpi_raw = u32::from_be_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]);

        let fmt = PixelFormat::from_header(bpp, colorspace)?;
        let width = width_u32 as usize;
        let height = height_u32 as usize;
        let page_pixels = width.saturating_mul(height);
        if width == 0
            || height == 0
            || width > MAX_DIM
            || height > MAX_DIM
            || page_pixels > MAX_PAGE_PIXELS
        {
            return Err(UrfError::InvalidDimensions {
                width: width_u32,
                height: height_u32,
            });
        }
        total_pixels = total_pixels.saturating_add(page_pixels);
        if total_pixels > MAX_TOTAL_PIXELS {
            return Err(UrfError::MemoryLimitExceeded { total_pixels });
        }

        let bpp_bytes = fmt.bytes_per_pixel();
        let mut pixels = vec![255u8; width * height];
        let mut row_buf = vec![255u8; width];

        let mut y = 0usize;
        while y < height {
            if pos >= data.len() {
                return Err(UrfError::TruncatedStream {
                    page: page_idx,
                    row: y,
                });
            }
            let line_repeat = usize::from(data[pos]) + 1;
            pos += 1;

            row_buf.fill(255);
            let mut x = 0usize;
            while x < width {
                if pos >= data.len() {
                    return Err(UrfError::TruncatedStream {
                        page: page_idx,
                        row: y,
                    });
                }
                let code = data[pos];
                pos += 1;

                if code == 0x80 {
                    // Fill remainder of scanline with white (already 255).
                    break;
                } else if code < 0x80 {
                    // Repeat next single pixel (code + 1) times.
                    let count = usize::from(code) + 1;
                    if pos + bpp_bytes > data.len() {
                        return Err(UrfError::TruncatedStream {
                            page: page_idx,
                            row: y,
                        });
                    }
                    let luma = fmt.to_luma(&data[pos..pos + bpp_bytes]);
                    pos += bpp_bytes;
                    let end = (x + count).min(width);
                    row_buf[x..end].fill(luma);
                    x += count;
                } else {
                    // Literal run of (257 - code) pixels (2..=128).
                    let count = 257usize - usize::from(code);
                    let need = count * bpp_bytes;
                    if pos + need > data.len() {
                        return Err(UrfError::TruncatedStream {
                            page: page_idx,
                            row: y,
                        });
                    }
                    for i in 0..count {
                        let luma =
                            fmt.to_luma(&data[pos + i * bpp_bytes..pos + (i + 1) * bpp_bytes]);
                        if x + i < width {
                            row_buf[x + i] = luma;
                        }
                    }
                    pos += need;
                    x += count;
                }
            }

            let repeat_end = (y + line_repeat).min(height);
            for dst_y in y..repeat_end {
                let dst_off = dst_y * width;
                pixels[dst_off..dst_off + width].copy_from_slice(&row_buf);
            }
            y = repeat_end;
        }

        pages.push(UrfPage {
            bitmap: GrayBitmap {
                width,
                height,
                pixels,
            },
            dpi: if dpi_raw > 0 { dpi_raw } else { 200 },
        });
        page_idx += 1;
    }

    Ok(pages)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_urf_w8(width: u32, height: u32, dpi: u32, pixels: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(URF_MAGIC);
        out.extend_from_slice(&1u32.to_be_bytes());

        let mut hdr = [0u8; 32];
        hdr[0] = 8; // bpp
        hdr[1] = 0; // W8 grayscale
        hdr[12..16].copy_from_slice(&width.to_be_bytes());
        hdr[16..20].copy_from_slice(&height.to_be_bytes());
        hdr[20..24].copy_from_slice(&dpi.to_be_bytes());
        out.extend_from_slice(&hdr);

        let w = width as usize;
        let h = height as usize;
        for y in 0..h {
            out.push(0); // line repeat 0 => 1 line
            let row = &pixels[y * w..(y + 1) * w];
            let mut x = 0;
            while x < w {
                let mut run = 1;
                while x + run < w && run < 128 && row[x + run] == row[x] {
                    run += 1;
                }
                if run >= 2 {
                    out.push((run - 1) as u8);
                    out.push(row[x]);
                    x += run;
                } else {
                    let start = x;
                    x += 1;
                    while x < w && (x - start) < 128 {
                        if x + 1 < w && row[x] == row[x + 1] {
                            break;
                        }
                        x += 1;
                    }
                    let lit_len = x - start;
                    if lit_len == 1 {
                        out.push(0x00); // 1-pixel repeat
                        out.push(row[start]);
                    } else {
                        out.push((257 - lit_len) as u8);
                        out.extend_from_slice(&row[start..x]);
                    }
                }
            }
        }
        out
    }

    #[test]
    fn round_trip_w8_with_runs_and_literals() {
        let w = 10;
        let h = 4;
        let pixels = vec![
            0, 0, 0, 10, 20, 30, 255, 255, 255, 42, 128, 128, 128, 128, 128, 128, 128, 128, 128,
            128, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0,
        ];
        let stream = encode_urf_w8(w, h, 300, &pixels);
        let pages = decode_urf(&stream).expect("decode w8");
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].dpi, 300);
        assert_eq!(pages[0].bitmap.width, 10);
        assert_eq!(pages[0].bitmap.height, 4);
        assert_eq!(pages[0].bitmap.pixels, pixels);
    }

    #[test]
    fn decodes_rgb24_with_white_fill_and_line_repeat() {
        let mut out = Vec::new();
        out.extend_from_slice(URF_MAGIC);
        out.extend_from_slice(&1u32.to_be_bytes());
        let mut hdr = [0u8; 32];
        hdr[0] = 24;
        hdr[1] = 1; // sRGB
        hdr[12..16].copy_from_slice(&4u32.to_be_bytes());
        hdr[16..20].copy_from_slice(&3u32.to_be_bytes());
        hdr[20..24].copy_from_slice(&200u32.to_be_bytes());
        out.extend_from_slice(&hdr);

        // Repeat 2 times (3 lines total): 1 black RGB pixel, then 0x80 white fill.
        out.push(2);
        out.push(0x00); // repeat 1 pixel
        out.extend_from_slice(&[0, 0, 0]);
        out.push(0x80); // rest of row white

        let pages = decode_urf(&out).expect("decode rgb24");
        assert_eq!(pages.len(), 1);
        assert_eq!(
            pages[0].bitmap.pixels,
            vec![0, 255, 255, 255, 0, 255, 255, 255, 0, 255, 255, 255]
        );
    }

    #[test]
    fn decodes_cmyk32_black_and_white() {
        let mut out = Vec::new();
        out.extend_from_slice(URF_MAGIC);
        out.extend_from_slice(&1u32.to_be_bytes());
        let mut hdr = [0u8; 32];
        hdr[0] = 32;
        hdr[1] = 6; // DeviceCMYK per CUPS URF table
        hdr[12..16].copy_from_slice(&2u32.to_be_bytes());
        hdr[16..20].copy_from_slice(&1u32.to_be_bytes());
        hdr[20..24].copy_from_slice(&200u32.to_be_bytes());
        out.extend_from_slice(&hdr);

        out.push(0); // 1 line
        out.push(255); // literal 2 pixels (257 - 255 = 2)
        out.extend_from_slice(&[0, 0, 0, 255]); // pure black K=255
        out.extend_from_slice(&[0, 0, 0, 0]); // pure white

        let pages = decode_urf(&out).expect("decode cmyk32");
        assert_eq!(pages[0].bitmap.pixels, vec![0, 255]);

        // Also confirm AdobeRGB (3) and DeviceRGB (5) are accepted while invalid (32, 3) is rejected.
        assert!(PixelFormat::from_header(24, 3).is_ok());
        assert!(PixelFormat::from_header(24, 5).is_ok());
        assert!(matches!(
            PixelFormat::from_header(32, 3),
            Err(UrfError::UnsupportedFormat {
                bpp: 32,
                colorspace: 3
            })
        ));
    }

    #[test]
    fn rejects_invalid_magic_and_truncated_stream() {
        assert_eq!(
            decode_urf(b"NOT_URF_DATA").unwrap_err(),
            UrfError::InvalidMagic
        );

        let mut bad = Vec::new();
        bad.extend_from_slice(URF_MAGIC);
        bad.extend_from_slice(&1u32.to_be_bytes());
        let mut hdr = [0u8; 32];
        hdr[0] = 8;
        hdr[1] = 0;
        hdr[12..16].copy_from_slice(&4u32.to_be_bytes());
        hdr[16..20].copy_from_slice(&4u32.to_be_bytes());
        hdr[20..24].copy_from_slice(&200u32.to_be_bytes());
        bad.extend_from_slice(&hdr);
        // Truncated immediately before scanlines.
        assert!(matches!(
            decode_urf(&bad),
            Err(UrfError::TruncatedStream { page: 0, row: 0 })
        ));
    }

    #[test]
    fn rejects_truncated_declared_pages_and_aggregate_memory_exhaustion() {
        // Declares 2 pages, only encodes 1 complete page -> must reject rather than returning partial.
        let one_page = encode_urf_w8(2, 2, 200, &[0, 255, 255, 0]);
        let mut two_declared = one_page.clone();
        two_declared[8..12].copy_from_slice(&2u32.to_be_bytes());
        assert_eq!(
            decode_urf(&two_declared).unwrap_err(),
            UrfError::TruncatedHeader { page: 1 }
        );

        // 3 pages of 6000x4000 (24M px each = 72M total > 48M cap) must fail before allocating page 3.
        let mut bomb = Vec::new();
        bomb.extend_from_slice(URF_MAGIC);
        bomb.extend_from_slice(&3u32.to_be_bytes());
        for _ in 0..3 {
            let mut hdr = [0u8; 32];
            hdr[0] = 8;
            hdr[1] = 0;
            hdr[12..16].copy_from_slice(&6000u32.to_be_bytes());
            hdr[16..20].copy_from_slice(&4000u32.to_be_bytes());
            hdr[20..24].copy_from_slice(&200u32.to_be_bytes());
            bomb.extend_from_slice(&hdr);
            // Tiny RLE payload: 4000 white lines via repeated 256-line blocks.
            let mut rem = 4000usize;
            while rem > 0 {
                let take = rem.min(256);
                bomb.push((take - 1) as u8);
                bomb.push(0x80);
                rem -= take;
            }
        }
        assert!(matches!(
            decode_urf(&bomb),
            Err(UrfError::MemoryLimitExceeded { .. })
        ));

        // Two 6400x9600 (61.4M px each) pages must also be rejected cleanly within the 512 MiB budget.
        let mut oversized_page = Vec::new();
        oversized_page.extend_from_slice(URF_MAGIC);
        oversized_page.extend_from_slice(&2u32.to_be_bytes());
        let mut hdr = [0u8; 32];
        hdr[0] = 8;
        hdr[1] = 0;
        hdr[12..16].copy_from_slice(&6400u32.to_be_bytes());
        hdr[16..20].copy_from_slice(&9600u32.to_be_bytes());
        hdr[20..24].copy_from_slice(&1600u32.to_be_bytes());
        oversized_page.extend_from_slice(&hdr);
        assert!(matches!(
            decode_urf(&oversized_page),
            Err(UrfError::InvalidDimensions {
                width: 6400,
                height: 9600
            })
        ));
    }
}
