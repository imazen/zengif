//! Stateless `color_quant` (NeuQuant) quantizer backend with fallible allocation and cancellation.

use alloc::boxed::Box;
use alloc::vec::Vec;

use super::{
    QuantizeConfig, QuantizedFrame, Quantizer, SharedPaletteRemapper, compute_sample_indices,
    view_to_rgba,
};
use crate::error::{GifError, Result};
use crate::types::{Palette, PaletteRef, is_gif_transparent};
use how_far::Pulse;
use whereat::at;
use zenpixels::PixelView;

pub(crate) fn color_quant_sample_factor(quality: u8) -> i32 {
    let quality = quality.clamp(1, 100);
    30 - ((i32::from(quality) - 1) * 29 / 99)
}

/// Stateless, thread-safe `color_quant` (NeuQuant) quantizer (`Send + Sync + Clone`).
#[derive(Debug, Clone, Default)]
pub struct ColorQuantQuantizer;

impl ColorQuantQuantizer {
    /// Create a new `color_quant` quantizer.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    fn find_transparent_index(palette_rgba: &[u8]) -> Option<u8> {
        palette_rgba
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .filter(|(_, c)| is_gif_transparent(c[3]))
            .max_by_key(|(_, c)| 255 - c[3])
            .map(|(i, _)| i as u8)
    }

    fn palette_from_rgba(palette_rgba: &[u8]) -> Result<Palette> {
        let entries: Vec<[u8; 3]> = palette_rgba
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| [c[0], c[1], c[2]])
            .collect();
        Palette::new(entries)
    }
}

struct ColorQuantRemapper {
    palette: Palette,
    palette_rgba: Vec<u8>,
    transparent_index: Option<u8>,
}

impl SharedPaletteRemapper for ColorQuantRemapper {
    fn palette(&self) -> PaletteRef<'_> {
        self.palette.as_ref()
    }

    fn transparent_index(&self) -> Option<u8> {
        self.transparent_index
    }

    fn remap(
        &mut self,
        view: PixelView<'_>,
        _background: Option<PixelView<'_>>,
        _config: &QuantizeConfig,
        pulse: Option<&dyn Pulse>,
    ) -> Result<QuantizedFrame> {
        let active = pulse.unwrap_or(&how_far::NoPulse);
        let pixels = view_to_rgba(&view, active)?;
        let mut indexed = Vec::new();
        indexed.try_reserve_exact(pixels.len()).map_err(|_| {
            at!(GifError::AllocationFailed {
                requested: pixels.len() as u64,
            })
        })?;

        let ti = self.transparent_index;
        for chunk in pixels.chunks(2048) {
            active.check().map_err(|r| at!(GifError::Cancelled(r)))?;
            for p in chunk {
                if is_gif_transparent(p.a)
                    && let Some(t) = ti
                {
                    indexed.push(t);
                    continue;
                }
                let mut best_idx = 0u8;
                let mut best_dist = u32::MAX;
                for (i, pc) in self.palette_rgba.as_chunks::<4>().0.iter().enumerate() {
                    if !is_gif_transparent(p.a) && is_gif_transparent(pc[3]) {
                        continue;
                    }
                    let dr = (i32::from(p.r) - i32::from(pc[0])).unsigned_abs();
                    let dg = (i32::from(p.g) - i32::from(pc[1])).unsigned_abs();
                    let db = (i32::from(p.b) - i32::from(pc[2])).unsigned_abs();
                    let da = (i32::from(p.a) - i32::from(pc[3])).unsigned_abs();
                    let dist = dr * dr + dg * dg + db * db + da * da;
                    if dist < best_dist {
                        best_dist = dist;
                        best_idx = i as u8;
                        if dist == 0 {
                            break;
                        }
                    }
                }
                indexed.push(best_idx);
            }
        }

        Ok(QuantizedFrame {
            palette: self.palette.clone(),
            indices: indexed,
            transparent_index: ti,
        })
    }
}

impl Quantizer for ColorQuantQuantizer {
    fn name(&self) -> &str {
        "color_quant"
    }

