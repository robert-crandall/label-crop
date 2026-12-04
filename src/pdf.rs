//! PDF vector cropping (via `lopdf` Form XObjects) and raster-to-4x6 PDF generation.
//!
//! Input payloads accepted:
//! - `%PDF-` -> rasterized per-page at `detect_dpi` via Ghostscript (`-dUseCropBox -dPrinted=true`)
//!   to stdout for geometry detection, then cropped vector-cleanly onto `4"x6"` (`288x432 pt`)
//!   pages using PDF Form XObjects so barcodes stay razor-sharp at the thermal printer's native
//!   200 DPI (falling back to 200 DPI print-mode raster on pages with printable `/Annots`).
//! - `UNIRAST\0` -> decoded via [`crate::urf::decode_urf`], cropped, and embedded as
//!   FlateDecode 8-bit grayscale Image XObjects on `4"x6"` PDF pages.
//! - JPEG / PNG -> decoded via the `image` crate, cropped, and embedded identically.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{Cursor, Read};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use image::{DynamicImage, GenericImageView, ImageFormat, ImageReader, Limits};
use lopdf::{Document, Object, ObjectId, Stream, dictionary};

use crate::geometry::{
    GrayBitmap, LABEL_H_PT, LABEL_W_PT, PageDecision, PdfRect, PixelRect, analyze_page,
    compute_overlay_matrix, select_pages_to_emit, unrotate_rect,
};
use crate::urf::{URF_MAGIC, decode_urf};

/// Strict decode and rasterization limits sized for the 512 MiB container memory budget
/// (accounting for CUPS/tmp tmpfs spool, input buffer, decoded pages, and output PDF).
pub const MAX_INPUT_BYTES: usize = 48 * 1024 * 1024;
const MAX_IMAGE_DIM: u32 = 16_384;
const MAX_IMAGE_PIXELS: u64 = 36_000_000;
const MAX_IMAGE_ALLOC_BYTES: u64 = 96 * 1024 * 1024;
const MAX_PDF_PAGES: usize = 64;
const MAX_PDF_TOTAL_PIXELS: u64 = 48_000_000;
const MAX_PDF_PAGE_CONTENT_BYTES: usize = 16 * 1024 * 1024;
const MAX_PDF_TOTAL_CONTENT_BYTES: usize = 48 * 1024 * 1024;
const MAX_GS_STDOUT_BYTES: u64 = MAX_IMAGE_PIXELS + 64 * 1024;
const MAX_GS_STDERR_BYTES: u64 = 64 * 1024;
/// Output DPI used when flattening a PDF page that contains printable annotations.
const ANNOT_RASTER_DPI: u32 = 200;
/// Age threshold after which orphaned `label-crop-*` scratch dirs are swept from `/tmp`.
const STALE_TMP_AGE: Duration = Duration::from_secs(600);

#[derive(Debug)]
pub enum CropError {
    EmptyInput,
    InputTooLarge { size: usize, limit: usize },
    UnsupportedFormat,
    NoEmittablePages,
    Rasterizer(String),
    Pdf(String),
    Urf(crate::urf::UrfError),
    Image(String),
    Io(std::io::Error),
}

impl fmt::Display for CropError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyInput => write!(f, "empty input document"),
            Self::InputTooLarge { size, limit } => {
                write!(f, "input size ({size} bytes) exceeds limit ({limit} bytes)")
            }
            Self::UnsupportedFormat => write!(
                f,
                "unsupported input format (expected PDF, URF, PNG, or JPEG)"
            ),
            Self::NoEmittablePages => {
                write!(f, "no printable shipping labels detected on any page")
            }
            Self::Rasterizer(msg) => write!(f, "PDF rasterizer failed: {msg}"),
            Self::Pdf(msg) => write!(f, "PDF processing failed: {msg}"),
            Self::Urf(err) => write!(f, "URF decode failed: {err}"),
            Self::Image(msg) => write!(f, "image decode failed: {msg}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
        }
    }
}

impl std::error::Error for CropError {}

impl From<std::io::Error> for CropError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<crate::urf::UrfError> for CropError {
    fn from(err: crate::urf::UrfError) -> Self {
        Self::Urf(err)
    }
}

#[derive(Debug, Clone)]
pub struct CropConfig {
    pub margin_pt: f64,
    pub detect_dpi: u32,
    /// Optional 1-based page ranges from CUPS `page-ranges=...` option.
    pub page_ranges: Option<Vec<RangeInclusive<usize>>>,
}

impl Default for CropConfig {
    fn default() -> Self {
        Self {
            margin_pt: 3.0,
            detect_dpi: 150,
            page_ranges: None,
        }
    }
}

impl CropConfig {
    /// True when 0-based `page_idx` is included in `page_ranges` (or all pages if unset).
    pub fn includes_page(&self, page_idx: usize) -> bool {
        let Some(ranges) = &self.page_ranges else {
            return true;
        };
        let one_based = page_idx + 1;
        ranges.iter().any(|r| r.contains(&one_based))
    }
}

