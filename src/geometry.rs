//! Pure-Rust shipping-label geometry engine for US Letter / A4 / 4x6 inputs.
//!
//! Operates on 8-bit grayscale bitmaps (`0 = black`, `255 = white`) to:
//! 1. Suppress full-span dashed/solid cut lines and scissor icons.
//! 2. Segment multi-panel pages (such as Amazon US return labels on 8.5x11") into
//!    candidate regions via horizontal and vertical whitespace valleys.
//! 3. Score candidates using a contiguous barcode subspan + persistence detector
//!    plus an outer-frame border check so prose-only instruction pages are skipped.
//! 4. Map visual upright crop rectangles back to unrotated PDF user space across
//!    any `/Rotate` (`0/90/180/270`) and `/CropBox` offset, and compute the exact
//!    PDF affine matrix (`cm`) placing the cropped label onto a `4x6"` (`288x432 pt`) page.

use std::collections::HashSet;

/// Target thermal label size in PDF points (1 inch = 72 pt): 4" x 6".
pub const LABEL_W_PT: f64 = 288.0;
pub const LABEL_H_PT: f64 = 432.0;

/// Pixel intensity strictly below this value counts as ink.
/// Darker cutoff (160) keeps narrow white gaps between thermal barcode bars clean.
const INK_THRESHOLD: u8 = 160;

/// Owned 8-bit grayscale bitmap (`0 = black`, `255 = white`), row-major.
#[derive(Debug, Clone)]
pub struct GrayBitmap {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
}

impl GrayBitmap {
    pub fn white(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            pixels: vec![255u8; width * height],
        }
    }

    #[inline]
    pub fn get(&self, x: usize, y: usize) -> u8 {
        self.pixels[y * self.width + x]
    }

    #[inline]
    pub fn is_ink(&self, x: usize, y: usize) -> bool {
        self.pixels[y * self.width + x] < INK_THRESHOLD
    }

    #[inline]
    pub fn set(&mut self, x: usize, y: usize, val: u8) {
        self.pixels[y * self.width + x] = val;
    }

    pub fn crop(&self, x0: usize, y0: usize, x1: usize, y1: usize) -> Self {
        let x0 = x0.min(self.width);
        let y0 = y0.min(self.height);
        let x1 = x1.clamp(x0, self.width);
        let y1 = y1.clamp(y0, self.height);
        let w = x1 - x0;
        let h = y1 - y0;
        let mut pixels = Vec::with_capacity(w * h);
        for y in y0..y1 {
            let row_start = y * self.width + x0;
            pixels.extend_from_slice(&self.pixels[row_start..row_start + w]);
        }
        Self {
            width: w,
            height: h,
            pixels,
        }
    }

    /// Rotate bitmap 90 degrees clockwise.
    pub fn rotate_90_cw(&self) -> Self {
        let new_w = self.height;
        let new_h = self.width;
        let mut pixels = vec![255u8; new_w * new_h];
        for y in 0..self.height {
            let src_row = y * self.width;
            let dst_x = self.height - 1 - y;
            for x in 0..self.width {
                let dst_y = x;
                pixels[dst_y * new_w + dst_x] = self.pixels[src_row + x];
            }
        }
        Self {
            width: new_w,
            height: new_h,
            pixels,
        }
    }
}

/// Rectangle in pixel coordinates `[x0, x1) x [y0, y1)` with top-left origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PixelRect {
    pub x0: usize,
    pub y0: usize,
    pub x1: usize,
    pub y1: usize,
}

impl PixelRect {
    pub fn width(&self) -> usize {
        self.x1.saturating_sub(self.x0)
    }

    pub fn height(&self) -> usize {
        self.y1.saturating_sub(self.y0)
    }

    pub fn area(&self) -> usize {
        self.width() * self.height()
    }
}