    fn quantize(
        &self,
        view: PixelView<'_>,
        config: &QuantizeConfig,
        pulse: Option<&dyn Pulse>,
    ) -> Result<QuantizedFrame> {
        use color_quant::NeuQuant;

        let active = pulse.unwrap_or(&how_far::NoPulse);
        let pixels = view_to_rgba(&view, active)?;
        let pixel_bytes: &[u8] = bytemuck::cast_slice(&pixels);
        let sampling_factor = color_quant_sample_factor(config.quality);

        active.check().map_err(|r| at!(GifError::Cancelled(r)))?;
        let nq = NeuQuant::new(sampling_factor, 256, pixel_bytes);
        let palette_rgba = nq.color_map_rgba();

        let mut indexed = Vec::new();
        indexed.try_reserve_exact(pixels.len()).map_err(|_| {
            at!(GifError::AllocationFailed {
                requested: pixels.len() as u64,
            })
        })?;
        for chunk in pixel_bytes.chunks(8192 * 4) {
            active.check().map_err(|r| at!(GifError::Cancelled(r)))?;
            for pix in chunk.as_chunks::<4>().0 {
                indexed.push(nq.index_of(pix) as u8);
            }
        }

        Ok(QuantizedFrame {
            palette: Self::palette_from_rgba(&palette_rgba)?,
            indices: indexed,
            transparent_index: Self::find_transparent_index(&palette_rgba),
        })
    }

    fn build_shared_palette(
        &self,
        frames: &[PixelView<'_>],
        config: &QuantizeConfig,
        pulse: Option<&dyn Pulse>,
    ) -> Result<Box<dyn SharedPaletteRemapper>> {
        use color_quant::NeuQuant;

        let active = pulse.unwrap_or(&how_far::NoPulse);
        active.check().map_err(|r| at!(GifError::Cancelled(r)))?;

        let sample_indices = compute_sample_indices(frames.len(), config.max_palette_frames);
        let mut total_bytes = 0usize;
        for &idx in &sample_indices {
            let v = &frames[idx];
            let frame_bytes = (v.width() as usize)
                .checked_mul(v.height() as usize)
                .and_then(|n| n.checked_mul(4))
                .ok_or_else(|| {
                    at!(GifError::AllocationFailed {
                        requested: u64::MAX
                    })
                })?;
            total_bytes = total_bytes.checked_add(frame_bytes).ok_or_else(|| {
                at!(GifError::AllocationFailed {
                    requested: u64::MAX
                })
            })?;
        }

        let mut all_pixels: Vec<u8> = Vec::new();
        all_pixels.try_reserve_exact(total_bytes).map_err(|_| {
            at!(GifError::AllocationFailed {
                requested: total_bytes as u64,
            })
        })?;

        let mut any_transparent = false;
        for &idx in &sample_indices {
            active.check().map_err(|r| at!(GifError::Cancelled(r)))?;
            let pixels = view_to_rgba(&frames[idx], active)?;
            if !any_transparent && pixels.iter().any(|p| is_gif_transparent(p.a)) {
                any_transparent = true;
            }
            all_pixels.extend_from_slice(bytemuck::cast_slice(&pixels));
        }

        let sampling_factor = color_quant_sample_factor(config.quality);
        let needs_transparent = config.use_background
            && (frames.len() > 1 || config.force_transparent || any_transparent);
        let colors = if needs_transparent { 255 } else { 256 };

        active.check().map_err(|r| at!(GifError::Cancelled(r)))?;
        let nq = NeuQuant::new(sampling_factor, colors, &all_pixels);
        let mut palette_rgba = nq.color_map_rgba();
        if needs_transparent
            && Self::find_transparent_index(&palette_rgba).is_none()
            && palette_rgba.len() / 4 < 256
        {
            palette_rgba.extend_from_slice(&[0, 0, 0, 0]);
        }

        let palette = Self::palette_from_rgba(&palette_rgba)?;
        let transparent_index = Self::find_transparent_index(&palette_rgba);

        Ok(Box::new(ColorQuantRemapper {
            palette,
            palette_rgba,
            transparent_index,
        }))
    }
}