#[derive(Debug, Clone)]
pub struct CropResult {
    pub pdf_bytes: Vec<u8>,
    pub input_pages: usize,
    pub emitted_pages: usize,
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, std::io::Error> {
        let base = std::env::temp_dir();
        sweep_stale_temp_dirs(&base, prefix);
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for attempt in 0..100u32 {
            let dir = base.join(format!("{prefix}-{pid}-{nanos}-{attempt}"));
            match fs::create_dir(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate temporary directory",
        ))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Remove orphaned scratch directories left by killed or cancelled CUPS jobs.
fn sweep_stale_temp_dirs(base: &Path, prefix: &str) {
    let now = SystemTime::now();
    let needle = format!("{prefix}-");
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(&needle) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        if let Ok(mtime) = meta.modified()
            && now.duration_since(mtime).unwrap_or_default() >= STALE_TMP_AGE
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[inline]
fn blend_rgba_pixel_to_luma(px: [u8; 4]) -> u8 {
    let a = u32::from(px[3]);
    let inv_a = 255 - a;
    let r = (u32::from(px[0]) * a + 255 * inv_a) / 255;
    let g = (u32::from(px[1]) * a + 255 * inv_a) / 255;
    let b = (u32::from(px[2]) * a + 255 * inv_a) / 255;
    ((77 * r + 150 * g + 29 * b) >> 8) as u8
}

/// Composite an RGBA image onto white paper `(255, 255, 255)` and convert to 8-bit grayscale.
fn rgba_on_white_to_gray(rgba: &image::RgbaImage) -> GrayBitmap {
    let (w, h) = rgba.dimensions();
    let mut pixels = Vec::with_capacity((w as usize) * (h as usize));
    for px in rgba.pixels() {
        pixels.push(blend_rgba_pixel_to_luma(px.0));
    }
    GrayBitmap {
        width: w as usize,
        height: h as usize,
        pixels,
    }
}

fn decode_bounded_image_to_gray(data: &[u8]) -> Result<GrayBitmap, CropError> {
    let probe = ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .map_err(|e| CropError::Image(e.to_string()))?;
    let (w, h) = probe
        .into_dimensions()
        .map_err(|e| CropError::Image(e.to_string()))?;
    let total_pixels = u64::from(w).saturating_mul(u64::from(h));
    if w == 0 || h == 0 || w > MAX_IMAGE_DIM || h > MAX_IMAGE_DIM || total_pixels > MAX_IMAGE_PIXELS
    {
        return Err(CropError::Image(format!(
            "image dimensions {w}x{h} exceed limit ({MAX_IMAGE_DIM} max dim, {MAX_IMAGE_PIXELS} max pixels)"
        )));
    }

    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIM);
    limits.max_image_height = Some(MAX_IMAGE_DIM);
    limits.max_alloc = Some(MAX_IMAGE_ALLOC_BYTES);

    let mut reader = ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .map_err(|e| CropError::Image(e.to_string()))?;
    reader.limits(limits);
    let decoded = reader
        .decode()
        .map_err(|e| CropError::Image(e.to_string()))?;

    Ok(match decoded {
        DynamicImage::ImageLuma8(gray) => {
            let (gw, gh) = gray.dimensions();
            GrayBitmap {
                width: gw as usize,
                height: gh as usize,
                pixels: gray.into_raw(),
            }
        }
        DynamicImage::ImageRgb8(rgb) => {
            let (rw, rh) = rgb.dimensions();
            let mut pixels = Vec::with_capacity((rw as usize) * (rh as usize));
            for px in rgb.pixels() {
                let luma = (77u32 * u32::from(px[0])
                    + 150u32 * u32::from(px[1])
                    + 29u32 * u32::from(px[2]))
                    >> 8;
                pixels.push(luma as u8);
            }
            GrayBitmap {
                width: rw as usize,
                height: rh as usize,
                pixels,
            }
        }
        DynamicImage::ImageLumaA8(la) => {
            let (lw, lh) = la.dimensions();
            let mut pixels = Vec::with_capacity((lw as usize) * (lh as usize));
            for px in la.pixels() {
                let a = u32::from(px[1]);
                let inv_a = 255 - a;
                let v = (u32::from(px[0]) * a + 255 * inv_a) / 255;
                pixels.push(v as u8);
            }
            GrayBitmap {
                width: lw as usize,
                height: lh as usize,
                pixels,
            }
        }
        DynamicImage::ImageRgba8(rgba) => rgba_on_white_to_gray(&rgba),
        // Stream 16-bit / float variants directly to grayscale without allocating an intermediate RGBA buffer.
        other => {
            let (ow, oh) = other.dimensions();
            let mut pixels = Vec::with_capacity((ow as usize) * (oh as usize));
            for (_, _, px) in other.pixels() {
                pixels.push(blend_rgba_pixel_to_luma(px.0));
            }
            GrayBitmap {
                width: ow as usize,
                height: oh as usize,
                pixels,
            }
        }
    })
}

/// Detect input type by magic bytes and produce a cropped `4"x6"` PDF.
pub fn process_bytes(data: &[u8], config: &CropConfig) -> Result<CropResult, CropError> {
    if data.is_empty() {
        return Err(CropError::EmptyInput);
    }
    if data.len() > MAX_INPUT_BYTES {
        return Err(CropError::InputTooLarge {
            size: data.len(),
            limit: MAX_INPUT_BYTES,
        });
    }
    if data.starts_with(b"%PDF-") {
        return process_pdf(data, config);
    }
    if data.len() >= 8 && &data[..8] == URF_MAGIC {
        let urf_pages = decode_urf(data)?;
        let pages: Vec<(GrayBitmap, f64)> = urf_pages
            .into_iter()
            .map(|p| (p.bitmap, f64::from(p.dpi)))
            .collect();
        return process_raster_pages(&pages, config);
    }
    if data.starts_with(b"\x89PNG\r\n\x1a\n") || data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        let bmp = decode_bounded_image_to_gray(data)?;
        let max_dim = bmp.width.max(bmp.height);
        // Scale assumed DPI by pixel size so phone screenshots / US Letter PNGs
        // fall within expected physical shipping-label bounds.
        let dpi = if max_dim >= 2000 {
            300.0
        } else if max_dim >= 1200 {
            200.0
        } else {
            100.0
        };
        return process_raster_pages(&[(bmp, dpi)], config);
    }

    Err(CropError::UnsupportedFormat)
}

fn load_pdf_document(pdf_bytes: &[u8]) -> Result<Document, CropError> {
    let mut doc =
        Document::load_mem(pdf_bytes).map_err(|e| CropError::Pdf(format!("load failed: {e}")))?;
    if doc.is_encrypted() {
        doc.decrypt("")
            .map_err(|e| CropError::Pdf(format!("cannot decrypt PDF: {e}")))?;
    }
    Ok(doc)
}

fn effective_crop_box(doc: &Document, page_id: ObjectId) -> Result<PdfRect, CropError> {
    let media_box = resolve_page_box(doc, page_id, b"MediaBox").unwrap_or(PdfRect {
        x0: 0.0,
        y0: 0.0,
        x1: 612.0,
        y1: 792.0,
    });
    let raw_crop_box = resolve_page_box(doc, page_id, b"CropBox").unwrap_or(media_box);
    let crop_box = PdfRect {
        x0: raw_crop_box.x0.max(media_box.x0),
        y0: raw_crop_box.y0.max(media_box.y0),
        x1: raw_crop_box.x1.min(media_box.x1),
        y1: raw_crop_box.y1.min(media_box.y1),
    };
    if !crop_box.x0.is_finite()
        || !crop_box.y0.is_finite()
        || !crop_box.x1.is_finite()
        || !crop_box.y1.is_finite()
        || crop_box.x0 >= crop_box.x1
        || crop_box.y0 >= crop_box.y1
    {
        return Err(CropError::Pdf(
            "page /CropBox does not intersect /MediaBox".into(),
        ));
    }
    Ok(crop_box)
}

fn validate_pdf_page_raster_budget(
    doc: &Document,
    page_id: ObjectId,
    dpi: u32,
) -> Result<u64, CropError> {
    let crop_box = effective_crop_box(doc, page_id)?;
    let rotate_cw = resolve_page_rotate(doc, page_id);
    let user_unit = resolve_page_user_unit(doc, page_id)?;
    let cw = (crop_box.x1 - crop_box.x0).abs() * user_unit;
    let ch = (crop_box.y1 - crop_box.y0).abs() * user_unit;
    let (vis_w, vis_h) = if rotate_cw.rem_euclid(180) == 90 {
        (ch, cw)
    } else {
        (cw, ch)
    };
    let est_w = (vis_w / 72.0 * f64::from(dpi)).ceil();
    let est_h = (vis_h / 72.0 * f64::from(dpi)).ceil();
    if !est_w.is_finite()
        || !est_h.is_finite()
        || est_w <= 0.0
        || est_h <= 0.0
        || est_w > f64::from(MAX_IMAGE_DIM)
        || est_h > f64::from(MAX_IMAGE_DIM)
    {
        return Err(CropError::Pdf(format!(
            "page raster dimensions ({est_w:.0}x{est_h:.0} px at {dpi} DPI) exceed limit ({MAX_IMAGE_DIM})"
        )));
    }
    let pixels = (est_w as u64).saturating_mul(est_h as u64);
    if pixels > MAX_IMAGE_PIXELS {
        return Err(CropError::Pdf(format!(
            "page raster pixel count ({pixels} at {dpi} DPI) exceeds limit ({MAX_IMAGE_PIXELS})"
        )));
    }
    Ok(pixels)
}

fn render_pdf_page_with_gs(
    in_path: &Path,
    page_1b: usize,
    dpi: u32,
) -> Result<GrayBitmap, CropError> {
    // Render one page directly to stdout as binary PGM using print visibility (-dPrinted=true),
    // intersected /CropBox (-dUseCropBox), and crisp un-antialiased barcode edges (-d*AlphaBits=1).
    let mut child = Command::new("gs")
        .args([
            "-q",
            "-dSAFER",
            "-dBATCH",
            "-dNOPAUSE",
            "-dUseCropBox",
            "-dPrinted=true",
            "-dTextAlphaBits=1",
            "-dGraphicsAlphaBits=1",
            "-sDEVICE=pgmraw",
            "-sstdout=%stderr",
            &format!("-r{dpi}"),
            &format!("-dFirstPage={page_1b}"),
            &format!("-dLastPage={page_1b}"),
            "-sOutputFile=%stdout",
            "-f",
        ])
        .arg(in_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| CropError::Rasterizer(format!("failed to spawn gs: {e}")))?;

    let mut child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| CropError::Rasterizer("failed to capture gs stdout".into()))?;
    let mut child_stderr = child
        .stderr
        .take()
        .ok_or_else(|| CropError::Rasterizer("failed to capture gs stderr".into()))?;

