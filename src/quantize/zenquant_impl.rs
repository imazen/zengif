//! Stateless `zenquant` quantizer backend + per-animation temporal remapper session.

use alloc::{borrow::Cow, boxed::Box, vec::Vec};

use super::{
    QuantizeConfig, QuantizedFrame, Quantizer, SharedPaletteRemapper, compute_sample_indices,
    view_to_rgba,
};
use crate::error::{GifError, Result};
use crate::types::{Palette, PaletteRef, Rgba, is_gif_transparent};
use how_far::Pulse;
use whereat::{At, at};
use zenpixels::{PixelFormat, PixelView};

pub(crate) fn zenquant_quality(quality: u8) -> zenquant::Quality {
    match quality {
        75.. => zenquant::Quality::Best,
        40.. => zenquant::Quality::Balanced,
        _ => zenquant::Quality::Fast,
    }
}

/// Stateless, thread-safe `zenquant` quantizer (`Send + Sync + Clone`).
#[derive(Debug, Clone)]
pub struct ZenquantQuantizer {
    sample_cap: Option<usize>,
    max_colors: u16,
}

impl ZenquantQuantizer {
    /// Create a new `zenquant` quantizer with default settings.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            sample_cap: None,
            max_colors: 256,
        }
    }

    pub(crate) const fn with_settings(sample_cap: Option<usize>, max_colors: u16) -> Self {
        Self {
            sample_cap,
            max_colors,
        }
    }

    /// Cap the number of colors in generated palettes (`3..=256`).
    #[must_use]
    pub fn with_max_colors(mut self, max_colors: u16) -> Self {
        self.max_colors = max_colors.clamp(3, 256);
        self
    }

    /// Cap samples per k-means iteration.
    #[must_use]
    pub const fn with_sample_cap(mut self, sample_cap: Option<usize>) -> Self {
        self.sample_cap = sample_cap;
        self
    }

    fn temporal_tolerance(config: &QuantizeConfig) -> f32 {
        if config.lossy_tolerance > 0 {
            (f32::from(config.lossy_tolerance) / 255.0).clamp(0.005, 0.15)
        } else if config.quality >= 98 {
            0.0
        } else {
            0.005
        }
    }

    fn make_config(&self, config: &QuantizeConfig) -> zenquant::QuantizeConfig {
        zenquant::QuantizeConfig::new(zenquant::OutputFormat::Gif)
            .with_max_colors(u32::from(self.max_colors))
            .with_kmeans_sample_cap(
                self.sample_cap
                    .unwrap_or(super::ZENQUANT_DEFAULT_SAMPLE_CAP),
            )
            .with_quality(zenquant_quality(config.quality))
            ._with_dither_strength(config.dithering)
    }

    fn binary_pixels<'a>(pixels: &'a [Rgba], pulse: &dyn Pulse) -> Result<Cow<'a, [Rgba]>> {
        const POLL_PIXELS: usize = 8192;
        for chunk in pixels.chunks(POLL_PIXELS) {
            pulse
                .check()
                .map_err(|reason| at!(GifError::Cancelled(reason)))?;
            if chunk.iter().any(|pixel| pixel.a != 0 && pixel.a != 255) {
                let mut binary = Vec::new();
                binary.try_reserve_exact(pixels.len()).map_err(|_| {
                    at!(GifError::AllocationFailed {
                        requested: pixels.len() as u64 * 4,
                    })
                })?;
                for chunk in pixels.chunks(POLL_PIXELS) {
                    pulse
                        .check()
                        .map_err(|reason| at!(GifError::Cancelled(reason)))?;
                    binary.extend(chunk.iter().map(|&pixel| {
                        Rgba::new(
                            pixel.r,
                            pixel.g,
                            pixel.b,
                            if is_gif_transparent(pixel.a) { 0 } else { 255 },
                        )
                    }));
                }
                return Ok(Cow::Owned(binary));
            }
        }
        Ok(Cow::Borrowed(pixels))
    }

    #[track_caller]
    fn map_zq_err(error: At<zenquant::QuantizeError>, message: &'static str) -> At<GifError> {
        let cause = error.error().clone();
        error
            .map_error(|error| match error {
                zenquant::QuantizeError::Cancelled(reason) => GifError::Cancelled(reason),
                _ => GifError::QuantizationFailed { message },
            })
            .at()
            .at_crate(crate::at_crate_info())
            .at_data(|| cause)
    }

    fn rgba_view<'a>(
        pixels: &'a [Rgba],
        width: u32,
        height: u32,
        config: &zenquant::QuantizeConfig,
    ) -> Result<PixelView<'a>> {
        config
            .validate_input(width as usize, height as usize, pixels.len())
            .map_err(|err| Self::map_zq_err(err, "invalid quantizer input"))?;
        PixelView::from_bytes(
            bytemuck::cast_slice(pixels),
            width,
            height,
            PixelFormat::RGBA8_SRGB,
        )
        .map_err(|err| {
            err.map_error(|_| GifError::QuantizationFailed {
                message: "invalid RGBA view",
            })
            .at()
            .at_crate(crate::at_crate_info())
        })
    }

    pub(crate) fn scene_cut(
        detector: &mut zenquant::SceneDetector,
        view: PixelView<'_>,
        pulse: Option<&dyn Pulse>,
    ) -> Result<Option<usize>> {
        detector
            .push_view(view, pulse)
            .map_err(|err| Self::map_zq_err(err, "zenquant scene detection failed"))
    }

    fn quantize_binary(
        pixels: &[Rgba],
        width: u32,
        height: u32,
        config: &zenquant::QuantizeConfig,
        pulse: Option<&dyn Pulse>,
    ) -> Result<QuantizedFrame> {
        let result = zenquant::quantize_rgba_view(
            Self::rgba_view(pixels, width, height, config)?,
            config,
            pulse,
        )
        .map_err(|error| Self::map_zq_err(error, "zenquant quantization failed"))?;
        Self::finish_quantize(result, false)
    }

    fn finish_quantize(
        result: zenquant::QuantizeResult,
        keep_reserved_transparent: bool,
    ) -> Result<QuantizedFrame> {
        let indices_slice = result.indices();
        let mut indices = Vec::new();
        indices
            .try_reserve_exact(indices_slice.len())
            .map_err(|_| {
                at!(GifError::AllocationFailed {
                    requested: indices_slice.len() as u64,
                })
            })?;
        indices.extend_from_slice(indices_slice);
        let palette = Palette::from_rgb(result.palette())?;
        let transparent_index = if keep_reserved_transparent {
            result.transparent_index()
        } else {
            result
                .transparent_index()
                .filter(|index| indices.contains(index))
        };
        Ok(QuantizedFrame {
            palette,
            indices,
            transparent_index,
        })
    }
}

