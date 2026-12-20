//! Palette strategies and frame differencing logic.

use alloc::vec::Vec;

use crate::types::Rgba;

/// Strategy for palette selection during encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum PaletteStrategy {
    /// Each frame gets its own optimal 256-color palette.
    ///
    /// Pros: Best color accuracy per frame.
    /// Cons: Can cause flickering between frames, larger file size.
    #[default]
    PerFrame,

    /// Compute a single shared palette from all frames.
    ///
    /// Pros: No flickering, better LZW compression.
    /// Cons: May lose some color accuracy, requires pre-collecting all frames.
    ///
    /// Use `encode_gif_shared_palette` for this strategy.
    Shared,

    /// Use the provided global palette without re-quantizing.
    ///
    /// Best for round-trip encoding when preserving the original palette.
    /// Falls back to PerFrame if no global palette is set.
    Global,
}

/// Result of frame differencing analysis.
#[derive(Debug, Clone)]
#[cfg_attr(not(test), allow(dead_code))]
pub(super) struct DiffResult {
    /// Left offset of the changed region.
    pub(super) left: u16,
    /// Top offset of the changed region.
    pub(super) top: u16,
    /// Width of the changed region.
    pub(super) width: u16,
    /// Height of the changed region.
    pub(super) height: u16,
    /// Pixels for the changed region with unchanged pixels marked transparent.
    pub(super) pixels: Vec<Rgba>,
}

/// Result of post-quantization rendered-canvas differencing.
#[derive(Debug)]
pub(super) struct CanvasDiff {
    pub(super) left: u16,
    pub(super) top: u16,
    pub(super) width: u16,
    pub(super) height: u16,
    pub(super) pixels: Vec<u8>,
}

/// Check if two pixels are similar within a tolerance.
/// Returns true if all RGBA channels differ by at most `tolerance`.
#[inline(always)]
fn pixels_similar(a: Rgba, b: Rgba, tolerance: u8) -> bool {
    if tolerance == 0 {
        return a == b;
    }
    let dr = (a.r as i16 - b.r as i16).unsigned_abs() as u8;
    let dg = (a.g as i16 - b.g as i16).unsigned_abs() as u8;
    let db = (a.b as i16 - b.b as i16).unsigned_abs() as u8;
    let da = (a.a as i16 - b.a as i16).unsigned_abs() as u8;
    dr <= tolerance && dg <= tolerance && db <= tolerance && da <= tolerance
}

/// Compare current frame to previous and find the minimal changed region.
///
/// Returns None if the entire frame has changed (no optimization possible).
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn compute_frame_diff(
    current: &[Rgba],
    previous: &[Rgba],
    width: u16,
    height: u16,
) -> Option<DiffResult> {
    let w = width as usize;
    let h = height as usize;

    // Find bounding box of changed pixels
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0;
    let mut max_y = 0;
    let mut changed_count = 0usize;

    for y in 0..h {
        for x in 0..w {
            let idx = y * w + x;
            if current[idx] != previous[idx] {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
                changed_count += 1;
            }
        }
    }

    // No changes at all - shouldn't happen in practice but handle gracefully
    if changed_count == 0 {
        // Emit a 1x1 transparent frame at origin
        return Some(DiffResult {
            left: 0,
            top: 0,
            width: 1,
            height: 1,
            pixels: vec![Rgba::TRANSPARENT],
        });
    }

    // Only skip when literally every pixel changed (zero transparent runs possible).
    // Even if the bounding box spans the full canvas (e.g., changes near opposite
    // corners), marking interior unchanged pixels transparent yields major LZW wins.
    if changed_count == w * h {
        return None;
    }

    let diff_width = (max_x - min_x + 1) as u16;
    let diff_height = (max_y - min_y + 1) as u16;

    // Extract the changed region, marking unchanged pixels as transparent
    let mut pixels = Vec::with_capacity(diff_width as usize * diff_height as usize);

    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let idx = y * w + x;
            if current[idx] == previous[idx] {
                // Unchanged pixel - mark transparent
                pixels.push(Rgba::TRANSPARENT);
            } else {
                // Changed pixel - keep as is
                pixels.push(current[idx]);
            }
        }
    }

    Some(DiffResult {
        left: min_x as u16,
        top: min_y as u16,
        width: diff_width,
        height: diff_height,
        pixels,
    })
}