    // Drain stderr concurrently (keeping at most 64 KiB for error reporting) so gs never blocks.
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = (&mut child_stderr)
            .take(MAX_GS_STDERR_BYTES)
            .read_to_end(&mut buf);
        let _ = std::io::copy(&mut child_stderr, &mut std::io::sink());
        buf
    });

    // Bound stdout read strictly to MAX_GS_STDOUT_BYTES so an unexpected raster cannot OOM us.
    let mut stdout_buf = Vec::new();
    let read_res = (&mut child_stdout)
        .take(MAX_GS_STDOUT_BYTES + 1)
        .read_to_end(&mut stdout_buf);
    let exceeded = stdout_buf.len() as u64 > MAX_GS_STDOUT_BYTES;
    if exceeded {
        let _ = child.kill();
    }
    drop(child_stdout);
    let status = child
        .wait()
        .map_err(|e| CropError::Rasterizer(format!("failed waiting on gs: {e}")))?;
    let stderr_bytes = stderr_handle.join().unwrap_or_default();

    read_res.map_err(|e| CropError::Rasterizer(format!("failed reading gs stdout: {e}")))?;
    if exceeded {
        return Err(CropError::Rasterizer(format!(
            "gs stdout for page {page_1b} exceeded byte budget ({MAX_GS_STDOUT_BYTES} bytes)"
        )));
    }
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        return Err(CropError::Rasterizer(stderr.trim().to_string()));
    }

    let mut reader = ImageReader::with_format(Cursor::new(&stdout_buf), ImageFormat::Pnm);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIM);
    limits.max_image_height = Some(MAX_IMAGE_DIM);
    limits.max_alloc = Some(MAX_IMAGE_ALLOC_BYTES);
    reader.limits(limits);

    let (w, h) = reader.into_dimensions().map_err(|e| {
        CropError::Rasterizer(format!("invalid PGM output for page {page_1b}: {e}"))
    })?;
    if u64::from(w).saturating_mul(u64::from(h)) > MAX_IMAGE_PIXELS {
        return Err(CropError::Rasterizer(format!(
            "rendered page {page_1b} ({w}x{h}) exceeds pixel budget"
        )));
    }

    let mut reader = ImageReader::with_format(Cursor::new(&stdout_buf), ImageFormat::Pnm);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIM);
    limits.max_image_height = Some(MAX_IMAGE_DIM);
    limits.max_alloc = Some(MAX_IMAGE_ALLOC_BYTES);
    reader.limits(limits);

    let img = reader
        .decode()
        .map_err(|e| {
            CropError::Rasterizer(format!("failed to decode PGM for page {page_1b}: {e}"))
        })?
        .to_luma8();
    let (w, h) = img.dimensions();
    Ok(GrayBitmap {
        width: w as usize,
        height: h as usize,
        pixels: img.into_raw(),
    })
}

/// Render selected PDF pages via Ghostscript (`-dUseCropBox -dPrinted=true`) directly to stdout
/// and vector-crop onto `4"x6"` (falling back to 200 DPI print-mode raster on pages with printable `/Annots`).
pub fn process_pdf(pdf_bytes: &[u8], config: &CropConfig) -> Result<CropResult, CropError> {
    let doc = load_pdf_document(pdf_bytes)?;
    let page_ids: Vec<ObjectId> = doc.get_pages().into_values().collect();
    let total_pages = page_ids.len();
    if total_pages == 0 {
        return Err(CropError::NoEmittablePages);
    }

    let selected: Vec<usize> = (0..total_pages)
        .filter(|&idx| config.includes_page(idx))
        .collect();
    if selected.is_empty() {
        return Err(CropError::NoEmittablePages);
    }
    if selected.len() > MAX_PDF_PAGES {
        return Err(CropError::Pdf(format!(
            "selected page count ({}) exceeds limit ({MAX_PDF_PAGES})",
            selected.len()
        )));
    }

    let mut total_pixels = 0u64;
    for &idx in &selected {
        let page_pixels = validate_pdf_page_raster_budget(&doc, page_ids[idx], config.detect_dpi)?;
        total_pixels = total_pixels.saturating_add(page_pixels);
        if total_pixels > MAX_PDF_TOTAL_PIXELS {
            return Err(CropError::Pdf(format!(
                "total PDF raster pixel budget ({total_pixels}) exceeds limit ({MAX_PDF_TOTAL_PIXELS})"
            )));
        }
    }

    let tmp = TempDirGuard::new("label-crop")?;
    let in_path = tmp.path().join("input.pdf");
    fs::write(&in_path, pdf_bytes)?;

    let mut rendered = BTreeMap::new();
    for &idx in &selected {
        let bmp = render_pdf_page_with_gs(&in_path, idx + 1, config.detect_dpi)?;
        rendered.insert(idx, bmp);
    }

    let annot_budgets: BTreeMap<usize, Result<u64, String>> = selected
        .iter()
        .map(|&idx| {
            (
                idx,
                validate_pdf_page_raster_budget(&doc, page_ids[idx], ANNOT_RASTER_DPI)
                    .map_err(|e| e.to_string()),
            )
        })
        .collect();

    crop_pdf_document(
        doc,
        &rendered,
        config,
        Some(&|page_idx: usize| {
            if let Some(Err(msg)) = annot_budgets.get(&page_idx) {
                return Err(CropError::Pdf(msg.clone()));
            }
            render_pdf_page_with_gs(&in_path, page_idx + 1, ANNOT_RASTER_DPI)
        }),
    )
}

/// Vector-crop a PDF using pre-rendered visual grayscale pages (enables unit testing
/// the full `lopdf` Form XObject pipeline without spawning `pdftoppm`).
pub fn crop_pdf_with_rendered_pages(
    pdf_bytes: &[u8],
    rendered_pages: &[GrayBitmap],
    config: &CropConfig,
) -> Result<CropResult, CropError> {
    let doc = load_pdf_document(pdf_bytes)?;
    let total_pages = doc.get_pages().len();
    if total_pages == 0 {
        return Err(CropError::NoEmittablePages);
    }
    if rendered_pages.len() != total_pages {
        return Err(CropError::Pdf(format!(
            "rendered page count ({}) != PDF page count ({total_pages})",
            rendered_pages.len()
        )));
    }
    let rendered: BTreeMap<usize, GrayBitmap> = rendered_pages
        .iter()
        .enumerate()
        .filter(|(idx, _)| config.includes_page(*idx))
        .map(|(idx, bmp)| (idx, bmp.clone()))
        .collect();
    crop_pdf_document(doc, &rendered, config, None)
}

type PageRasterizer<'a> = &'a dyn Fn(usize) -> Result<GrayBitmap, CropError>;