/// Rectangle in floating-point coordinates (PDF points).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PdfRect {
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageKind {
    /// Page is already roughly 4x6" (either portrait or landscape).
    AlreadyLabel,
    /// High-confidence shipping label cropped out of a larger sheet.
    Label,
    /// Whole-content fallback when no multi-panel label was isolated but barcode ink exists.
    FallbackFit,
    /// Blank or prose-only instructions/receipt page.
    Skip,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PageDecision {
    pub page_index: usize,
    pub kind: PageKind,
    /// Crop rectangle in visual bitmap pixel coordinates (`None` when `Skip`).
    pub crop: Option<PixelRect>,
    /// True if the cropped label is wider than tall and should rotate 90° CW for portrait 4x6.
    pub rotate_90: bool,
    pub score: f64,
    pub barcode_strength: f64,
}

/// True when a page's physical dimensions in inches are already roughly 4x6 (portrait or landscape).
pub fn is_already_4x6_inches(w_in: f64, h_in: f64) -> bool {
    let short = w_in.min(h_in);
    let long = w_in.max(h_in);
    (3.5..=4.5).contains(&short) && (5.2..=6.6).contains(&long)
}

/// Compute tight ink bounding box inside `region`.
pub fn content_bbox(bmp: &GrayBitmap, region: PixelRect) -> Option<PixelRect> {
    let x0 = region.x0.min(bmp.width);
    let y0 = region.y0.min(bmp.height);
    let x1 = region.x1.min(bmp.width);
    let y1 = region.y1.min(bmp.height);

    let mut min_x = x1;
    let mut min_y = y1;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut found = false;

    for y in y0..y1 {
        let row = &bmp.pixels[y * bmp.width..y * bmp.width + bmp.width];
        for (x, &v) in row.iter().enumerate().take(x1).skip(x0) {
            if v < INK_THRESHOLD {
                found = true;
                if x < min_x {
                    min_x = x;
                }
                if x > max_x {
                    max_x = x;
                }
                if y < min_y {
                    min_y = y;
                }
                if y > max_y {
                    max_y = y;
                }
            }
        }
    }

    if !found {
        return None;
    }

    Some(PixelRect {
        x0: min_x,
        y0: min_y,
        x1: max_x + 1,
        y1: max_y + 1,
    })
}

/// Return a copy of `bmp` with thin, wide horizontal or vertical dashed/solid cut lines
/// (and small scissor marks along them) whitened so valley segmentation splits cleanly.
fn suppress_cut_lines(bmp: &GrayBitmap, dpi: f64) -> GrayBitmap {
    let mut out = bmp.clone();
    let w = bmp.width;
    let h = bmp.height;
    let band_max = ((0.12 * dpi).round() as usize).max(3);
    let pad = ((0.10 * dpi).round() as usize).max(2);

    // Horizontal cut-line bands: narrow height, ink spanning >= 55% of width,
    // mostly isolated by clean whitespace above and below.
    let mut row_span = vec![0usize; h];
    let mut row_ink = vec![0usize; h];
    for y in 0..h {
        let row = &bmp.pixels[y * w..(y + 1) * w];
        let mut first = None;
        let mut last = 0usize;
        let mut count = 0usize;
        for (x, &v) in row.iter().enumerate() {
            if v < INK_THRESHOLD {
                if first.is_none() {
                    first = Some(x);
                }
                last = x;
                count += 1;
            }
        }
        if let Some(f) = first {
            row_span[y] = last - f + 1;
            row_ink[y] = count;
        }
    }

    let mut y = 0;
    while y < h {
        if row_ink[y] == 0 {
            y += 1;
            continue;
        }
        let start = y;
        while y < h && row_ink[y] > 0 {
            y += 1;
        }
        let end = y;
        let band_h = end - start;
        let max_span = row_span[start..end].iter().copied().max().unwrap_or(0);
        if band_h <= band_max && (max_span as f64) >= 0.55 * (w as f64) {
            // Check whitespace clearance above and below this thin wide band.
            let above_clear = start >= pad
                && row_ink[start - pad..start]
                    .iter()
                    .all(|&c| (c as f64) < 0.02 * (w as f64));
            let below_clear = end + pad <= h
                && row_ink[end..end + pad]
                    .iter()
                    .all(|&c| (c as f64) < 0.02 * (w as f64));
            if above_clear && below_clear && is_horizontal_cut_rule(&out, start, end, max_span, dpi)
            {
                for ry in start..end {
                    out.pixels[ry * w..(ry + 1) * w].fill(255);
                }
            }
        }
    }

    // Vertical cut-line bands (same heuristic along columns).
    let mut col_span = vec![0usize; w];
    let mut col_ink = vec![0usize; w];
    for x in 0..w {
        let mut first = None;
        let mut last = 0usize;
        let mut count = 0usize;
        for y in 0..h {
            if out.pixels[y * w + x] < INK_THRESHOLD {
                if first.is_none() {
                    first = Some(y);
                }
                last = y;
                count += 1;
            }
        }
        if let Some(f) = first {
            col_span[x] = last - f + 1;
            col_ink[x] = count;
        }
    }

    let mut x = 0;
    while x < w {
        if col_ink[x] == 0 {
            x += 1;
            continue;
        }
        let start = x;
        while x < w && col_ink[x] > 0 {
            x += 1;
        }
        let end = x;
        let band_w = end - start;
        let max_span = col_span[start..end].iter().copied().max().unwrap_or(0);
        if band_w <= band_max && (max_span as f64) >= 0.55 * (h as f64) {
            let left_clear = start >= pad
                && col_ink[start - pad..start]
                    .iter()
                    .all(|&c| (c as f64) < 0.02 * (h as f64));
            let right_clear = end + pad <= w
                && col_ink[end..end + pad]
                    .iter()
                    .all(|&c| (c as f64) < 0.02 * (h as f64));
            if left_clear && right_clear && is_vertical_cut_rule(&out, start, end, max_span, dpi) {
                for ry in 0..h {
                    for rx in start..end {
                        out.pixels[ry * w + rx] = 255;
                    }
                }
            }
        }
    }

    out
}

/// Verify a thin horizontal band `start..end` looks like a solid or dashed cut rule
/// (single thin aligned stroke along >= 85% of inked columns) rather than a line of text.
fn is_horizontal_cut_rule(
    bmp: &GrayBitmap,
    start: usize,
    end: usize,
    span: usize,
    dpi: f64,
) -> bool {
    let w = bmp.width;
    let max_stroke = ((0.045 * dpi).round() as usize).clamp(3, 6);
    let center_tol = ((0.025 * dpi).round() as isize).max(2);
    let mut inked_cols = 0usize;
    let mut single_run_centers = Vec::new();

    for x in 0..w {
        let mut runs = 0usize;
        let mut in_run = false;
        let mut run_start = 0usize;
        let mut run_end = 0usize;
        for y in start..end {
            let ink = bmp.pixels[y * w + x] < INK_THRESHOLD;
            if ink && !in_run {
                runs += 1;
                in_run = true;
                run_start = y;
                run_end = y;
            } else if ink {
                run_end = y;
            } else {
                in_run = false;
            }
        }
        if runs > 0 {
            inked_cols += 1;
            if runs == 1 && (run_end - run_start + 1) <= max_stroke {
                single_run_centers.push((run_start + run_end) as isize);
            }
        }
    }

    if inked_cols == 0 || (inked_cols as f64) < 0.25 * (span.max(1) as f64) {
        return false;
    }
    if single_run_centers.is_empty() {
        return false;
    }
    single_run_centers.sort_unstable();
    let median_2y = single_run_centers[single_run_centers.len() / 2];
    let aligned = single_run_centers
        .iter()
        .filter(|&&c2| (c2 - median_2y).abs() <= center_tol * 2)
        .count();
    (aligned as f64) / (inked_cols as f64) >= 0.85
}

/// Verify a thin vertical band `start..end` looks like a solid or dashed cut rule.
fn is_vertical_cut_rule(bmp: &GrayBitmap, start: usize, end: usize, span: usize, dpi: f64) -> bool {
    let w = bmp.width;
    let h = bmp.height;
    let max_stroke = ((0.045 * dpi).round() as usize).clamp(3, 6);
    let center_tol = ((0.025 * dpi).round() as isize).max(2);
    let mut inked_rows = 0usize;
    let mut single_run_centers = Vec::new();

    for y in 0..h {
        let row = y * w;
        let mut runs = 0usize;
        let mut in_run = false;
        let mut run_start = 0usize;
        let mut run_end = 0usize;
        for x in start..end {
            let ink = bmp.pixels[row + x] < INK_THRESHOLD;
            if ink && !in_run {
                runs += 1;
                in_run = true;
                run_start = x;
                run_end = x;
            } else if ink {
                run_end = x;
            } else {
                in_run = false;
            }
        }
        if runs > 0 {
            inked_rows += 1;
            if runs == 1 && (run_end - run_start + 1) <= max_stroke {
                single_run_centers.push((run_start + run_end) as isize);
            }
        }
    }

    if inked_rows == 0 || (inked_rows as f64) < 0.25 * (span.max(1) as f64) {
        return false;
    }
    if single_run_centers.is_empty() {
        return false;
    }
    single_run_centers.sort_unstable();
    let median_2x = single_run_centers[single_run_centers.len() / 2];
    let aligned = single_run_centers
        .iter()
        .filter(|&&c2| (c2 - median_2x).abs() <= center_tol * 2)
        .count();
    (aligned as f64) / (inked_rows as f64) >= 0.85
}

/// Split `region` recursively along horizontal and vertical whitespace valleys
/// at least `min_gap` pixels wide.
fn split_region(
    bmp: &GrayBitmap,
    region: PixelRect,
    min_gap: usize,
    max_internal_gap: usize,
    depth: usize,
    out: &mut Vec<PixelRect>,
) {
    let Some(tight) = content_bbox(bmp, region) else {
        return;
    };
    if depth >= 3 {
        out.push(tight);
        return;
    }

    let w = tight.width();
    let h = tight.height();
    let row_noise = ((w as f64) * 0.004) as usize;
    let col_noise = ((h as f64) * 0.004) as usize;

    // Try horizontal split first.
    let mut h_splits = Vec::new();
    let mut gap_start: Option<usize> = None;
    for y in tight.y0..tight.y1 {
        let row = &bmp.pixels[y * bmp.width..y * bmp.width + bmp.width];
        let ink = row[tight.x0..tight.x1]
            .iter()
            .filter(|&&v| v < INK_THRESHOLD)
            .count();
        if ink <= row_noise {
            if gap_start.is_none() {
                gap_start = Some(y);
            }
        } else if let Some(gs) = gap_start.take()
            && y - gs >= min_gap
            && gs > tight.y0
            && y < tight.y1
        {
            h_splits.push((gs, y));
        }
    }

    if !h_splits.is_empty() {
        // Keep intermediate parent bbox only when every internal gap stays within
        // `max_internal_gap`, so borderless labels stay intact without reattaching
        // distant instructions across rejected gaps.
        if depth > 0 && h_splits.iter().all(|&(gs, ge)| ge - gs <= max_internal_gap) {
            out.push(tight);
        }
        let mut prev_y = tight.y0;
        for (gs, ge) in h_splits {
            split_region(
                bmp,
                PixelRect {
                    x0: tight.x0,
                    y0: prev_y,
                    x1: tight.x1,
                    y1: gs,
                },
                min_gap,
                max_internal_gap,
                depth + 1,
                out,
            );
            prev_y = ge;
        }
        split_region(
            bmp,
            PixelRect {
                x0: tight.x0,
                y0: prev_y,
                x1: tight.x1,
                y1: tight.y1,
            },
            min_gap,
            max_internal_gap,
            depth + 1,
            out,
        );
        return;
    }

    // Try vertical split next.
    let mut v_splits = Vec::new();
    let mut v_gap_start: Option<usize> = None;
    for x in tight.x0..tight.x1 {
        let mut ink = 0usize;
        for y in tight.y0..tight.y1 {
            if bmp.pixels[y * bmp.width + x] < INK_THRESHOLD {
                ink += 1;
            }
        }
        if ink <= col_noise {
            if v_gap_start.is_none() {
                v_gap_start = Some(x);
            }
        } else if let Some(gs) = v_gap_start.take()
            && x - gs >= min_gap
            && gs > tight.x0
            && x < tight.x1
        {
            v_splits.push((gs, x));
        }
    }

    if !v_splits.is_empty() {
        if depth > 0 && v_splits.iter().all(|&(gs, ge)| ge - gs <= max_internal_gap) {
            out.push(tight);
        }
        let mut prev_x = tight.x0;
        for (gs, ge) in v_splits {
            split_region(
                bmp,
                PixelRect {
                    x0: prev_x,
                    y0: tight.y0,
                    x1: gs,
                    y1: tight.y1,
                },
                min_gap,
                max_internal_gap,
                depth + 1,
                out,
            );
            prev_x = ge;
        }
        split_region(
            bmp,
            PixelRect {
                x0: prev_x,
                y0: tight.y0,
                x1: tight.x1,
                y1: tight.y1,
            },
            min_gap,
            max_internal_gap,
            depth + 1,
            out,
        );
        return;
    }

    out.push(tight);
}

/// Segment page into candidate content panels after cut-line suppression.
pub fn segment_panels(bmp: &GrayBitmap, dpi: f64) -> Vec<PixelRect> {
    const MAX_BASE_PANELS: usize = 32;
    const MAX_CANDIDATE_PANELS: usize = 64;

    let cleaned = suppress_cut_lines(bmp, dpi);
    let full = PixelRect {
        x0: 0,
        y0: 0,
        x1: bmp.width,
        y1: bmp.height,
    };
    let min_gap = ((0.22 * dpi).round() as usize).max(8);
    let max_internal_gap = (0.95 * dpi).round() as usize;
    let mut raw_panels = Vec::new();
    split_region(
        &cleaned,
        full,
        min_gap,
        max_internal_gap,
        0,
        &mut raw_panels,
    );

    // Drop tiny specks before merging so noisy scans cannot trigger quadratic blowup,
    // while keeping narrow text lines/rules in either orientation (>= 0.45" long, >= 3 px thick).
    let min_band_long = ((0.45 * dpi).round() as usize).max(16);
    let min_band_short = 3usize;
    let mut seen = HashSet::with_capacity(raw_panels.len().min(MAX_CANDIDATE_PANELS));
    let mut base: Vec<PixelRect> = Vec::new();
    for p in raw_panels {
        if p.width().max(p.height()) >= min_band_long
            && p.width().min(p.height()) >= min_band_short
            && seen.insert(p)
        {
            base.push(p);
        }
    }
    if base.len() > MAX_BASE_PANELS {
        base.sort_by_key(|p| std::cmp::Reverse(p.area()));
        base.truncate(MAX_BASE_PANELS);
        seen.clear();
        seen.extend(base.iter().copied());
    }

    // Merge contiguous runs of neighboring aligned bands along both axes (e.g., upright
    // address headers above a barcode frame or 90°-rotated address lines beside a barcode
    // frame separated by <= 0.95", stopping cleanly before distant return instructions).
    let merge_axis = |panels: &mut Vec<PixelRect>,
                      seen: &mut HashSet<PixelRect>,
                      horizontal: bool,
                      cap: usize| {
        if seen.len() >= cap {
            return;
        }
        if horizontal {
            panels.sort_by_key(|p| (p.x0, p.y0));
        } else {
            panels.sort_by_key(|p| (p.y0, p.x0));
        }
        let mut merged = Vec::new();
        'merge: for i in 0..panels.len() {
            let mut acc = panels[i];
            for &b in &panels[(i + 1)..] {
                let (gap, overlap, min_span) = if horizontal {
                    let g = b.x0.saturating_sub(acc.x1);
                    let ov = acc.y1.min(b.y1).saturating_sub(acc.y0.max(b.y0));
                    (g, ov, acc.height().min(b.height()).max(1))
                } else {
                    let g = b.y0.saturating_sub(acc.y1);
                    let ov = acc.x1.min(b.x1).saturating_sub(acc.x0.max(b.x0));
                    (g, ov, acc.width().min(b.width()).max(1))
                };
                if gap > max_internal_gap {
                    break;
                }
                if (overlap as f64) < 0.35 * (min_span as f64) {
                    continue;
                }
                acc = PixelRect {
                    x0: acc.x0.min(b.x0),
                    y0: acc.y0.min(b.y0),
                    x1: acc.x1.max(b.x1),
                    y1: acc.y1.max(b.y1),
                };
                if seen.insert(acc) {
                    merged.push(acc);
                    if seen.len() >= cap {
                        break 'merge;
                    }
                }
            }
        }
        panels.extend(merged);
    };
    let vertical_cap = seen.len() + MAX_CANDIDATE_PANELS.saturating_sub(seen.len()) / 2;
    merge_axis(&mut base, &mut seen, false, vertical_cap);
    merge_axis(&mut base, &mut seen, true, MAX_CANDIDATE_PANELS);

    // Drop panels too small to be a standalone shipping label.
    let min_dim = ((0.8 * dpi).round() as usize).max(20);
    base.retain(|p| p.width() >= min_dim && p.height() >= min_dim);
    base
}

