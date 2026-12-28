//! Internal/experimental `quantette` quantizer backend (`__quantette` feature).

use alloc::boxed::Box;
use alloc::vec::Vec;

use super::{
    QuantizeConfig, QuantizedFrame, Quantizer, SharedPaletteRemapper, compute_sample_indices,
    view_to_rgba,
};
use crate::error::{GifError, Result};
use crate::types::{Palette, PaletteRef, Rgba, is_gif_transparent};
use how_far::Pulse;
use quantette::deps::palette::Srgb;
use quantette::{ImageBuf, Pipeline, QuantizeMethod};
use whereat::at;
use zenpixels::PixelView;

/// Experimental `quantette` quantizer (`__quantette` feature, stateless `Send + Sync`).
#[derive(Debug, Clone, Default)]
#[doc(hidden)]
pub struct QuantetteQuantizer;

impl QuantetteQuantizer {
    /// Creates a new quantette quantizer.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    fn build_pipeline(dithering: f32) -> Pipeline {
        use quantette::kmeans::KmeansOptions;
        let method = QuantizeMethod::Kmeans(KmeansOptions::new());
        let mut pipe = Pipeline::new().quantize_method(method);
        if dithering > 0.001 {
            use quantette::dither::FloydSteinberg;
            pipe = pipe.ditherer(Some(FloydSteinberg::new()));
        }
        pipe
    }

    fn pixels_to_srgb(pixels: &[Rgba]) -> Result<Vec<Srgb<u8>>> {
        let mut out = Vec::new();
        out.try_reserve_exact(pixels.len()).map_err(|_| {
            at!(GifError::AllocationFailed {
                requested: (pixels.len() as u64).saturating_mul(3),
            })
        })?;
        out.extend(pixels.iter().map(|p| Srgb::new(p.r, p.g, p.b)));
        Ok(out)
    }
}

struct QuantetteRemapper {
    palette: Palette,
    srgb_palette: Vec<Srgb<u8>>,
    transparent_index: Option<u8>,
}

impl SharedPaletteRemapper for QuantetteRemapper {
    fn palette(&self) -> PaletteRef<'_> {
        self.palette.as_ref()
    }

    fn transparent_index(&self) -> Option<u8> {
        self.transparent_index
    }

    fn remap(
        &mut self,
        view: PixelView<'_>,
        background: Option<PixelView<'_>>,
        config: &QuantizeConfig,
        pulse: Option<&dyn Pulse>,
    ) -> Result<QuantizedFrame> {
        let active = pulse.unwrap_or(&how_far::NoPulse);
        let pixels = view_to_rgba(&view, active)?;
        let mut indices = Vec::new();
        indices.try_reserve_exact(pixels.len()).map_err(|_| {
            at!(GifError::AllocationFailed {
                requested: pixels.len() as u64,
            })
        })?;

        let slot = self.transparent_index;
        let mut used_transparent = false;
        for chunk in pixels.chunks(2048) {
            active.check().map_err(|r| at!(GifError::Cancelled(r)))?;
            for px in chunk {
                if is_gif_transparent(px.a)
                    && let Some(t) = slot
                {
                    used_transparent = true;
                    indices.push(t);
                    continue;
                }
                let mut best_idx = 0u8;
                let mut best_dist = u32::MAX;
                for (i, pal) in self.srgb_palette.iter().enumerate() {
                    let dr = i32::from(px.r) - i32::from(pal.red);
                    let dg = i32::from(px.g) - i32::from(pal.green);
                    let db = i32::from(px.b) - i32::from(pal.blue);
                    let dist = (dr * dr + dg * dg + db * db) as u32;
                    if dist < best_dist {
                        best_dist = dist;
                        best_idx = i as u8;
                    }
                }
                indices.push(best_idx);
            }
        }

        Ok(QuantizedFrame {
            palette: self.palette.clone(),
            indices,
            transparent_index: if used_transparent
                || (config.use_background && background.is_some())
            {
                slot
            } else {
                None
            },
        })
    }
}

impl Quantizer for QuantetteQuantizer {
    fn name(&self) -> &str {
        "quantette"
    }