fn crop_pdf_document(
    mut doc: Document,
    rendered_pages: &BTreeMap<usize, GrayBitmap>,
    config: &CropConfig,
    high_res_rasterizer: Option<PageRasterizer<'_>>,
) -> Result<CropResult, CropError> {
    let page_ids: Vec<ObjectId> = doc.get_pages().into_values().collect();
    if page_ids.is_empty() {
        return Err(CropError::NoEmittablePages);
    }

    let detect_dpi = f64::from(config.detect_dpi);
    let decisions: Vec<PageDecision> = rendered_pages
        .iter()
        .map(|(&idx, bmp)| analyze_page(bmp, detect_dpi, idx))
        .collect();
    let emitted = select_pages_to_emit(&decisions);
    if emitted.is_empty() {
        return Err(CropError::NoEmittablePages);
    }

    let pages_root_id = find_pages_root_id(&doc)?;
    let mut new_page_ids = Vec::with_capacity(emitted.len());
    let mut total_content_bytes = 0usize;
    let target_w = LABEL_W_PT;
    let target_h = LABEL_H_PT;

    for decision in &emitted {
        let src_id = page_ids[decision.page_index];
        let bmp = rendered_pages
            .get(&decision.page_index)
            .ok_or(CropError::NoEmittablePages)?;
        let crop_px = decision.crop.ok_or(CropError::NoEmittablePages)?;

        // Pages containing printable annotations or form widgets are raster-cropped so
        // addresses/barcodes stored in `/Annots` are never dropped by Form XObject rebuilds.
        if page_has_printable_annots(&doc, src_id) {
            let (source_bmp, scaled_crop) = if let Some(rasterize) = high_res_rasterizer {
                let hi_bmp = rasterize(decision.page_index)?;
                let sx = hi_bmp.width as f64 / bmp.width.max(1) as f64;
                let sy = hi_bmp.height as f64 / bmp.height.max(1) as f64;
                let rect = PixelRect {
                    x0: ((crop_px.x0 as f64) * sx).floor() as usize,
                    y0: ((crop_px.y0 as f64) * sy).floor() as usize,
                    x1: ((crop_px.x1 as f64) * sx).ceil().min(hi_bmp.width as f64) as usize,
                    y1: ((crop_px.y1 as f64) * sy).ceil().min(hi_bmp.height as f64) as usize,
                };
                (hi_bmp, rect)
            } else {
                (bmp.clone(), crop_px)
            };
            if let Some(page_id) = append_raster_label_page(
                &mut doc,
                pages_root_id,
                &source_bmp,
                scaled_crop,
                decision.rotate_90,
                config.margin_pt,
            )? {
                new_page_ids.push(page_id);
            }
            continue;
        }

        let crop_box = effective_crop_box(&doc, src_id)?;
        let rotate_cw = resolve_page_rotate(&doc, src_id);

        // Visual displayed dimensions (in PDF points) after /Rotate.
        let cw = (crop_box.x1 - crop_box.x0).abs().max(1.0);
        let ch = (crop_box.y1 - crop_box.y0).abs().max(1.0);
        let (vis_w, vis_h) = if rotate_cw.rem_euclid(180) == 90 {
            (ch, cw)
        } else {
            (cw, ch)
        };

        // Scale pixel crop rectangle into visual PDF points.
        let sx = vis_w / (bmp.width.max(1) as f64);
        let sy = vis_h / (bmp.height.max(1) as f64);
        let visual_pt = PdfRect {
            x0: crop_px.x0 as f64 * sx,
            y0: crop_px.y0 as f64 * sy,
            x1: crop_px.x1 as f64 * sx,
            y1: crop_px.y1 as f64 * sy,
        };

        let unrot_bbox = unrotate_rect(visual_pt, crop_box, rotate_cw);
        let total_cw = (rotate_cw + if decision.rotate_90 { 90 } else { 0 }).rem_euclid(360);
        let cm = compute_overlay_matrix(unrot_bbox, total_cw, target_w, target_h, config.margin_pt);

        let remaining_budget = MAX_PDF_TOTAL_CONTENT_BYTES.saturating_sub(total_content_bytes);
        let page_limit = MAX_PDF_PAGE_CONTENT_BYTES.min(remaining_budget);
        let content_bytes = doc
            .get_page_content_with_limit(src_id, page_limit)
            .map_err(|e| CropError::Pdf(format!("failed to read page content stream: {e}")))?;
        total_content_bytes = total_content_bytes.saturating_add(content_bytes.len());
        let resources_obj = resolve_page_resources_object(&doc, src_id);

        let mut form_dict = dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "FormType" => 1,
            "BBox" => vec![
                Object::Real(unrot_bbox.x0),
                Object::Real(unrot_bbox.y0),
                Object::Real(unrot_bbox.x1),
                Object::Real(unrot_bbox.y1),
            ],
        };
        if let Some(res) = resources_obj {
            form_dict.set("Resources", res);
        }
        let mut form_stream = Stream::new(form_dict, content_bytes);
        form_stream
            .compress()
            .map_err(|e| CropError::Pdf(format!("compress form stream failed: {e}")))?;
        let form_id = doc.add_object(form_stream);

        let [a, b, c, d, e, f] = cm.0;
        let draw_cmd = format!("q {a:.6} {b:.6} {c:.6} {d:.6} {e:.6} {f:.6} cm /Fm0 Do Q\n");
        let draw_stream = Stream::new(dictionary! {}, draw_cmd.into_bytes());
        let draw_id = doc.add_object(draw_stream);

        let xobject_res = dictionary! { "Fm0" => form_id };
        let page_res = dictionary! { "XObject" => xobject_res };
        let new_page = dictionary! {
            "Type" => "Page",
            "Parent" => pages_root_id,
            "MediaBox" => vec![
                Object::Real(0.0),
                Object::Real(0.0),
                Object::Real(target_w),
                Object::Real(target_h),
            ],
            "Resources" => page_res,
            "Contents" => draw_id,
        };
        let new_page_id = doc.add_object(new_page);
        new_page_ids.push(new_page_id);
    }

    if new_page_ids.is_empty() {
        return Err(CropError::NoEmittablePages);
    }

    // Rewrite /Pages root cleanly so only the new 4x6 pages remain and no inherited
    // /Rotate or /CropBox leaks from the original document tree.
    let kids: Vec<Object> = new_page_ids
        .iter()
        .copied()
        .map(Object::Reference)
        .collect();
    if let Ok(Object::Dictionary(pages_dict)) = doc.get_object_mut(pages_root_id) {
        pages_dict.set("Kids", Object::Array(kids));
        pages_dict.set("Count", Object::Integer(new_page_ids.len() as i64));
        pages_dict.remove(b"Rotate");
        pages_dict.remove(b"CropBox");
        pages_dict.remove(b"Resources");
        pages_dict.set(
            "MediaBox",
            vec![
                Object::Real(0.0),
                Object::Real(0.0),
                Object::Real(target_w),
                Object::Real(target_h),
            ],
        );
    } else {
        return Err(CropError::Pdf("missing /Pages root dictionary".into()));
    }

    doc.prune_objects();
    let mut out = Vec::new();
    doc.save_to(&mut out)
        .map_err(|e| CropError::Pdf(format!("save failed: {e}")))?;

    Ok(CropResult {
        pdf_bytes: out,
        input_pages: page_ids.len(),
        emitted_pages: new_page_ids.len(),
    })
}

fn append_raster_label_page(
    doc: &mut Document,
    pages_root_id: ObjectId,
    bmp: &GrayBitmap,
    crop_px: PixelRect,
    rotate_90: bool,
    margin_pt: f64,
) -> Result<Option<ObjectId>, CropError> {
    let mut cropped = bmp.crop(crop_px.x0, crop_px.y0, crop_px.x1, crop_px.y1);
    if rotate_90 {
        cropped = cropped.rotate_90_cw();
    }
    if cropped.width == 0 || cropped.height == 0 {
        return Ok(None);
    }

    let mut img_stream = Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => cropped.width as i64,
            "Height" => cropped.height as i64,
            "ColorSpace" => "DeviceGray",
            "BitsPerComponent" => 8,
        },
        cropped.pixels,
    );
    img_stream
        .compress()
        .map_err(|e| CropError::Pdf(format!("compress image stream failed: {e}")))?;
    let img_id = doc.add_object(img_stream);

    let avail_w = (LABEL_W_PT - 2.0 * margin_pt).max(1.0);
    let avail_h = (LABEL_H_PT - 2.0 * margin_pt).max(1.0);
    let scale = (avail_w / cropped.width as f64).min(avail_h / cropped.height as f64);
    let draw_w = cropped.width as f64 * scale;
    let draw_h = cropped.height as f64 * scale;
    let ox = (LABEL_W_PT - draw_w) * 0.5;
    let oy = (LABEL_H_PT - draw_h) * 0.5;

    let draw_cmd = format!("q {draw_w:.6} 0 0 {draw_h:.6} {ox:.6} {oy:.6} cm /Im0 Do Q\n");
    let draw_id = doc.add_object(Stream::new(dictionary! {}, draw_cmd.into_bytes()));

    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_root_id,
        "MediaBox" => vec![
            Object::Real(0.0),
            Object::Real(0.0),
            Object::Real(LABEL_W_PT),
            Object::Real(LABEL_H_PT),
        ],
        "Resources" => dictionary! {
            "XObject" => dictionary! { "Im0" => img_id },
        },
        "Contents" => draw_id,
    });
    Ok(Some(page_id))
}