/// Detect whether a single 1D boolean scanline contains a tight contiguous barcode bar-group.
///
/// Requires a contiguous span of alternating black/white bars with no internal white gap
/// wider than `max_gap` (`~0.10 * dpi`), at least 20 black/white transitions, ink ratio
/// between `0.25` and `0.82`, and minimum physical length `min_span` (`~0.6 * dpi`).
/// Returns `Some((start, end, transitions))` for the best qualifying bar-group on this line.
fn find_barcode_subspan(line: &[bool], dpi: f64) -> Option<(usize, usize, usize)> {
    let max_gap = ((0.10 * dpi).round() as usize).max(4);
    let min_span = ((0.60 * dpi).round() as usize).max(24);
    let n = line.len();

    let mut best: Option<(usize, usize, usize)> = None;
    let mut i = 0;

    while i < n {
        if !line[i] {
            i += 1;
            continue;
        }
        let group_start = i;
        let mut group_end = i;
        let mut transitions = 0usize;
        let mut ink_count = 0usize;
        let mut prev = true;
        let mut white_run = 0usize;

        while i < n {
            let cur = line[i];
            if cur {
                if !prev {
                    transitions += 1;
                }
                white_run = 0;
                group_end = i + 1;
                ink_count += 1;
            } else {
                if prev {
                    transitions += 1;
                }
                white_run += 1;
                if white_run > max_gap {
                    break;
                }
            }
            prev = cur;
            i += 1;
        }

        // Trim trailing transition into the breaking white run.
        let span = group_end.saturating_sub(group_start);
        if span >= min_span && transitions >= 20 {
            let ratio = (ink_count as f64) / (span as f64);
            if (0.25..=0.82).contains(&ratio) {
                let better = match best {
                    None => true,
                    Some((_, _, best_t)) => transitions > best_t,
                };
                if better {
                    best = Some((group_start, group_end, transitions));
                }
            }
        }
    }

    best
}