/// Compare current frame to previous and find the minimal changed region.
/// Uses a scratch buffer to avoid allocations.
///
/// Returns None if the entire frame has changed (no optimization possible).
/// Compute RGB RMSE between original RGBA pixels and palette-mapped output.
///
/// Skips fully transparent pixels (alpha == 0) since they're invisible.
/// Returns RMSE in 0-255 RGB space (0 = perfect, ~5 = invisible, ~20 = visible).
#[cfg(any(
    feature = "zenquant",
    feature = "quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
pub(super) fn compute_remap_rmse(original: &[Rgba], indices: &[u8], palette_rgb: &[u8]) -> f32 {
    let mut total = 0u64;
    let mut count = 0u64;
    for (orig, &idx) in original.iter().zip(indices.iter()) {
        // Skip transparent pixels — they're invisible
        if orig.a == 0 {
            continue;
        }
        let base = idx as usize * 3;
        if base + 2 >= palette_rgb.len() {
            continue;
        }
        let dr = orig.r as i64 - palette_rgb[base] as i64;
        let dg = orig.g as i64 - palette_rgb[base + 1] as i64;
        let db = orig.b as i64 - palette_rgb[base + 2] as i64;
        total += (dr * dr + dg * dg + db * db) as u64;
        count += 1;
    }
    if count == 0 {
        return 0.0;
    }
    let mse = total as f64 / count as f64;
    #[cfg(feature = "std")]
    let rmse = mse.sqrt();
    #[cfg(not(feature = "std"))]
    let rmse = num_traits::Float::sqrt(mse);
    rmse as f32
}

/// Resolve a palette index to its displayed RGBA on a GIF canvas.
#[inline(always)]
pub(super) fn indexed_pixel_rgba(
    idx: u8,
    palette_rgb: &[u8],
    transparent_index: Option<u8>,
) -> Rgba {
    if transparent_index == Some(idx) {
        return Rgba::TRANSPARENT;
    }
    let base = usize::from(idx) * 3;
    if base + 2 < palette_rgb.len() {
        Rgba::rgb(
            palette_rgb[base],
            palette_rgb[base + 1],
            palette_rgb[base + 2],
        )
    } else {
        Rgba::TRANSPARENT
    }
}

/// Find an unused entry index inside a local palette, if any.
#[cfg(any(
    feature = "zenquant",
    feature = "quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
pub(super) fn find_unused_palette_slot(pixels: &[u8], palette_len: usize) -> Option<u8> {
    let entries = palette_len.min(256);
    if entries == 0 {
        return None;
    }
    let mut used = [false; 256];
    for &idx in pixels {
        used[usize::from(idx)] = true;
    }
    used[..entries]
        .iter()
        .position(|&is_used| !is_used)
        .map(|i| i as u8)
}

/// Populate a full rendered canvas from an encoded full-frame buffer.
pub(super) fn fill_rendered_canvas(
    indices: &[u8],
    palette_rgb: &[u8],
    transparent_index: Option<u8>,
) -> Vec<Rgba> {
    indices
        .iter()
        .map(|&idx| indexed_pixel_rgba(idx, palette_rgb, transparent_index))
        .collect()
}