/// Crop grayscale raster pages (from Apple URF, JPEG, or PNG) and emit a `4"x6"` PDF.
pub fn process_raster_pages(
    pages: &[(GrayBitmap, f64)],
    config: &CropConfig,
) -> Result<CropResult, CropError> {
    if pages.is_empty() {
        return Err(CropError::NoEmittablePages);
    }

    let decisions: Vec<PageDecision> = pages
        .iter()
        .enumerate()
        .filter(|(idx, _)| config.includes_page(*idx))
        .map(|(idx, (bmp, dpi))| analyze_page(bmp, *dpi, idx))
        .collect();
    let emitted = select_pages_to_emit(&decisions);
    if emitted.is_empty() {
        return Err(CropError::NoEmittablePages);
    }

    let mut doc = Document::with_version("1.5");
    let pages_root_id = doc.new_object_id();
    let mut page_ids = Vec::with_capacity(emitted.len());

    for decision in &emitted {
        let (bmp, _) = &pages[decision.page_index];
        let crop_px = decision.crop.ok_or(CropError::NoEmittablePages)?;
        if let Some(page_id) = append_raster_label_page(
            &mut doc,
            pages_root_id,
            bmp,
            crop_px,
            decision.rotate_90,
            config.margin_pt,
        )? {
            page_ids.push(page_id);
        }
    }

    if page_ids.is_empty() {
        return Err(CropError::NoEmittablePages);
    }

    let kids: Vec<Object> = page_ids.iter().copied().map(Object::Reference).collect();
    doc.objects.insert(
        pages_root_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => kids,
            "Count" => page_ids.len() as i64,
        }),
    );

    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_root_id,
    });
    doc.trailer.set("Root", catalog_id);

    let mut out = Vec::new();
    doc.save_to(&mut out)
        .map_err(|e| CropError::Pdf(format!("save raster PDF failed: {e}")))?;

    Ok(CropResult {
        pdf_bytes: out,
        input_pages: pages.len(),
        emitted_pages: page_ids.len(),
    })
}

/// True when a PDF page carries printable visual annotations or form-field widgets.
fn page_has_printable_annots(doc: &Document, page_id: ObjectId) -> bool {
    let Ok(page_dict) = doc.get_dictionary(page_id) else {
        return false;
    };
    let Ok(annots_obj) = page_dict.get(b"Annots") else {
        return false;
    };
    let annots = match annots_obj {
        Object::Array(a) => a,
        Object::Reference(id) => match doc.get_object(*id).and_then(Object::as_array) {
            Ok(a) => a,
            Err(_) => return false,
        },
        _ => return false,
    };

    for item in annots {
        let dict = match item {
            Object::Dictionary(d) => d,
            Object::Reference(id) => match doc.get_dictionary(*id) {
                Ok(d) => d,
                Err(_) => continue,
            },
            _ => continue,
        };
        let subtype = dict
            .get(b"Subtype")
            .ok()
            .and_then(|o| o.as_name().ok())
            .unwrap_or_default();
        if matches!(subtype, b"Link" | b"Popup") {
            continue;
        }
        let flags = dict
            .get(b"F")
            .ok()
            .and_then(|o| o.as_i64().ok())
            .unwrap_or(0);
        // Bit 2 (0x02) = Hidden; bit 6 (0x20) = NoView.
        if (flags & 0x02) != 0 {
            continue;
        }
        // Bit 3 (0x04) = Print, or visual appearance stream / printable annotation subtype.
        if (flags & 0x04) != 0
            || dict.has(b"AP")
            || matches!(
                subtype,
                b"Widget" | b"FreeText" | b"Stamp" | b"Ink" | b"Text"
            )
        {
            return true;
        }
    }
    false
}

fn find_pages_root_id(doc: &Document) -> Result<ObjectId, CropError> {
    let catalog = doc
        .catalog()
        .map_err(|e| CropError::Pdf(format!("missing catalog: {e}")))?;
    catalog
        .get(b"Pages")
        .and_then(Object::as_reference)
        .map_err(|e| CropError::Pdf(format!("missing /Pages reference: {e}")))
}

fn resolve_inherited<'a>(doc: &'a Document, start_id: ObjectId, key: &[u8]) -> Option<&'a Object> {
    let mut cur = start_id;
    for _ in 0..32 {
        let dict = doc.get_dictionary(cur).ok()?;
        if let Ok(val) = dict.get(key) {
            return Some(val);
        }
        cur = dict.get(b"Parent").and_then(Object::as_reference).ok()?;
    }
    None
}

fn resolve_page_box(doc: &Document, page_id: ObjectId, key: &[u8]) -> Option<PdfRect> {
    let obj = resolve_inherited(doc, page_id, key)?;
    let arr = match obj {
        Object::Array(a) => a,
        Object::Reference(id) => doc.get_object(*id).ok()?.as_array().ok()?,
        _ => return None,
    };
    if arr.len() < 4 {
        return None;
    }
    let to_f64 = |o: &Object| -> Option<f64> {
        let mut value = o;
        for _ in 0..32 {
            match value {
                Object::Real(v) => return Some(*v),
                Object::Integer(v) => return Some(*v as f64),
                Object::Reference(id) => value = doc.get_object(*id).ok()?,
                _ => return None,
            }
        }
        None
    };
    let x0 = to_f64(&arr[0])?;
    let y0 = to_f64(&arr[1])?;
    let x1 = to_f64(&arr[2])?;
    let y1 = to_f64(&arr[3])?;
    Some(PdfRect {
        x0: x0.min(x1),
        y0: y0.min(y1),
        x1: x0.max(x1),
        y1: y0.max(y1),
    })
}

fn resolve_page_rotate(doc: &Document, page_id: ObjectId) -> i32 {
    let mut value = resolve_inherited(doc, page_id, b"Rotate");
    for _ in 0..32 {
        match value {
            Some(Object::Reference(id)) => value = doc.get_object(*id).ok(),
            Some(Object::Integer(v)) => return v.rem_euclid(360) as i32,
            Some(Object::Real(v)) => return (*v as i32).rem_euclid(360),
            _ => return 0,
        }
    }
    0
}

fn resolve_page_user_unit(doc: &Document, page_id: ObjectId) -> Result<f64, CropError> {
    let mut value = resolve_inherited(doc, page_id, b"UserUnit");
    for _ in 0..32 {
        match value {
            None => return Ok(1.0),
            Some(Object::Reference(id)) => value = doc.get_object(*id).ok(),
            Some(Object::Integer(v)) => {
                let u = *v as f64;
                if !u.is_finite() || u <= 0.0 {
                    return Err(CropError::Pdf(format!("invalid page /UserUnit: {u}")));
                }
                return Ok(u);
            }
            Some(Object::Real(v)) => {
                let u = *v;
                if !u.is_finite() || u <= 0.0 {
                    return Err(CropError::Pdf(format!("invalid page /UserUnit: {u}")));
                }
                return Ok(u);
            }
            _ => return Err(CropError::Pdf("invalid non-numeric page /UserUnit".into())),
        }
    }
    Err(CropError::Pdf("cyclic page /UserUnit reference".into()))
}