/// Measure 1D/2D barcode strength in `region` (`0.0` = none, `>= 1.0` = strong barcode).
///
/// Checks both horizontal scanlines (vertical-bar barcodes) and vertical scanlines
/// (horizontal-bar / rotated barcodes) and requires overlapping subspans to persist
/// across at least `max(6, 0.15 * dpi)` consecutive rows/columns, which cleanly
/// separates real shipping barcodes from lines of prose text.
pub fn detect_barcode_strength(bmp: &GrayBitmap, region: PixelRect, dpi: f64) -> f64 {
    let min_persist = ((0.15 * dpi).round() as usize).max(6);
    let mut best_strength = 0.0f64;

    // Horizontal scanlines (vertical bars).
    let mut line = Vec::with_capacity(region.width());
    let mut streak = 0usize;
    let mut prev_span: Option<(usize, usize)> = None;
    let mut max_streak = 0usize;
    let mut peak_transitions = 0usize;

    for y in region.y0..region.y1 {
        line.clear();
        let row = &bmp.pixels[y * bmp.width..y * bmp.width + bmp.width];
        for &v in &row[region.x0..region.x1] {
            line.push(v < INK_THRESHOLD);
        }
        if let Some((s, e, t)) = find_barcode_subspan(&line, dpi) {
            let overlaps = prev_span.is_some_and(|(ps, pe)| {
                let ov = pe.min(e).saturating_sub(ps.max(s));
                let union = pe.max(e).saturating_sub(ps.min(s)).max(1);
                (ov as f64) / (union as f64) >= 0.6
            });
            if overlaps {
                streak += 1;
            } else {
                streak = 1;
            }
            prev_span = Some((s, e));
            if streak > max_streak {
                max_streak = streak;
                peak_transitions = peak_transitions.max(t);
            }
        } else {
            streak = 0;
            prev_span = None;
        }
    }
    if max_streak >= min_persist {
        let strength = (max_streak as f64 / min_persist as f64).min(3.0)
            * ((peak_transitions as f64) / 28.0).clamp(0.6, 2.0);
        best_strength = best_strength.max(strength);
    }

    // Vertical scanlines (horizontal bars / rotated barcode).
    let mut col = Vec::with_capacity(region.height());
    streak = 0;
    prev_span = None;
    max_streak = 0;
    peak_transitions = 0;

    for x in region.x0..region.x1 {
        col.clear();
        for y in region.y0..region.y1 {
            col.push(bmp.pixels[y * bmp.width + x] < INK_THRESHOLD);
        }
        if let Some((s, e, t)) = find_barcode_subspan(&col, dpi) {
            let overlaps = prev_span.is_some_and(|(ps, pe)| {
                let ov = pe.min(e).saturating_sub(ps.max(s));
                let union = pe.max(e).saturating_sub(ps.min(s)).max(1);
                (ov as f64) / (union as f64) >= 0.6
            });
            if overlaps {
                streak += 1;
            } else {
                streak = 1;
            }
            prev_span = Some((s, e));
            if streak > max_streak {
                max_streak = streak;
                peak_transitions = peak_transitions.max(t);
            }
        } else {
            streak = 0;
            prev_span = None;
        }
    }
    if max_streak >= min_persist {
        let strength = (max_streak as f64 / min_persist as f64).min(3.0)
            * ((peak_transitions as f64) / 28.0).clamp(0.6, 2.0);
        best_strength = best_strength.max(strength);
    }

    best_strength
}

/// True when `region` has a dark outer frame border on at least 3 of its 4 edges
/// (catches framed shipping labels even if a barcode is low-contrast or QR-only).
pub fn has_frame_border(bmp: &GrayBitmap, region: PixelRect) -> bool {
    let w = region.width();
    let h = region.height();
    if w < 40 || h < 40 {
        return false;
    }
    let band = 4usize.min(w / 10).min(h / 10).max(1);

    let edge_ink_ratio_h = |y_start: usize, y_end: usize| -> f64 {
        let mut covered = 0usize;
        for x in region.x0..region.x1 {
            if (y_start..y_end).any(|y| bmp.is_ink(x, y)) {
                covered += 1;
            }
        }
        covered as f64 / w as f64
    };

    let edge_ink_ratio_v = |x_start: usize, x_end: usize| -> f64 {
        let mut covered = 0usize;
        for y in region.y0..region.y1 {
            if (x_start..x_end).any(|x| bmp.is_ink(x, y)) {
                covered += 1;
            }
        }
        covered as f64 / h as f64
    };

    let mut solid_edges = 0usize;
    if edge_ink_ratio_h(region.y0, region.y0 + band) >= 0.70 {
        solid_edges += 1;
    }
    if edge_ink_ratio_h(region.y1 - band, region.y1) >= 0.70 {
        solid_edges += 1;
    }
    if edge_ink_ratio_v(region.x0, region.x0 + band) >= 0.70 {
        solid_edges += 1;
    }
    if edge_ink_ratio_v(region.x1 - band, region.x1) >= 0.70 {
        solid_edges += 1;
    }
    solid_edges >= 3
}

