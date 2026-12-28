//! Stateless `imagequant` quantizer backend + per-animation remapper session.

use alloc::boxed::Box;
use alloc::vec::Vec;

use super::{
    QuantizeConfig, QuantizedFrame, Quantizer, SharedPaletteRemapper, compute_sample_indices,
    view_to_rgba,
};
use crate::error::{GifError, Result};
use crate::types::{Palette, PaletteRef, Rgba, is_gif_transparent};
use how_far::Pulse;
use whereat::at;
use zenpixels::PixelView;

/// Stateless, thread-safe `imagequant` quantizer (`Send + Sync + Clone`).
#[derive(Debug, Clone, Default)]
pub struct ImagequantQuantizer;

impl ImagequantQuantizer {
    /// Create a new `imagequant` quantizer.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    fn to_imagequant_rgba(pixels: &[Rgba]) -> Result<Vec<imagequant::RGBA>> {
        let mut out = Vec::new();
        out.try_reserve_exact(pixels.len()).map_err(|_| {
            at!(GifError::AllocationFailed {
                requested: (pixels.len() as u64).saturating_mul(4),
            })
        })?;
        out.extend(
            pixels
                .iter()
                .map(|p| imagequant::RGBA::new(p.r, p.g, p.b, p.a)),
        );
        Ok(out)
    }

    fn find_transparent_index(palette: &[imagequant::RGBA]) -> Option<u8> {
        palette
            .iter()
            .enumerate()
            .filter(|(_, c)| is_gif_transparent(c.a))
            .max_by_key(|(_, c)| 255 - c.a)
            .map(|(i, _)| i as u8)
    }

    fn palette_from_iq(palette: &[imagequant::RGBA]) -> Result<Palette> {
        let entries: Vec<[u8; 3]> = palette.iter().map(|c| [c.r, c.g, c.b]).collect();
        Palette::new(entries)
    }
}

struct ImagequantRemapper {
    attr: imagequant::Attributes,
    result: imagequant::QuantizationResult,
    palette: Palette,
    transparent_index: Option<u8>,
}

impl SharedPaletteRemapper for ImagequantRemapper {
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
        let rgba_slice = ImagequantQuantizer::to_imagequant_rgba(&pixels)?;
        let width = view.width() as usize;
        let height = view.height() as usize;

        let mut img = self
            .attr
            .new_image(rgba_slice, width, height, 0.0)
            .map_err(|_| {
                at!(GifError::QuantizationFailed {
                    message: "failed to create image"
                })
            })?;

        if config.use_background
            && let Some(bg_view) = background
        {
            let bg_pixels = view_to_rgba(&bg_view, active)?;
            if bg_pixels.len() == pixels.len() {
                let bg_rgba = ImagequantQuantizer::to_imagequant_rgba(&bg_pixels)?;
                let bg_img = self
                    .attr
                    .new_image(bg_rgba, width, height, 0.0)
                    .map_err(|_| {
                        at!(GifError::QuantizationFailed {
                            message: "failed to create background image"
                        })
                    })?;
                img.set_background(bg_img).map_err(|_| {
                    at!(GifError::QuantizationFailed {
                        message: "failed to set background"
                    })
                })?;
            }
        }

        let _ = self.result.set_dithering_level(config.dithering);
        let (palette, indices) = self.result.remapped(&mut img).map_err(|_| {
            at!(GifError::QuantizationFailed {
                message: "remapping failed"
            })
        })?;

        Ok(QuantizedFrame {
            palette: ImagequantQuantizer::palette_from_iq(&palette)?,
            indices,
            transparent_index: ImagequantQuantizer::find_transparent_index(&palette),
        })
    }
}

impl Quantizer for ImagequantQuantizer {
    fn name(&self) -> &str {
        "imagequant"
    }

    fn quantize(
        &self,
        view: PixelView<'_>,
        config: &QuantizeConfig,
        pulse: Option<&dyn Pulse>,
    ) -> Result<QuantizedFrame> {
        self.quantize_with_background(view, None, config, pulse)
    }