impl Default for ZenquantQuantizer {
    fn default() -> Self {
        Self::new()
    }
}

struct ZenquantRemapper {
    quantizer: ZenquantQuantizer,
    cached_result: zenquant::QuantizeResult,
    palette: Palette,
    temporal: zenquant::TemporalRemapper,
    cfg_key: (u8, u32, u8),
}

impl SharedPaletteRemapper for ZenquantRemapper {
    fn palette(&self) -> PaletteRef<'_> {
        self.palette.as_ref()
    }

    fn transparent_index(&self) -> Option<u8> {
        self.temporal.transparent_index()
    }

    fn reset_temporal(&mut self) {
        self.temporal.reset();
    }

    fn remap(
        &mut self,
        view: PixelView<'_>,
        background: Option<PixelView<'_>>,
        config: &QuantizeConfig,
        pulse: Option<&dyn Pulse>,
    ) -> Result<QuantizedFrame> {
        let active = pulse.unwrap_or(&how_far::NoPulse);
        let cfg_key = (
            config.quality,
            config.dithering.to_bits(),
            config.lossy_tolerance,
        );
        let zq_config = self.quantizer.make_config(config);
        if self.cfg_key != cfg_key {
            self.temporal = self
                .cached_result
                .temporal_remapper(&zq_config)
                .with_tolerance(ZenquantQuantizer::temporal_tolerance(config));
            self.cfg_key = cfg_key;
        }

        let rgba = view_to_rgba(&view, active)?;
        let zq_pixels = ZenquantQuantizer::binary_pixels(&rgba, active)?;
        let zq_view =
            ZenquantQuantizer::rgba_view(&zq_pixels, view.width(), view.height(), &zq_config)?;

        let indices = match self.temporal.remap_rgba_view(zq_view, pulse) {
            Ok(indices) => indices,
            Err(error)
                if matches!(
                    error.error(),
                    zenquant::QuantizeError::NoVisibleColors
                        | zenquant::QuantizeError::NoTransparentColor
                ) =>
            {
                self.temporal.reset();
                return ZenquantQuantizer::quantize_binary(
                    &zq_pixels,
                    view.width(),
                    view.height(),
                    &zq_config,
                    pulse,
                );
            }
            Err(error) => {
                return Err(ZenquantQuantizer::map_zq_err(
                    error,
                    "zenquant remapping failed",
                ));
            }
        };

        let keep_reserved_transparent = config.use_background && background.is_some();
        let transparent_index = if keep_reserved_transparent {
            self.temporal.transparent_index()
        } else {
            self.temporal
                .transparent_index()
                .filter(|index| indices.contains(index))
        };
        Ok(QuantizedFrame {
            palette: self.palette.clone(),
            indices,
            transparent_index,
        })
    }
}