/// Analyze a single rendered page and classify it (`AlreadyLabel`, `Label`, `FallbackFit`, `Skip`).
pub fn analyze_page(bmp: &GrayBitmap, dpi: f64, page_index: usize) -> PageDecision {
    let full = PixelRect {
        x0: 0,
        y0: 0,
        x1: bmp.width,
        y1: bmp.height,
    };
    let Some(whole_bbox) = content_bbox(bmp, full) else {
        return PageDecision {
            page_index,
            kind: PageKind::Skip,
            crop: None,
            rotate_90: false,
            score: 0.0,
            barcode_strength: 0.0,
        };
    };

    let w_in = bmp.width as f64 / dpi;
    let h_in = bmp.height as f64 / dpi;
    if is_already_4x6_inches(w_in, h_in) {
        return PageDecision {
            page_index,
            kind: PageKind::AlreadyLabel,
            crop: Some(full),
            rotate_90: bmp.width > bmp.height,
            score: 100.0,
            barcode_strength: 1.0,
        };
    }

    let panels = segment_panels(bmp, dpi);
    let page_area = (bmp.width * bmp.height).max(1) as f64;
    let mut candidates: Vec<(PixelRect, f64, f64)> = Vec::new();

    for panel in panels {
        let pw_in = panel.width() as f64 / dpi;
        let ph_in = panel.height() as f64 / dpi;
        let short_in = pw_in.min(ph_in);
        let long_in = pw_in.max(ph_in);
        let aspect = long_in / short_in.max(0.01);

        // Shipping labels on Letter/A4 sheets sit roughly between 2.0"x3.0" and 5.6"x7.8"
        // (larger full-sheet spans fall through to FallbackFit only if no clean label exists).
        if !(2.0..=5.6).contains(&short_in)
            || !(3.0..=7.8).contains(&long_in)
            || !(1.05..=2.45).contains(&aspect)
        {
            continue;
        }

        let barcode = detect_barcode_strength(bmp, panel, dpi);
        let framed = has_frame_border(bmp, panel);

        // Always require real barcode evidence so bordered prose/instruction boxes cannot
        // impersonate shipping labels; framed labels allow a slightly lower barcode floor.
        let min_barcode = if framed { 0.45 } else { 0.65 };
        if barcode < min_barcode {
            continue;
        }

        // Aspect closeness to 4x6 (1.5) and area closeness to a 4x6 label (24 sq in).
        let aspect_bonus = (1.5 - (aspect - 1.5).abs() * 1.5).max(0.0);
        let area_sq_in = pw_in * ph_in;
        let size_bonus = (2.0 - ((area_sq_in - 24.0).abs() / 16.0)).max(0.0);
        let frame_bonus = if framed { 1.5 } else { 0.0 };
        let barcode_bonus = barcode * 3.0;
        let coverage_pen = if (panel.area() as f64 / page_area) > 0.85 {
            -1.0
        } else {
            0.0
        };
        let score = barcode_bonus + frame_bonus + aspect_bonus + size_bonus + coverage_pen;
        candidates.push((panel, score, barcode));
    }

    // Prefer an encompassing valid shipping-label candidate over a strictly nested barcode
    // subpanel (e.g., framed barcode block below unframed address text) so address headers
    // are not clipped off just because only the barcode box carries a border.
    let slack = ((0.05 * dpi).round() as usize).max(4);
    let best = candidates
        .iter()
        .copied()
        .filter(|&(inner, _, inner_bc)| {
            !candidates.iter().any(|&(outer, _, outer_bc)| {
                let contains = outer.x0 <= inner.x0.saturating_add(slack)
                    && outer.y0 <= inner.y0.saturating_add(slack)
                    && outer.x1.saturating_add(slack) >= inner.x1
                    && outer.y1.saturating_add(slack) >= inner.y1;
                if !contains || (outer.area() as f64) < 1.2 * (inner.area() as f64) {
                    return false;
                }
                if outer_bc < 0.85 * inner_bc {
                    return false;
                }
                let ow = outer.width() as f64 / dpi;
                let oh = outer.height() as f64 / dpi;
                let oshort = ow.min(oh);
                let olong = ow.max(oh);
                let oaspect = olong / oshort.max(0.01);
                oshort <= 5.2 && olong <= 7.0 && (1.1..=2.1).contains(&oaspect)
            })
        })
        .max_by(|a, b| a.1.total_cmp(&b.1));

    if let Some((crop, score, barcode)) = best {
        // Add small 4px safety padding inside page bounds so border/quiet zones aren't clipped.
        let pad = ((0.06 * dpi).round() as usize).max(2);
        let padded = PixelRect {
            x0: crop.x0.saturating_sub(pad),
            y0: crop.y0.saturating_sub(pad),
            x1: (crop.x1 + pad).min(bmp.width),
            y1: (crop.y1 + pad).min(bmp.height),
        };
        return PageDecision {
            page_index,
            kind: PageKind::Label,
            crop: Some(padded),
            rotate_90: padded.width() > padded.height(),
            score,
            barcode_strength: barcode,
        };
    }

    // Fallback: whole content bbox if the page has a genuine barcode somewhere on it.
    let whole_barcode = detect_barcode_strength(bmp, whole_bbox, dpi);
    if whole_barcode >= 0.65 {
        let pad = ((0.06 * dpi).round() as usize).max(2);
        let padded = PixelRect {
            x0: whole_bbox.x0.saturating_sub(pad),
            y0: whole_bbox.y0.saturating_sub(pad),
            x1: (whole_bbox.x1 + pad).min(bmp.width),
            y1: (whole_bbox.y1 + pad).min(bmp.height),
        };
        return PageDecision {
            page_index,
            kind: PageKind::FallbackFit,
            crop: Some(padded),
            rotate_90: padded.width() > padded.height(),
            score: whole_barcode,
            barcode_strength: whole_barcode,
        };
    }

    PageDecision {
        page_index,
        kind: PageKind::Skip,
        crop: None,
        rotate_90: false,
        score: 0.0,
        barcode_strength: 0.0,
    }
}

/// Select which analyzed pages should be printed.
///
/// If at least one page is `AlreadyLabel` or `Label`, emit only those (dropping
/// instruction/receipt `Skip` and weak `FallbackFit` pages). Otherwise emit
/// `FallbackFit` pages if any exist. Returns empty vec if every page is `Skip`.
pub fn select_pages_to_emit(decisions: &[PageDecision]) -> Vec<PageDecision> {
    let strong: Vec<PageDecision> = decisions
        .iter()
        .filter(|d| matches!(d.kind, PageKind::AlreadyLabel | PageKind::Label))
        .cloned()
        .collect();
    if !strong.is_empty() {
        return strong;
    }
    decisions
        .iter()
        .filter(|d| d.kind == PageKind::FallbackFit)
        .cloned()
        .collect()
}