    fn quantize_with_background(
        &self,
        view: PixelView<'_>,
        background: Option<PixelView<'_>>,
        config: &QuantizeConfig,
        pulse: Option<&dyn Pulse>,
    ) -> Result<QuantizedFrame> {
        let active = pulse.unwrap_or(&how_far::NoPulse);
        let pixels = view_to_rgba(&view, active)?;
        let width = view.width() as usize;
        let height = view.height() as usize;

        let mut attr = imagequant::Attributes::new();
        attr.set_quality(0, config.quality).map_err(|_| {
            at!(GifError::QuantizationFailed {
                message: "failed to set quality"
            })
        })?;

        let rgba_slice = Self::to_imagequant_rgba(&pixels)?;
        let mut img = attr
            .new_image(rgba_slice, width, height, 0.0)
            .map_err(|_| {
                at!(GifError::QuantizationFailed {
                    message: "failed to create image"
                })
            })?;

        if config.use_background
            && let Some(bg_view) = background
        {
            let bg_pixels = view_to_rgba(&bg_view, active)?;
            if bg_pixels.len() == pixels.len() {
                let bg_rgba = Self::to_imagequant_rgba(&bg_pixels)?;
                let bg_img = attr.new_image(bg_rgba, width, height, 0.0).map_err(|_| {
                    at!(GifError::QuantizationFailed {
                        message: "failed to create background image"
                    })
                })?;
                img.set_background(bg_img).map_err(|_| {
                    at!(GifError::QuantizationFailed {
                        message: "failed to set background"
                    })
                })?;
            }
        }

        let mut result = attr.quantize(&mut img).map_err(|_| {
            at!(GifError::QuantizationFailed {
                message: "quantization failed"
            })
        })?;
        result.set_dithering_level(config.dithering).map_err(|_| {
            at!(GifError::QuantizationFailed {
                message: "failed to set dithering"
            })
        })?;

        let (palette, indices) = result.remapped(&mut img).map_err(|_| {
            at!(GifError::QuantizationFailed {
                message: "remapping failed"
            })
        })?;

        Ok(QuantizedFrame {
            palette: Self::palette_from_iq(&palette)?,
            indices,
            transparent_index: Self::find_transparent_index(&palette),
        })
    }

    fn build_shared_palette(
        &self,
        frames: &[PixelView<'_>],
        config: &QuantizeConfig,
        pulse: Option<&dyn Pulse>,
    ) -> Result<Box<dyn SharedPaletteRemapper>> {
        use imagequant::Histogram;

        let active = pulse.unwrap_or(&how_far::NoPulse);
        active.check().map_err(|r| at!(GifError::Cancelled(r)))?;

        let mut attr = imagequant::Attributes::new();
        attr.set_quality(0, config.quality).map_err(|_| {
            at!(GifError::QuantizationFailed {
                message: "failed to set quality"
            })
        })?;

        let mut histogram = Histogram::new(&attr);
        let sample_indices = compute_sample_indices(frames.len(), config.max_palette_frames);

        for &idx in &sample_indices {
            active.check().map_err(|r| at!(GifError::Cancelled(r)))?;
            let v = &frames[idx];
            let pixels = view_to_rgba(v, active)?;
            let rgba_slice = Self::to_imagequant_rgba(&pixels)?;
            let mut img = attr
                .new_image(rgba_slice, v.width() as usize, v.height() as usize, 0.0)
                .map_err(|_| {
                    at!(GifError::QuantizationFailed {
                        message: "failed to create image for histogram"
                    })
                })?;
            histogram.add_image(&attr, &mut img).map_err(|_| {
                at!(GifError::QuantizationFailed {
                    message: "failed to add image to histogram"
                })
            })?;
        }

        if config.use_background && (frames.len() > 1 || config.force_transparent) {
            let _ = histogram.add_fixed_color(imagequant::RGBA::new(0, 0, 0, 0), 0.0);
        }

        let mut result = histogram.quantize(&attr).map_err(|_| {
            at!(GifError::QuantizationFailed {
                message: "histogram quantization failed"
            })
        })?;
        result.set_dithering_level(config.dithering).map_err(|_| {
            at!(GifError::QuantizationFailed {
                message: "failed to set dithering"
            })
        })?;

        let iq_pal = result.palette();
        let palette = Self::palette_from_iq(iq_pal)?;
        let transparent_index = Self::find_transparent_index(iq_pal);

        Ok(Box::new(ImagequantRemapper {
            attr,
            result,
            palette,
            transparent_index,
        }))
    }
}