impl Quantizer for ZenquantQuantizer {
    fn name(&self) -> &str {
        "zenquant"
    }

    fn quantize(
        &self,
        view: PixelView<'_>,
        config: &QuantizeConfig,
        pulse: Option<&dyn Pulse>,
    ) -> Result<QuantizedFrame> {
        let active = pulse.unwrap_or(&how_far::NoPulse);
        let rgba = view_to_rgba(&view, active)?;
        let zq_pixels = Self::binary_pixels(&rgba, active)?;
        let zq_config = self.make_config(config);
        Self::quantize_binary(&zq_pixels, view.width(), view.height(), &zq_config, pulse)
    }

    fn build_shared_palette(
        &self,
        frames: &[PixelView<'_>],
        config: &QuantizeConfig,
        pulse: Option<&dyn Pulse>,
    ) -> Result<Box<dyn SharedPaletteRemapper>> {
        let active = pulse.unwrap_or(&how_far::NoPulse);
        active.check().map_err(|r| at!(GifError::Cancelled(r)))?;

        let sample_indices = compute_sample_indices(frames.len(), config.max_palette_frames);
        let mut owned_frames: Vec<(Vec<Rgba>, u32, u32)> = Vec::new();
        owned_frames
            .try_reserve_exact(sample_indices.len())
            .map_err(|_| {
                at!(GifError::AllocationFailed {
                    requested: sample_indices.len() as u64,
                })
            })?;
        for &idx in &sample_indices {
            let v = &frames[idx];
            if v.width() == 0 || v.height() == 0 {
                return Err(at!(GifError::ZeroDimensionFrame {
                    frame_index: idx,
                    frame_width: v.width() as u16,
                    frame_height: v.height() as u16,
                }));
            }
            let rgba = view_to_rgba(v, active)?;
            let bin = Self::binary_pixels(&rgba, active)?;
            owned_frames.push((bin.into_owned(), v.width(), v.height()));
        }

        let zq_config = self.make_config(config);
        let mut views = owned_frames
            .iter()
            .map(|(px, w, h)| Self::rgba_view(px, *w, *h, &zq_config))
            .collect::<Result<Vec<_>>>()?;

        let transparent = [Rgba::TRANSPARENT];
        if config.use_background
            && (frames.len() > 1 || config.force_transparent)
            && !views.is_empty()
        {
            views.push(Self::rgba_view(&transparent, 1, 1, &zq_config)?);
        }

        let result = zenquant::build_palette_rgba_views(&views, &zq_config, pulse)
            .map_err(|error| Self::map_zq_err(error, "zenquant palette building failed"))?;
        let palette = Palette::from_rgb(result.palette())?;
        let cfg_key = (
            config.quality,
            config.dithering.to_bits(),
            config.lossy_tolerance,
        );
        let temporal = result
            .temporal_remapper(&zq_config)
            .with_tolerance(Self::temporal_tolerance(config));

        Ok(Box::new(ZenquantRemapper {
            quantizer: self.clone(),
            cached_result: result,
            palette,
            temporal,
            cfg_key,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zenquant_single_and_shared_palette() {
        let q = ZenquantQuantizer::new();
        let cfg = QuantizeConfig::new();

        let red = vec![Rgba::rgb(255, 0, 0); 16];
        let blue = vec![Rgba::rgb(0, 0, 255); 16];
        let rv = PixelView::from_bytes(bytemuck::cast_slice(&red), 4, 4, PixelFormat::RGBA8_SRGB)
            .unwrap();
        let bv = PixelView::from_bytes(bytemuck::cast_slice(&blue), 4, 4, PixelFormat::RGBA8_SRGB)
            .unwrap();

        let single = q.quantize(rv.clone(), &cfg, None).unwrap();
        assert_eq!(single.indices().len(), 16);
        assert!(single.palette().len() >= 1);

        let mut remapper = q
            .build_shared_palette(&[rv.clone(), bv.clone()], &cfg, None)
            .unwrap();
        let r1 = remapper.remap(rv, None, &cfg, None).unwrap();
        let r2 = remapper.remap(bv, None, &cfg, None).unwrap();
        assert_eq!(r1.palette(), remapper.palette());
        assert_eq!(r2.palette(), remapper.palette());
    }
}