/// Map a visual upright crop rectangle `(vx0, vy0, vx1, vy1)` (origin top-left of displayed page,
/// in PDF points within visual dimensions `vw x vh`) back to unrotated PDF user space
/// `(ux0, uy0, ux1, uy1)` (origin bottom-left) inside `crop_box` with page `/Rotate = rotate_cw`.
pub fn unrotate_rect(visual: PdfRect, crop_box: PdfRect, rotate_cw: i32) -> PdfRect {
    let r = rotate_cw.rem_euclid(360);
    let cx0 = crop_box.x0;
    let cy0 = crop_box.y0;
    let cx1 = crop_box.x1;
    let cy1 = crop_box.y1;

    let (ux0, uy0, ux1, uy1) = match r {
        0 => (
            cx0 + visual.x0,
            cy1 - visual.y1,
            cx0 + visual.x1,
            cy1 - visual.y0,
        ),
        90 => (
            cx0 + visual.y0,
            cy0 + visual.x0,
            cx0 + visual.y1,
            cy0 + visual.x1,
        ),
        180 => (
            cx1 - visual.x1,
            cy0 + visual.y0,
            cx1 - visual.x0,
            cy0 + visual.y1,
        ),
        270 => (
            cx1 - visual.y1,
            cy1 - visual.x1,
            cx1 - visual.y0,
            cy1 - visual.x0,
        ),
        _ => (
            cx0 + visual.x0,
            cy1 - visual.y1,
            cx0 + visual.x1,
            cy1 - visual.y0,
        ),
    };

    PdfRect {
        x0: ux0.min(ux1).clamp(cx0, cx1),
        y0: uy0.min(uy1).clamp(cy0, cy1),
        x1: ux0.max(ux1).clamp(cx0, cx1),
        y1: uy0.max(uy1).clamp(cy0, cy1),
    }
}

/// 2D PDF affine transform `[a, b, c, d, e, f]`:
/// `x' = a*x + c*y + e`, `y' = b*x + d*y + f`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AffineMatrix(pub [f64; 6]);

impl AffineMatrix {
    /// Compose `self` after `rhs`: `self.compose(rhs)(p) = self(rhs(p))`.
    pub fn compose(self, rhs: Self) -> Self {
        let [a1, b1, c1, d1, e1, f1] = self.0;
        let [a2, b2, c2, d2, e2, f2] = rhs.0;
        Self([
            a1 * a2 + c1 * b2,
            b1 * a2 + d1 * b2,
            a1 * c2 + c1 * d2,
            b1 * c2 + d1 * d2,
            a1 * e2 + c1 * f2 + e1,
            b1 * e2 + d1 * f2 + f1,
        ])
    }

    pub fn apply(self, x: f64, y: f64) -> (f64, f64) {
        let [a, b, c, d, e, f] = self.0;
        (a * x + c * y + e, b * x + d * y + f)
    }
}