/// Diff a full-canvas quantized indexed frame against the previously rendered GIF canvas.
///
/// Compares the actual displayed colors (`new_rgba` vs `canvas[i]`), so noisy video
/// frames that quantize to the same palette color still produce long transparent runs
/// even at `lossy_tolerance == 0` and even when the dirty bounding box spans the full
/// canvas. When `lossy_tolerance > 0`, compares `input[i]` against the rendered `canvas[i]`
/// (never against raw frame `t-1`), preventing slow-fade drift.
///
/// Updates `canvas` in place for all newly drawn pixels and crops `indices` in place
/// with zero extra heap allocation.
#[allow(clippy::too_many_arguments)]
pub(super) fn diff_indexed_against_canvas(
    mut indices: Vec<u8>,
    palette_rgb: &[u8],
    transparent_index: Option<u8>,
    input: &[Rgba],
    canvas: &mut [Rgba],
    width: u16,
    height: u16,
    lossy_tolerance: u8,
) -> CanvasDiff {
    let w = usize::from(width);
    let h = usize::from(height);
    debug_assert_eq!(indices.len(), w * h);
    debug_assert_eq!(input.len(), w * h);
    debug_assert_eq!(canvas.len(), w * h);

    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut kept_count = 0usize;

    #[inline(always)]
    fn should_keep(new_rgba: Rgba, canvas_px: Rgba, input_px: Rgba, lossy_tolerance: u8) -> bool {
        if new_rgba == canvas_px {
            return true;
        }
        lossy_tolerance > 0
            && input_px.a >= 128
            && canvas_px.a >= 128
            && pixels_similar(input_px, canvas_px, lossy_tolerance)
    }

    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let i = row + x;
            let new_rgba = indexed_pixel_rgba(indices[i], palette_rgb, transparent_index);
            if should_keep(new_rgba, canvas[i], input[i], lossy_tolerance) {
                kept_count += 1;
            } else {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }

    // Entire frame matches displayed canvas (within tolerance): emit minimal 1x1 frame.
    if min_x > max_x || min_y > max_y {
        let px = transparent_index.unwrap_or_else(|| indices.first().copied().unwrap_or(0));
        indices.clear();
        indices.push(px);
        return CanvasDiff {
            left: 0,
            top: 0,
            width: 1,
            height: 1,
            pixels: indices,
        };
    }

    let bw = max_x - min_x + 1;
    let bh = max_y - min_y + 1;

    // Fast path: full-canvas redraw with no transparent masking possible or needed.
    if bw == w && bh == h && (kept_count == 0 || transparent_index.is_none()) {
        for (i, &idx) in indices.iter().enumerate() {
            canvas[i] = indexed_pixel_rgba(idx, palette_rgb, transparent_index);
        }
        return CanvasDiff {
            left: 0,
            top: 0,
            width,
            height,
            pixels: indices,
        };
    }

    // In-place crop (row-major dst <= src always holds because bw <= w and min_y, min_x >= 0).
    let mut dst = 0usize;
    if let Some(trans_idx) = transparent_index {
        for y in min_y..=max_y {
            let row = y * w;
            for x in min_x..=max_x {
                let src = row + x;
                let idx = indices[src];
                let new_rgba = indexed_pixel_rgba(idx, palette_rgb, transparent_index);
                if should_keep(new_rgba, canvas[src], input[src], lossy_tolerance) {
                    indices[dst] = trans_idx;
                } else {
                    indices[dst] = idx;
                    canvas[src] = new_rgba;
                }
                dst += 1;
            }
        }
    } else {
        // No transparent slot available: crop to tight dirty bbox and draw all interior pixels.
        for y in min_y..=max_y {
            let row = y * w;
            for x in min_x..=max_x {
                let src = row + x;
                let idx = indices[src];
                indices[dst] = idx;
                canvas[src] = indexed_pixel_rgba(idx, palette_rgb, transparent_index);
                dst += 1;
            }
        }
    }
    indices.truncate(dst);

    CanvasDiff {
        left: min_x as u16,
        top: min_y as u16,
        width: bw as u16,
        height: bh as u16,
        pixels: indices,
    }
}