fn resolve_page_resources_object(doc: &Document, page_id: ObjectId) -> Option<Object> {
    resolve_inherited(doc, page_id, b"Resources").cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draw_rect(bmp: &mut GrayBitmap, x0: usize, y0: usize, x1: usize, y1: usize, val: u8) {
        for y in y0..y1.min(bmp.height) {
            for x in x0..x1.min(bmp.width) {
                bmp.set(x, y, val);
            }
        }
    }

    fn draw_barcode(bmp: &mut GrayBitmap, x0: usize, y0: usize, w: usize, h: usize) {
        let mut x = x0;
        let mut i = 0usize;
        while x + 2 < x0 + w {
            let bw = if i.is_multiple_of(3) { 3 } else { 2 };
            let gw = if i.is_multiple_of(2) { 2 } else { 3 };
            draw_rect(bmp, x, y0, (x + bw).min(x0 + w), y0 + h, 0);
            x += bw + gw;
            i += 1;
        }
    }

    fn build_two_page_letter_pdf(rotate_p1: i32) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();

        let c1 = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 0 rg 100 400 400 300 re f\n".to_vec(),
        ));
        let c2 = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 0 rg 50 50 500 20 re f\n".to_vec(),
        ));

        let mut p1_dict = dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => c1,
        };
        if rotate_p1 != 0 {
            p1_dict.set("Rotate", rotate_p1);
        }
        let p1_id = doc.add_object(p1_dict);
        let p2_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => c2,
        });

        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![p1_id.into(), p2_id.into()],
                "Count" => 2,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("save synthetic pdf");
        bytes
    }

    #[test]
    fn vector_crops_rotated_two_page_pdf_to_single_4x6_page() {
        let pdf = build_two_page_letter_pdf(90);

        // Page 1 visual (1100x850 at 100 dpi because /Rotate 90 on 8.5x11):
        // 6"x4" shipping label with barcode.
        let mut r1 = GrayBitmap::white(1100, 850);
        draw_rect(&mut r1, 100, 100, 700, 104, 0);
        draw_rect(&mut r1, 100, 496, 700, 500, 0);
        draw_rect(&mut r1, 100, 100, 104, 500, 0);
        draw_rect(&mut r1, 696, 100, 700, 500, 0);
        draw_barcode(&mut r1, 180, 320, 440, 120);

        // Page 2 visual: blank / prose only -> skipped.
        let r2 = GrayBitmap::white(850, 1100);

        let cfg = CropConfig {
            detect_dpi: 100,
            margin_pt: 6.0,
            ..CropConfig::default()
        };
        let res = crop_pdf_with_rendered_pages(&pdf, &[r1, r2], &cfg)
            .expect("vector crop should succeed");
        assert_eq!(res.input_pages, 2);
        assert_eq!(res.emitted_pages, 1);

        let out_doc = Document::load_mem(&res.pdf_bytes).expect("valid output pdf");
        let pages = out_doc.get_pages();
        assert_eq!(pages.len(), 1);
        let out_page_id = *pages.values().next().unwrap();
        let mb = resolve_page_box(&out_doc, out_page_id, b"MediaBox").expect("MediaBox");
        assert!((mb.x1 - LABEL_W_PT).abs() < 0.01);
        assert!((mb.y1 - LABEL_H_PT).abs() < 0.01);
        assert_eq!(resolve_page_rotate(&out_doc, out_page_id), 0);

        // Verify Form XObject is referenced cleanly in output page.
        let content = String::from_utf8(out_doc.get_page_content(out_page_id)).unwrap();
        assert!(content.contains("/Fm0 Do"));
    }

    #[test]
    fn transparent_png_and_jpeg_produce_4x6_pdf() {
        // Transparent black (0,0,0,0) paper background with opaque black 4x6 label + barcode.
        let mut rgba = image::RgbaImage::from_pixel(850, 1100, image::Rgba([0, 0, 0, 0]));
        let mut paint = |x0: u32, y0: u32, x1: u32, y1: u32| {
            for y in y0..y1 {
                for x in x0..x1 {
                    rgba.put_pixel(x, y, image::Rgba([0, 0, 0, 255]));
                }
            }
        };
        paint(60, 60, 460, 64);
        paint(60, 656, 460, 660);
        paint(60, 60, 64, 660);
        paint(456, 60, 460, 660);
        let mut x = 100u32;
        let mut i = 0usize;
        while x + 2 < 420 {
            let bw = if i.is_multiple_of(3) { 3 } else { 2 };
            let gw = if i.is_multiple_of(2) { 2 } else { 3 };
            paint(x, 480, (x + bw).min(420), 600);
            x += bw + gw;
            i += 1;
        }

        let mut png_bytes = Vec::new();
        rgba.write_to(
            &mut std::io::Cursor::new(&mut png_bytes),
            image::ImageFormat::Png,
        )
        .unwrap();

        let res = process_bytes(&png_bytes, &CropConfig::default()).expect("transparent png crop");
        assert_eq!(res.emitted_pages, 1);
        let out_doc = Document::load_mem(&res.pdf_bytes).expect("valid png pdf");
        assert_eq!(out_doc.get_pages().len(), 1);
        let pid = *out_doc.get_pages().values().next().unwrap();
        let mb = resolve_page_box(&out_doc, pid, b"MediaBox").expect("MediaBox");
        assert!((mb.x1 - LABEL_W_PT).abs() < 0.01);
        assert!((mb.y1 - LABEL_H_PT).abs() < 0.01);

        // Also test JPEG input path.
        let gray_bmp = rgba_on_white_to_gray(&rgba);
        let rgb = image::DynamicImage::ImageLuma8(
            image::GrayImage::from_raw(850, 1100, gray_bmp.pixels).unwrap(),
        )
        .to_rgb8();
        let mut jpg_bytes = Vec::new();
        rgb.write_to(
            &mut std::io::Cursor::new(&mut jpg_bytes),
            image::ImageFormat::Jpeg,
        )
        .unwrap();
        let jpg_res = process_bytes(&jpg_bytes, &CropConfig::default()).expect("jpeg crop");
        assert_eq!(jpg_res.emitted_pages, 1);
    }

    #[test]
    fn page_ranges_filter_selects_requested_pages_only() {
        let mut p1 = GrayBitmap::white(850, 1100);
        draw_rect(&mut p1, 60, 60, 460, 64, 0);
        draw_rect(&mut p1, 60, 656, 460, 660, 0);
        draw_rect(&mut p1, 60, 60, 64, 660, 0);
        draw_rect(&mut p1, 456, 60, 460, 660, 0);
        draw_barcode(&mut p1, 100, 480, 320, 120);
        let p2 = p1.clone();

        let all = process_raster_pages(
            &[(p1.clone(), 100.0), (p2.clone(), 100.0)],
            &CropConfig::default(),
        )
        .expect("both labels");
        assert_eq!(all.emitted_pages, 2);

        let only_p2 = process_raster_pages(
            &[(p1, 100.0), (p2, 100.0)],
            &CropConfig {
                page_ranges: Some(vec![2..=2]),
                ..CropConfig::default()
            },
        )
        .expect("page 2 only");
        assert_eq!(only_p2.emitted_pages, 1);
    }

    #[test]
    fn blank_document_returns_no_emittable_pages() {
        let blank = GrayBitmap::white(850, 1100);
        let err = process_raster_pages(&[(blank, 100.0)], &CropConfig::default()).unwrap_err();
        assert!(matches!(err, CropError::NoEmittablePages));
    }

    #[test]
    fn gs_end_to_end_crops_vector_rotated_and_annotated_pdfs_when_available() {
        let gs_ok = Command::new("gs")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !gs_ok {
            if std::env::var("LABEL_CROP_REQUIRE_GS").as_deref() == Ok("1") {
                panic!("LABEL_CROP_REQUIRE_GS=1 but gs is unavailable");
            }
            return;
        }

        // 1) 2-page US Letter PDF: page 1 has a vector 6x4 landscape label with real
        // barcode bars in the top half + dashed cut line; page 2 is empty prose.
        let mut p1_ops = String::from("0 0 0 rg 0 0 0 RG 2 w\n");
        p1_ops.push_str("90 450 432 288 re S\n");
        let mut bx = 140.0;
        let mut idx = 0usize;
        while bx + 2.0 < 470.0 {
            let bw = if idx.is_multiple_of(3) { 2.4 } else { 1.6 };
            let gw = if idx.is_multiple_of(2) { 1.6 } else { 2.4 };
            p1_ops.push_str(&format!("{bx:.2} 475 {bw:.2} 90 re f\n"));
            bx += bw + gw;
            idx += 1;
        }
        p1_ops.push_str("[8 6] 0 d 1 w 36 396 m 576 396 l S [] 0 d\n");

        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let c1 = doc.add_object(Stream::new(dictionary! {}, p1_ops.into_bytes()));
        let c2 = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 0 rg 60 700 400 8 re f 60 660 350 8 re f\n".to_vec(),
        ));
        let p1_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "CropBox" => vec![18.into(), 18.into(), 594.into(), 774.into()],
            "Contents" => c1,
        });
        let p2_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => c2,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![p1_id.into(), p2_id.into()],
                "Count" => 2,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut pdf_bytes = Vec::new();
        doc.save_to(&mut pdf_bytes).unwrap();

        let res = process_bytes(&pdf_bytes, &CropConfig::default()).expect("gs vector crop");
        assert_eq!(res.input_pages, 2);
        assert_eq!(res.emitted_pages, 1);
        let out_doc = Document::load_mem(&res.pdf_bytes).expect("output pdf");
        assert_eq!(out_doc.get_pages().len(), 1);

        let verify_tmp = TempDirGuard::new("label-crop-verify").unwrap();
        let verify_pdf = verify_tmp.path().join("cropped.pdf");
        fs::write(&verify_pdf, &res.pdf_bytes).unwrap();
        let out_bmp = render_pdf_page_with_gs(&verify_pdf, 1, 150).expect("render cropped output");
        assert!((590..=610).contains(&out_bmp.width), "w={}", out_bmp.width);
        assert!(
            (890..=910).contains(&out_bmp.height),
            "h={}",
            out_bmp.height
        );
        let out_dark = out_bmp.pixels.iter().filter(|&&v| v < 160).count();
        assert!(
            out_dark > 5000,
            "cropped output looks blank ({out_dark} dark px)"
        );

        // 2) /Rotate 90 PDF end-to-end through Ghostscript + vector crop + re-render.
        let mut rot_ops = String::from("0 0 0 rg 0 0 0 RG 2 w\n");
        rot_ops.push_str("80 180 288 432 re S\n");
        let mut by = 230.0;
        let mut bidx = 0usize;
        while by + 2.0 < 560.0 {
            let bw = if bidx.is_multiple_of(3) { 2.4 } else { 1.6 };
            let gw = if bidx.is_multiple_of(2) { 1.6 } else { 2.4 };
            rot_ops.push_str(&format!("120 {by:.2} 90 {bw:.2} re f\n"));
            by += bw + gw;
            bidx += 1;
        }
        let mut rot_doc = Document::with_version("1.5");
        let rot_pages_id = rot_doc.new_object_id();
        let rot_c1 = rot_doc.add_object(Stream::new(dictionary! {}, rot_ops.into_bytes()));
        let rot_p1 = rot_doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => rot_pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Rotate" => 90,
            "Contents" => rot_c1,
        });
        rot_doc.objects.insert(
            rot_pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![rot_p1.into()],
                "Count" => 1,
            }),
        );
        let rot_cat = rot_doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => rot_pages_id,
        });
        rot_doc.trailer.set("Root", rot_cat);
        let mut rot_pdf_bytes = Vec::new();
        rot_doc.save_to(&mut rot_pdf_bytes).unwrap();

        let rot_res =
            process_bytes(&rot_pdf_bytes, &CropConfig::default()).expect("rotated gs crop");
        assert_eq!(rot_res.emitted_pages, 1);
        let rot_verify_pdf = verify_tmp.path().join("rot-cropped.pdf");
        fs::write(&rot_verify_pdf, &rot_res.pdf_bytes).unwrap();
        let rot_bmp =
            render_pdf_page_with_gs(&rot_verify_pdf, 1, 150).expect("render rotated output");
        let rot_dark = rot_bmp.pixels.iter().filter(|&&v| v < 160).count();
        assert!(
            rot_dark > 5000,
            "rotated cropped output lost artwork ({rot_dark} dark px)"
        );

        // 3) Printable Print|NoView (/F 36) Stamp annotation carrying the entire barcode
        // inside /AP /N: production Ghostscript (-dPrinted=true) must render and preserve it.
        let mut ap_ops = String::from("0 0 0 rg 0 0 0 RG 2 w\n");
        ap_ops.push_str("2 2 428 284 re S\n");
        let mut ax = 50.0;
        let mut aidx = 0usize;
        while ax + 2.0 < 380.0 {
            let bw = if aidx.is_multiple_of(3) { 2.4 } else { 1.6 };
            let gw = if aidx.is_multiple_of(2) { 1.6 } else { 2.4 };
            ap_ops.push_str(&format!("{ax:.2} 25 {bw:.2} 90 re f\n"));
            ax += bw + gw;
            aidx += 1;
        }
        let mut ann_doc = Document::with_version("1.5");
        let ann_pages_id = ann_doc.new_object_id();
        let ann_c1 = ann_doc.add_object(Stream::new(dictionary! {}, b"".to_vec()));
        let ap_stream_id = ann_doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 432.into(), 288.into()],
            },
            ap_ops.into_bytes(),
        ));
        let annot_id = ann_doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Stamp",
            "F" => 36, // Print (4) | NoView (32)
            "Rect" => vec![90.into(), 450.into(), 522.into(), 738.into()],
            "AP" => dictionary! { "N" => ap_stream_id },
        });
        let ann_p1 = ann_doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => ann_pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Annots" => vec![annot_id.into()],
            "Contents" => ann_c1,
        });
        ann_doc.objects.insert(
            ann_pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![ann_p1.into()],
                "Count" => 1,
            }),
        );
        let ann_cat = ann_doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => ann_pages_id,
        });
        ann_doc.trailer.set("Root", ann_cat);
        let mut ann_pdf_bytes = Vec::new();
        ann_doc.save_to(&mut ann_pdf_bytes).unwrap();

        let ann_res =
            process_bytes(&ann_pdf_bytes, &CropConfig::default()).expect("annotated gs crop");
        assert_eq!(ann_res.emitted_pages, 1);
        let ann_verify_pdf = verify_tmp.path().join("ann-cropped.pdf");
        fs::write(&ann_verify_pdf, &ann_res.pdf_bytes).unwrap();
        let ann_bmp =
            render_pdf_page_with_gs(&ann_verify_pdf, 1, 150).expect("render annotated output");
        let ann_dark = ann_bmp.pixels.iter().filter(|&&v| v < 160).count();
        assert!(
            ann_dark > 5000,
            "annotated cropped output lost Print|NoView artwork ({ann_dark} dark px)"
        );
    }

    #[test]
    fn rejects_oversized_pdf_page_box_before_rasterizing() {
        // 200" x 200" page box at 150 DPI would be 30000x30000 px (~900 MB); must fail
        // budget validation inside process_pdf before spawning any external rasterizer.
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let c1 = doc.add_object(Stream::new(dictionary! {}, b"".to_vec()));
        let p1 = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 14_400.into(), 14_400.into()],
            "Contents" => c1,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![p1.into()],
                "Count" => 1,
            }),
        );
        let cat = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", cat);
        let mut pdf_bytes = Vec::new();
        doc.save_to(&mut pdf_bytes).unwrap();

        let err = process_pdf(&pdf_bytes, &CropConfig::default()).unwrap_err();
        assert!(
            matches!(err, CropError::Pdf(_)),
            "expected Pdf budget error, got {err:?}"
        );
    }

    #[test]
    fn rejects_oversized_pdf_user_unit_before_rasterizing() {
        // Standard US Letter MediaBox scaled by /UserUnit 20 -> 170"x220" (~840 MB at 150 DPI).
        let mut doc = Document::with_version("1.6");
        let pages_id = doc.new_object_id();
        let c1 = doc.add_object(Stream::new(dictionary! {}, b"".to_vec()));
        let uu_ref = doc.add_object(Object::Integer(20));
        let p1 = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "UserUnit" => uu_ref,
            "Contents" => c1,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![p1.into()],
                "Count" => 1,
            }),
        );
        let cat = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", cat);
        let mut pdf_bytes = Vec::new();
        doc.save_to(&mut pdf_bytes).unwrap();

        let err = process_pdf(&pdf_bytes, &CropConfig::default()).unwrap_err();
        assert!(
            matches!(err, CropError::Pdf(_)),
            "expected Pdf /UserUnit budget error, got {err:?}"
        );
    }

    #[test]
    fn resolves_indirect_crop_box_and_rotate_and_intersects_with_media_box() {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let c1 = doc.add_object(Stream::new(dictionary! {}, b"".to_vec()));
        let rot_ref = doc.add_object(Object::Integer(90));
        let x0_ref = doc.add_object(Object::Real(-50.0));
        let y0_ref = doc.add_object(Object::Integer(20));
        let x1_ref = doc.add_object(Object::Integer(700));
        let y1_ref = doc.add_object(Object::Real(820.0));
        let p1 = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "CropBox" => vec![x0_ref.into(), y0_ref.into(), x1_ref.into(), y1_ref.into()],
            "Rotate" => rot_ref,
            "Contents" => c1,
        });
        let p2 = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "CropBox" => vec![700.into(), 700.into(), 900.into(), 900.into()],
            "Contents" => c1,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![p1.into(), p2.into()],
                "Count" => 2,
            }),
        );
        let cat = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", cat);

        assert_eq!(resolve_page_rotate(&doc, p1), 90);
        let eff = effective_crop_box(&doc, p1).expect("intersected crop box");
        assert!((eff.x0 - 0.0).abs() < 1e-6);
        assert!((eff.y0 - 20.0).abs() < 1e-6);
        assert!((eff.x1 - 612.0).abs() < 1e-6);
        assert!((eff.y1 - 792.0).abs() < 1e-6);

        let err = effective_crop_box(&doc, p2).unwrap_err();
        assert!(matches!(err, CropError::Pdf(_)));
    }

    #[test]
    fn rejects_oversized_png_dimensions_before_allocating() {
        // Minimal valid PNG signature + IHDR declaring 12000x12000 (144M px > 64M cap).
        let mut png = Vec::from(&b"\x89PNG\r\n\x1a\n"[..]);
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&12_000u32.to_be_bytes());
        ihdr.extend_from_slice(&12_000u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 0, 0, 0, 0]); // 8-bit grayscale
        png.extend_from_slice(&(ihdr.len() as u32).to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&ihdr);
        png.extend_from_slice(&0u32.to_be_bytes()); // dummy CRC (dimensions read before decode)
        let err = process_bytes(&png, &CropConfig::default()).unwrap_err();
        assert!(matches!(err, CropError::Image(_)));
    }

    #[test]
    fn decodes_16bit_grayscale_png_directly_without_rgba_buffer() {
        let img = image::ImageBuffer::<image::Luma<u16>, Vec<u16>>::from_fn(4, 2, |x, y| {
            image::Luma([(x as u16 * 16_384) + (y as u16 * 8_192)])
        });
        let mut png_bytes = Vec::new();
        DynamicImage::ImageLuma16(img)
            .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .expect("encode 16-bit png");
        let gray = decode_bounded_image_to_gray(&png_bytes).expect("decode 16-bit png");
        assert_eq!((gray.width, gray.height), (4, 2));
        assert_eq!(gray.pixels[0], 0);
        assert!(gray.pixels[3] > 180);
    }

    #[test]
    fn rejects_pdf_content_stream_exceeding_decompressed_limit() {
        // Compress a >16 MiB content stream (tiny compressed payload, huge expansion) and
        // confirm crop_pdf_with_rendered_pages fails cleanly via get_page_content_with_limit.
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let mut stream = Stream::new(
            dictionary! {},
            vec![b' '; MAX_PDF_PAGE_CONTENT_BYTES + 1024],
        );
        stream.compress().expect("compress content bomb");
        let content_id = doc.add_object(stream);
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let cat_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", cat_id);
        let mut pdf_bytes = Vec::new();
        doc.save_to(&mut pdf_bytes).unwrap();

        let mut rendered = GrayBitmap::white(850, 1100);
        draw_rect(&mut rendered, 125, 80, 725, 84, 0);
        draw_rect(&mut rendered, 125, 476, 725, 480, 0);
        draw_rect(&mut rendered, 125, 80, 129, 480, 0);
        draw_rect(&mut rendered, 721, 80, 725, 480, 0);
        draw_barcode(&mut rendered, 200, 300, 440, 120);

        let err = crop_pdf_with_rendered_pages(
            &pdf_bytes,
            &[rendered],
            &CropConfig {
                detect_dpi: 100,
                ..CropConfig::default()
            },
        )
        .unwrap_err();
        assert!(
            matches!(err, CropError::Pdf(ref msg) if msg.contains("page content stream")),
            "expected content-stream error, got {err:?}"
        );
    }

    #[test]
    fn printable_annots_page_falls_back_to_raster_image_xobject() {
        // Build a 1-page PDF with a printable Stamp annotation (flags=4).
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let content_id = doc.add_object(Stream::new(dictionary! {}, b"".to_vec()));
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Stamp",
            "F" => 4,
            "Rect" => vec![72.into(), 450.into(), 504.into(), 738.into()],
        });
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Annots" => vec![annot_id.into()],
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let cat_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", cat_id);
        let mut pdf_bytes = Vec::new();
        doc.save_to(&mut pdf_bytes).unwrap();

        let mut rendered = GrayBitmap::white(850, 1100);
        draw_rect(&mut rendered, 125, 80, 725, 84, 0);
        draw_rect(&mut rendered, 125, 476, 725, 480, 0);
        draw_rect(&mut rendered, 125, 80, 129, 480, 0);
        draw_rect(&mut rendered, 721, 80, 725, 480, 0);
        draw_barcode(&mut rendered, 200, 300, 440, 120);

        let res = crop_pdf_with_rendered_pages(
            &pdf_bytes,
            &[rendered],
            &CropConfig {
                detect_dpi: 100,
                ..CropConfig::default()
            },
        )
        .expect("annotated pdf raster fallback");
        assert_eq!(res.emitted_pages, 1);
        let out_doc = Document::load_mem(&res.pdf_bytes).expect("valid output");
        let out_pid = *out_doc.get_pages().values().next().unwrap();
        let content = String::from_utf8(out_doc.get_page_content(out_pid)).unwrap();
        assert!(
            content.contains("/Im0 Do"),
            "annotated page must use Image XObject fallback, got: {content}"
        );
    }
}
