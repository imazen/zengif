//! Stateless `quantizr` quantizer backend + per-animation remapper session.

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

/// Stateless, thread-safe `quantizr` quantizer (`Send + Sync + Clone`).
#[derive(Debug, Clone, Default)]
pub struct QuantizrQuantizer;

impl QuantizrQuantizer {
    /// Create a new `quantizr` quantizer.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    fn find_transparent_index(palette: &quantizr::Palette) -> Option<u8> {
        let colors = &palette.entries[..palette.count as usize];
        colors
            .iter()
            .enumerate()
            .filter(|(_, c)| is_gif_transparent(c.a))
            .max_by_key(|(_, c)| 255 - c.a)
            .map(|(i, _)| i as u8)
    }

    fn palette_entries(palette: &quantizr::Palette) -> Vec<[u8; 3]> {
        let colors = &palette.entries[..palette.count as usize];
        colors.iter().map(|c| [c.r, c.g, c.b]).collect()
    }
}

struct QuantizrRemapper {
    palette: Palette,
    cached_result: quantizr::QuantizeResult,
    transparent_index: Option<u8>,
}

impl SharedPaletteRemapper for QuantizrRemapper {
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
        config: &QuantizeConfig,
        pulse: Option<&dyn Pulse>,
    ) -> Result<QuantizedFrame> {
        use quantizr::Image;

        let active = pulse.unwrap_or(&how_far::NoPulse);
        let pixels = view_to_rgba(&view, active)?;
        let pixel_bytes: &[u8] = bytemuck::cast_slice(&pixels);
        let width = view.width() as usize;
        let height = view.height() as usize;

        self.cached_result
            .set_dithering_level(config.dithering)
            .map_err(|_| {
                at!(GifError::QuantizationFailed {
                    message: "invalid dithering level"
                })
            })?;

        let image = Image::new(pixel_bytes, width, height).map_err(|_| {
            at!(GifError::QuantizationFailed {
                message: "failed to create quantizr image"
            })
        })?;

        let mut indexed = Vec::new();
        indexed.try_reserve_exact(pixels.len()).map_err(|_| {
            at!(GifError::AllocationFailed {
                requested: pixels.len() as u64,
            })
        })?;
        indexed.resize(pixels.len(), 0);
        self.cached_result
            .remap_image(&image, &mut indexed)
            .map_err(|_| {
                at!(GifError::QuantizationFailed {
                    message: "remapping failed"
                })
            })?;

        if let Some(ti) = self.transparent_index {
            for (i, p) in pixels.iter().enumerate() {
                if is_gif_transparent(p.a) {
                    indexed[i] = ti;
                }
            }
        }

        Ok(QuantizedFrame {
            palette: self.palette.clone(),
            indices: indexed,
            transparent_index: self.transparent_index,
        })
    }
}

impl Quantizer for QuantizrQuantizer {
    fn name(&self) -> &str {
        "quantizr"
    }

    fn quantize(
        &self,
        view: PixelView<'_>,
        config: &QuantizeConfig,
        pulse: Option<&dyn Pulse>,
    ) -> Result<QuantizedFrame> {
        use quantizr::{Image, Options, QuantizeResult};

        let active = pulse.unwrap_or(&how_far::NoPulse);
        let pixels = view_to_rgba(&view, active)?;
        let pixel_bytes: &[u8] = bytemuck::cast_slice(&pixels);
        let width = view.width() as usize;
        let height = view.height() as usize;

        let image = Image::new(pixel_bytes, width, height).map_err(|_| {
            at!(GifError::QuantizationFailed {
                message: "failed to create quantizr image"
            })
        })?;

        let mut options = Options::default();
        options.set_max_colors(256).map_err(|_| {
            at!(GifError::QuantizationFailed {
                message: "invalid max colors"
            })
        })?;

        let mut result = QuantizeResult::quantize(&image, &options);
        result.set_dithering_level(config.dithering).map_err(|_| {
            at!(GifError::QuantizationFailed {
                message: "invalid dithering level"
            })
        })?;

        let mut indexed = Vec::new();
        indexed.try_reserve_exact(pixels.len()).map_err(|_| {
            at!(GifError::AllocationFailed {
                requested: pixels.len() as u64,
            })
        })?;
        indexed.resize(pixels.len(), 0);
        result.remap_image(&image, &mut indexed).map_err(|_| {
            at!(GifError::QuantizationFailed {
                message: "remapping failed"
            })
        })?;

        let pal = result.get_palette();
        Ok(QuantizedFrame {
            palette: Palette::new(Self::palette_entries(pal))?,
            indices: indexed,
            transparent_index: Self::find_transparent_index(pal),
        })
    }

    fn build_shared_palette(
        &self,
        frames: &[PixelView<'_>],
        config: &QuantizeConfig,
        pulse: Option<&dyn Pulse>,
    ) -> Result<Box<dyn SharedPaletteRemapper>> {
        use quantizr::{Histogram, Image, Options, QuantizeResult};

        let active = pulse.unwrap_or(&how_far::NoPulse);
        active.check().map_err(|r| at!(GifError::Cancelled(r)))?;

        let mut histogram = Histogram::new();
        let sample_indices = compute_sample_indices(frames.len(), config.max_palette_frames);
        let mut any_transparent = false;

        for &idx in &sample_indices {
            active.check().map_err(|r| at!(GifError::Cancelled(r)))?;
            let v = &frames[idx];
            let pixels = view_to_rgba(v, active)?;
            if !any_transparent && pixels.iter().any(|p| is_gif_transparent(p.a)) {
                any_transparent = true;
            }
            let pixel_bytes: &[u8] = bytemuck::cast_slice(&pixels);
            let image =
                Image::new(pixel_bytes, v.width() as usize, v.height() as usize).map_err(|_| {
                    at!(GifError::QuantizationFailed {
                        message: "failed to create quantizr image for histogram"
                    })
                })?;
            histogram.add_image(&image);
        }

        let needs_transparent = config.use_background
            && (frames.len() > 1 || config.force_transparent || any_transparent);
        let mut options = Options::default();
        options
            .set_max_colors(if needs_transparent { 255 } else { 256 })
            .map_err(|_| {
                at!(GifError::QuantizationFailed {
                    message: "invalid max colors"
                })
            })?;

        let mut result = QuantizeResult::quantize_histogram(&histogram, &options);
        result.set_dithering_level(config.dithering).map_err(|_| {
            at!(GifError::QuantizationFailed {
                message: "invalid dithering level"
            })
        })?;

        let pal = result.get_palette();
        let mut entries = Self::palette_entries(pal);
        let mut transparent_index = Self::find_transparent_index(pal);
        if needs_transparent && transparent_index.is_none() && entries.len() < 256 {
            let slot = entries.len() as u8;
            entries.push([0, 0, 0]);
            transparent_index = Some(slot);
        }
        let palette = Palette::new(entries)?;

        Ok(Box::new(QuantizrRemapper {
            palette,
            cached_result: result,
            transparent_index,
        }))
    }
}