    fn quantize(
        &self,
        view: PixelView<'_>,
        config: &QuantizeConfig,
        pulse: Option<&dyn Pulse>,
    ) -> Result<QuantizedFrame> {
        let active = pulse.unwrap_or(&how_far::NoPulse);
        let pixels = view_to_rgba(&view, active)?;
        let has_transparency = pixels.iter().any(|p| is_gif_transparent(p.a));

        let srgb_pixels = Self::pixels_to_srgb(&pixels)?;
        let image = ImageBuf::new(view.width(), view.height(), srgb_pixels).map_err(|_| {
            at!(GifError::QuantizationFailed {
                message: "quantette image creation failed"
            })
        })?;

        let mut pipeline = Self::build_pipeline(config.dithering);
        if has_transparency {
            pipeline = pipeline
                .palette_size(quantette::PaletteSize::try_from(255u16).expect("255 <= 256"));
        }
        let indexed = pipeline
            .input_image(image.as_ref())
            .output_srgb8_indexed_image();

        let mut entries: Vec<[u8; 3]> = indexed
            .palette()
            .iter()
            .map(|c| [c.red, c.green, c.blue])
            .collect();
        let mut indices = indexed.indices().to_vec();

        let transparent_index = if has_transparency {
            let slot = entries.len() as u8;
            entries.push([0, 0, 0]);
            for (px, idx) in pixels.iter().zip(indices.iter_mut()) {
                if is_gif_transparent(px.a) {
                    *idx = slot;
                }
            }
            Some(slot)
        } else {
            None
        };

        Ok(QuantizedFrame {
            palette: Palette::new(entries)?,
            indices,
            transparent_index,
        })
    }

    fn build_shared_palette(
        &self,
        frames: &[PixelView<'_>],
        config: &QuantizeConfig,
        pulse: Option<&dyn Pulse>,
    ) -> Result<Box<dyn SharedPaletteRemapper>> {
        let active = pulse.unwrap_or(&how_far::NoPulse);
        let sample_indices = compute_sample_indices(frames.len(), config.max_palette_frames);

        let mut all_srgb: Vec<Srgb<u8>> = Vec::new();
        let mut any_transparent = false;
        for &idx in &sample_indices {
            active.check().map_err(|r| at!(GifError::Cancelled(r)))?;
            let pixels = view_to_rgba(&frames[idx], active)?;
            if !any_transparent && pixels.iter().any(|p| is_gif_transparent(p.a)) {
                any_transparent = true;
            }
            all_srgb.try_reserve(pixels.len()).map_err(|_| {
                at!(GifError::AllocationFailed {
                    requested: (pixels.len() as u64).saturating_mul(3),
                })
            })?;
            all_srgb.extend(pixels.iter().map(|px| Srgb::new(px.r, px.g, px.b)));
        }

        let needs_transparent = config.use_background
            && (frames.len() > 1 || config.force_transparent || any_transparent);
        let w = u32::try_from(all_srgb.len()).map_err(|_| {
            at!(GifError::AllocationFailed {
                requested: all_srgb.len() as u64,
            })
        })?;
        let image = ImageBuf::new(w, 1, all_srgb).map_err(|_| {
            at!(GifError::QuantizationFailed {
                message: "quantette shared palette failed"
            })
        })?;

        let mut pipeline = Self::build_pipeline(config.dithering);
        if needs_transparent {
            pipeline = pipeline
                .palette_size(quantette::PaletteSize::try_from(255u16).expect("255 <= 256"));
        }
        let raw_pal = pipeline
            .input_image(image.as_ref())
            .output_srgb8_palette()
            .ok_or_else(|| {
                at!(GifError::QuantizationFailed {
                    message: "quantette produced no palette"
                })
            })?;

        let mut entries: Vec<[u8; 3]> = raw_pal.iter().map(|c| [c.red, c.green, c.blue]).collect();
        let srgb_palette: Vec<Srgb<u8>> = raw_pal.iter().copied().collect();
        let transparent_index = if needs_transparent {
            let slot = entries.len() as u8;
            entries.push([0, 0, 0]);
            Some(slot)
        } else {
            None
        };
        let palette = Palette::new(entries)?;

        Ok(Box::new(QuantetteRemapper {
            palette,
            srgb_palette,
            transparent_index,
        }))
    }
}