/// Compute the PDF `cm` matrix that takes unrotated Form XObject coordinates in `bbox`
/// (`[ux0, uy0, ux1, uy1]`), rotates clockwise by `total_cw_deg` (`0/90/180/270`),
/// aspect-preserves into `target_w x target_h` with `margin_pt` on every side, and centers it.
pub fn compute_overlay_matrix(
    bbox: PdfRect,
    total_cw_deg: i32,
    target_w: f64,
    target_h: f64,
    margin_pt: f64,
) -> AffineMatrix {
    let bw = (bbox.x1 - bbox.x0).max(1e-3);
    let bh = (bbox.y1 - bbox.y0).max(1e-3);

    // Step 1: shift bbox bottom-left to (0, 0).
    let t0 = AffineMatrix([1.0, 0.0, 0.0, 1.0, -bbox.x0, -bbox.y0]);

    // Step 2: rotate clockwise into [0, rw] x [0, rh].
    let (rot, rw, rh) = match total_cw_deg.rem_euclid(360) {
        0 => (AffineMatrix([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]), bw, bh),
        90 => (AffineMatrix([0.0, -1.0, 1.0, 0.0, 0.0, bw]), bh, bw),
        180 => (AffineMatrix([-1.0, 0.0, 0.0, -1.0, bw, bh]), bw, bh),
        270 => (AffineMatrix([0.0, 1.0, -1.0, 0.0, bh, 0.0]), bh, bw),
        _ => (AffineMatrix([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]), bw, bh),
    };

    // Step 3: scale and center inside [margin, target - margin].
    let avail_w = (target_w - 2.0 * margin_pt).max(1.0);
    let avail_h = (target_h - 2.0 * margin_pt).max(1.0);
    let scale = (avail_w / rw).min(avail_h / rh);
    let ox = (target_w - rw * scale) * 0.5;
    let oy = (target_h - rh * scale) * 0.5;
    let place = AffineMatrix([scale, 0.0, 0.0, scale, ox, oy]);

    place.compose(rot.compose(t0))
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

    fn draw_border(bmp: &mut GrayBitmap, x0: usize, y0: usize, x1: usize, y1: usize, thick: usize) {
        draw_rect(bmp, x0, y0, x1, y0 + thick, 0);
        draw_rect(bmp, x0, y1 - thick, x1, y1, 0);
        draw_rect(bmp, x0, y0, x0 + thick, y1, 0);
        draw_rect(bmp, x1 - thick, y0, x1, y1, 0);
    }

    fn draw_vertical_barcode(bmp: &mut GrayBitmap, x0: usize, y0: usize, w: usize, h: usize) {
        let mut x = x0;
        let mut i = 0usize;
        while x + 2 < x0 + w {
            let bar_w = if i.is_multiple_of(3) { 3 } else { 2 };
            let gap_w = if i.is_multiple_of(2) { 2 } else { 3 };
            draw_rect(bmp, x, y0, (x + bar_w).min(x0 + w), y0 + h, 0);
            x += bar_w + gap_w;
            i += 1;
        }
    }

    fn draw_horizontal_barcode(bmp: &mut GrayBitmap, x0: usize, y0: usize, w: usize, h: usize) {
        let mut y = y0;
        let mut i = 0usize;
        while y + 2 < y0 + h {
            let bar_h = if i.is_multiple_of(3) { 3 } else { 2 };
            let gap_h = if i.is_multiple_of(2) { 2 } else { 3 };
            draw_rect(bmp, x0, y, x0 + w, (y + bar_h).min(y0 + h), 0);
            y += bar_h + gap_h;
            i += 1;
        }
    }

    fn draw_prose_page(w: usize, h: usize) -> GrayBitmap {
        let mut bmp = GrayBitmap::white(w, h);
        // Simulate 25 lines of printed return instructions (word blocks with spaces).
        for line_idx in 0..25 {
            let y = 80 + line_idx * 32;
            let mut x = 60;
            for word in 0..10 {
                let ww = 35 + (word * 7) % 25;
                draw_rect(&mut bmp, x, y, x + ww, y + 10, 20);
                x += ww + 12;
                if x + 40 >= w - 60 {
                    break;
                }
            }
        }
        bmp
    }

    #[test]
    fn amazon_us_letter_top_half_label_and_cut_line() {
        let dpi = 100.0;
        let mut bmp = GrayBitmap::white(850, 1100);
        // Top half: landscape 6"x4" shipping label (600x400 px) with border + barcode.
        draw_border(&mut bmp, 125, 60, 725, 460, 3);
        draw_vertical_barcode(&mut bmp, 200, 280, 440, 120);
        // Dashed cut line across middle at y = 550.
        let mut x = 40;
        while x < 810 {
            draw_rect(&mut bmp, x, 550, (x + 14).min(810), 553, 40);
            x += 24;
        }
        // Bottom half: return instructions prose.
        for line in 0..10 {
            let y = 630 + line * 30;
            draw_rect(&mut bmp, 80, y, 760, y + 8, 30);
        }

        let decision = analyze_page(&bmp, dpi, 0);
        assert_eq!(decision.kind, PageKind::Label);
        assert!(
            decision.rotate_90,
            "landscape 6x4 label should rotate to portrait"
        );
        let crop = decision.crop.expect("crop rect");
        assert!(
            crop.y1 < 540,
            "crop must exclude cut line and bottom instructions: {crop:?}"
        );
        assert!(crop.x0 <= 125 && crop.x1 >= 725);
    }

    #[test]
    fn prose_only_page_is_skipped() {
        let bmp = draw_prose_page(850, 1100);
        let decision = analyze_page(&bmp, 100.0, 1);
        assert_eq!(decision.kind, PageKind::Skip);
        assert!(decision.crop.is_none());
    }

    #[test]
    fn two_page_amazon_return_emits_only_label_page() {
        let mut p1 = GrayBitmap::white(850, 1100);
        draw_border(&mut p1, 200, 100, 600, 700, 3);
        draw_horizontal_barcode(&mut p1, 460, 180, 100, 440);
        let p2 = draw_prose_page(850, 1100);

        let d1 = analyze_page(&p1, 100.0, 0);
        let d2 = analyze_page(&p2, 100.0, 1);
        let emitted = select_pages_to_emit(&[d1, d2]);
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].page_index, 0);
        assert_eq!(emitted[0].kind, PageKind::Label);
        assert!(
            !emitted[0].rotate_90,
            "portrait 4x6 label should stay upright"
        );
    }

    #[test]
    fn already_4x6_page_passes_through_without_cropping() {
        let mut bmp = GrayBitmap::white(400, 600);
        draw_rect(&mut bmp, 40, 40, 360, 560, 0);
        let decision = analyze_page(&bmp, 100.0, 0);
        assert_eq!(decision.kind, PageKind::AlreadyLabel);
        assert!(!decision.rotate_90);
        assert_eq!(
            decision.crop,
            Some(PixelRect {
                x0: 0,
                y0: 0,
                x1: 400,
                y1: 600
            })
        );
    }

    #[test]
    fn framed_prose_box_without_barcode_is_skipped() {
        // US Letter @ 100 dpi containing a 6"x4" bordered notice box full of prose lines
        // and zero barcode evidence: must NOT qualify as a shipping label.
        let mut bmp = GrayBitmap::white(850, 1100);
        draw_border(&mut bmp, 125, 80, 725, 480, 3);
        for row in 0..8 {
            let y = 120 + row * 40;
            for word in 0..6 {
                let x = 160 + word * 85;
                draw_rect(&mut bmp, x, y, x + 55, y + 8, 0);
            }
        }
        let decision = analyze_page(&bmp, 100.0, 0);
        assert_eq!(decision.kind, PageKind::Skip);
    }

    #[test]
    fn borderless_label_with_internal_gap_above_instructions_is_kept_intact() {
        // US Letter @ 100 dpi: borderless 6"x4" label in top half whose ship-to address
        // (y=70..190) and barcode block (y=260..440) are separated by a 0.70" blank gap,
        // followed by a 1.5" gap and return instructions below (y=590..980).
        let mut bmp = GrayBitmap::white(850, 1100);
        // Ship-to address lines at top of label (x=125..710, y=70..190).
        for row in 0..4 {
            let y = 75 + row * 28;
            draw_rect(&mut bmp, 125, y, 520, y + 10, 0);
        }
        // Barcode block below 0.70" internal gap (x=125..710, y=260..440).
        draw_rect(&mut bmp, 125, 260, 710, 268, 0);
        draw_vertical_barcode(&mut bmp, 190, 290, 440, 130);
        draw_rect(&mut bmp, 125, 434, 710, 440, 0);

        // Return instructions well below (> 1.4" gap).
        for row in 0..8 {
            let y = 600 + row * 42;
            draw_rect(&mut bmp, 90, y, 740, y + 8, 0);
        }

        let decision = analyze_page(&bmp, 100.0, 0);
        assert_eq!(decision.kind, PageKind::Label);
        let crop = decision.crop.expect("crop rect");
        // Must include BOTH the ship-to address (y<=90) AND the barcode (y>=420)
        // while excluding the instructions below (y<560).
        assert!(crop.y0 <= 90, "ship-to address clipped: {crop:?}");
        assert!(crop.y1 >= 420, "barcode clipped: {crop:?}");
        assert!(crop.y1 < 560, "instructions leaked into crop: {crop:?}");
    }

    #[test]
    fn wide_borderless_address_line_is_not_erased_by_cut_line_filter() {
        // US Letter @ 100 dpi: a wide 10px-tall borderless address line spanning >65% of page
        // width (x=100..700, y=90..100) sits 0.35" above a borderless barcode block (y=135..430).
        // The cut-line filter must keep the text line intact while still stripping dashed rules.
        let mut bmp = GrayBitmap::white(850, 1100);
        let mut x = 100;
        while x + 45 <= 700 {
            draw_rect(&mut bmp, x, 90, x + 40, 100, 0);
            x += 52;
        }
        draw_vertical_barcode(&mut bmp, 180, 160, 440, 140);
        draw_rect(&mut bmp, 150, 340, 650, 360, 0);
        // Dashed 3px cut line at y=550 separating return instructions below.
        let mut cx = 40;
        while cx < 810 {
            draw_rect(&mut bmp, cx, 550, (cx + 14).min(810), 553, 0);
            cx += 24;
        }
        for row in 0..8 {
            let y = 630 + row * 40;
            draw_rect(&mut bmp, 80, y, 760, y + 8, 20);
        }

        let decision = analyze_page(&bmp, 100.0, 0);
        assert_eq!(decision.kind, PageKind::Label);
        let crop = decision.crop.expect("crop rect");
        assert!(crop.y0 <= 95, "wide address line was erased: {crop:?}");
        assert!(crop.y1 < 540, "instructions leaked into crop: {crop:?}");
    }

    #[test]
    fn framed_barcode_subpanel_does_not_drop_unframed_address_above() {
        // US Letter @ 100 dpi: unframed 4"x1.5" ship-to address block (x=180..580, y=60..210)
        // above a framed 4"x2.8" barcode box (x=180..580, y=240..520), plus distant instructions
        // below (y=720..1000). The encompassing 4"x4.6" label must beat the framed subpanel.
        let mut bmp = GrayBitmap::white(850, 1100);
        for row in 0..4 {
            let y = 70 + row * 34;
            draw_rect(&mut bmp, 190, y, 540, y + 12, 0);
        }
        draw_border(&mut bmp, 180, 240, 580, 520, 3);
        draw_vertical_barcode(&mut bmp, 210, 320, 340, 140);

        for row in 0..6 {
            let y = 720 + row * 44;
            draw_rect(&mut bmp, 100, y, 740, y + 8, 20);
        }

        let decision = analyze_page(&bmp, 100.0, 0);
        assert_eq!(decision.kind, PageKind::Label);
        let crop = decision.crop.expect("crop rect");
        assert!(
            crop.y0 <= 80,
            "unframed address above barcode frame dropped: {crop:?}"
        );
        assert!(crop.y1 >= 515, "barcode frame clipped: {crop:?}");
        assert!(
            crop.y1 < 680,
            "distant instructions leaked into crop: {crop:?}"
        );

        // Rotating the exact fixture 90° clockwise must preserve the unframed address beside
        // the barcode frame rather than clipping down to the framed barcode subpanel alone.
        let rotated = bmp.rotate_90_cw();
        let rot_decision = analyze_page(&rotated, 100.0, 0);
        assert_eq!(rot_decision.kind, PageKind::Label);
        let rot_crop = rot_decision.crop.expect("rotated crop rect");
        assert!(
            rot_crop.x1 >= 1020,
            "rotated unframed address beside barcode frame dropped: {rot_crop:?}"
        );
        assert!(
            rot_crop.x0 <= 585 && rot_crop.x0 > 420,
            "rotated crop must include barcode frame without distant instructions: {rot_crop:?}"
        );
    }

    #[test]
    fn standalone_label_excludes_distant_instructions_beyond_internal_gap() {
        // US Letter @ 100 dpi: framed 4"x5" barcode label at (200,80)-(600,580) separated
        // by a 1.6" gap (> max_internal_gap) from instructions at (200,740)-(600,760).
        // Even though the combined 4"x6.8" bbox fits label dimensions, the crop must exclude
        // the distant instructions.
        let mut bmp = GrayBitmap::white(850, 1100);
        draw_border(&mut bmp, 200, 80, 600, 580, 3);
        draw_vertical_barcode(&mut bmp, 230, 360, 340, 150);
        draw_rect(&mut bmp, 200, 740, 600, 760, 20);

        let decision = analyze_page(&bmp, 100.0, 0);
        assert_eq!(decision.kind, PageKind::Label);
        let crop = decision.crop.expect("crop rect");
        assert!(
            crop.y1 < 640,
            "distant instructions leaked into standalone label crop: {crop:?}"
        );
        assert!(crop.y0 <= 85 && crop.y1 >= 575);
    }

    #[test]
    fn noisy_speck_grid_segments_within_candidate_cap() {
        let mut bmp = GrayBitmap::white(850, 1100);
        for gy in (40..1040).step_by(50) {
            for gx in (40..800).step_by(50) {
                draw_rect(&mut bmp, gx, gy, gx + 4, gy + 4, 0);
            }
        }
        let panels = segment_panels(&bmp, 100.0);
        assert!(panels.len() <= 64, "panels exceeded cap: {}", panels.len());
    }

    #[test]
    fn select_pages_to_emit_handles_fallback_fit_policy() {
        let mk = |page_index: usize, kind: PageKind| PageDecision {
            page_index,
            kind,
            crop: (kind != PageKind::Skip).then_some(PixelRect {
                x0: 0,
                y0: 0,
                x1: 400,
                y1: 600,
            }),
            rotate_90: false,
            score: 1.0,
            barcode_strength: 0.6,
        };

        // Emitted when no strong Label / AlreadyLabel page exists.
        let only_fallback = select_pages_to_emit(&[
            mk(0, PageKind::Skip),
            mk(1, PageKind::FallbackFit),
            mk(2, PageKind::Skip),
        ]);
        assert_eq!(only_fallback.len(), 1);
        assert_eq!(only_fallback[0].page_index, 1);
        assert_eq!(only_fallback[0].kind, PageKind::FallbackFit);

        // Suppressed when a strong Label page exists.
        let with_label = select_pages_to_emit(&[
            mk(0, PageKind::FallbackFit),
            mk(1, PageKind::Label),
            mk(2, PageKind::Skip),
        ]);
        assert_eq!(with_label.len(), 1);
        assert_eq!(with_label[0].page_index, 1);
        assert_eq!(with_label[0].kind, PageKind::Label);

        // Suppressed when an AlreadyLabel page exists.
        let with_already =
            select_pages_to_emit(&[mk(0, PageKind::AlreadyLabel), mk(1, PageKind::FallbackFit)]);
        assert_eq!(with_already.len(), 1);
        assert_eq!(with_already[0].page_index, 0);
        assert_eq!(with_already[0].kind, PageKind::AlreadyLabel);
    }

    #[test]
    fn unrotate_rect_and_overlay_matrix_map_corners_accurately() {
        let crop_box = PdfRect {
            x0: 10.0,
            y0: 20.0,
            x1: 622.0, // width 612
            y1: 812.0, // height 792
        };

        // Visual top-left 100x200 rect at (50, 40) on each /Rotate value.
        let visual = PdfRect {
            x0: 50.0,
            y0: 40.0,
            x1: 150.0,
            y1: 240.0,
        };

        // /Rotate 0
        let u0 = unrotate_rect(visual, crop_box, 0);
        assert_eq!(
            u0,
            PdfRect {
                x0: 60.0,
                y0: 572.0,
                x1: 160.0,
                y1: 772.0
            }
        );

        // /Rotate 90 CW: visual (vx, vy) -> (cx0 + vy, cy0 + vx)
        let u90 = unrotate_rect(visual, crop_box, 90);
        assert_eq!(
            u90,
            PdfRect {
                x0: 50.0,
                y0: 70.0,
                x1: 250.0,
                y1: 170.0
            }
        );

        // /Rotate 180: visual (vx, vy) -> (cx1 - vx, cy0 + vy)
        let u180 = unrotate_rect(visual, crop_box, 180);
        assert_eq!(
            u180,
            PdfRect {
                x0: 472.0,
                y0: 60.0,
                x1: 572.0,
                y1: 260.0
            }
        );

        // /Rotate 270 CW: visual (vx, vy) -> (cx1 - vy, cy1 - vx)
        let u270 = unrotate_rect(visual, crop_box, 270);
        assert_eq!(
            u270,
            PdfRect {
                x0: 382.0,
                y0: 662.0,
                x1: 582.0,
                y1: 762.0
            }
        );

        // Overlay matrix for every rotation maps all 4 bbox corners strictly inside [margin, target-margin].
        for deg in [0, 90, 180, 270] {
            let m = compute_overlay_matrix(u90, deg, LABEL_W_PT, LABEL_H_PT, 6.0);
            let corners = [
                (u90.x0, u90.y0),
                (u90.x1, u90.y0),
                (u90.x0, u90.y1),
                (u90.x1, u90.y1),
            ];
            let mut min_x = f64::INFINITY;
            let mut max_x = f64::NEG_INFINITY;
            let mut min_y = f64::INFINITY;
            let mut max_y = f64::NEG_INFINITY;
            for (x, y) in corners {
                let (dx, dy) = m.apply(x, y);
                assert!(
                    (5.99..=LABEL_W_PT - 5.99).contains(&dx),
                    "deg={deg} dx={dx}"
                );
                assert!(
                    (5.99..=LABEL_H_PT - 5.99).contains(&dy),
                    "deg={deg} dy={dy}"
                );
                min_x = min_x.min(dx);
                max_x = max_x.max(dx);
                min_y = min_y.min(dy);
                max_y = max_y.max(dy);
            }
            // Centered horizontally and vertically.
            assert!(((min_x + max_x) - LABEL_W_PT).abs() < 1e-6);
            assert!(((min_y + max_y) - LABEL_H_PT).abs() < 1e-6);
        }
    }
}
