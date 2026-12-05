//! zenquant quantizer backend.

use super::{QuantizeConfig, QuantizedFrame, QuantizerTrait, compute_sample_indices};
use crate::error::{GifError, Result};
use crate::types::Rgba;
use enough::Stop;
use whereat::at;

/// zenquant-based quantizer.
///
/// Uses the zenquant library for perceptual-quality color quantization.
/// Produces the best butteraugli/SSIMULACRA2 scores among available backends.
/// AGPL-3.0-or-later licensed.
pub struct ZenquantQuantizer {
    sample_cap: Option<usize>,
    max_colors: u16,
    /// Cached QuantizeResult for shared palette mode.
    cached_result: Option<zenquant::QuantizeResult>,
    /// Shared palette bytes as committed to the GIF global color table
    /// (may carry an appended reserved transparent entry).
    shared_palette_bytes: Option<Vec<u8>>,
    /// Reserved transparent slot appended to the shared palette when the
    /// stream needs transparency (frame-diff markers / transparent source)
    /// but zenquant's palette carries no transparent entry of its own.
    shared_transparent: Option<u8>,
}

impl ZenquantQuantizer {
    /// Create a new zenquant-based quantizer.
    pub fn new() -> Self {
        Self::with_settings(None, 256)
    }

    pub(crate) fn with_settings(sample_cap: Option<usize>, max_colors: u16) -> Self {
        Self {
            sample_cap,
            max_colors,
            cached_result: None,
            shared_palette_bytes: None,
            shared_transparent: None,
        }
    }

    /// Build a zenquant config from zengif's QuantizeConfig.
    fn make_config(&self, config: &QuantizeConfig) -> zenquant::QuantizeConfig {
        let mut zq = zenquant::QuantizeConfig::new(zenquant::OutputFormat::Gif)
            .with_max_colors(u32::from(self.max_colors));
        if let Some(cap) = self.sample_cap {
            zq = zq.with_kmeans_sample_cap(cap);
        }
        // Map quality ranges to zenquant Quality enum
        zq = if config.quality >= 75 {
            zq.with_quality(zenquant::Quality::Best)
        } else if config.quality >= 40 {
            zq.with_quality(zenquant::Quality::Balanced)
        } else {
            zq.with_quality(zenquant::Quality::Fast)
        };
        // Map dithering level
        zq = zq._with_dither_strength(config.dithering);
        zq
    }

    /// Convert zengif Rgba pixels to zenquant RGBA pixels.
    ///
    /// Both types have identical layout (r, g, b, a as u8), but are
    /// distinct types. We use bytemuck for zero-copy conversion.
    fn convert_pixels(pixels: &[Rgba]) -> &[zenquant::RGBA<u8>] {
        // Safety: Rgba and rgb::RGBA<u8> have identical repr(C) layout.
        // Both are { r: u8, g: u8, b: u8, a: u8 } with no padding.
        // We use bytemuck to verify this at compile time.
        bytemuck::cast_slice(pixels)
    }

    /// Map a zenquant failure, preserving `Cancelled` as a real cancellation
    /// rather than a generic quantization error.
    fn map_zq_err(e: zenquant::QuantizeError, message: &'static str) -> whereat::At<GifError> {
        match e {
            zenquant::QuantizeError::Cancelled(r) => at!(GifError::Cancelled(r)),
            _ => at!(GifError::QuantizationFailed { message }),
        }
    }

    /// Shared post-processing for [`quantize_frame`](QuantizerTrait::quantize_frame)
    /// and its `_with_stop` variant.
    fn finish_quantize(
        result: zenquant::QuantizeResult,
        pixels: &[Rgba],
    ) -> Result<QuantizedFrame> {
        let transparent_index = result.transparent_index();

        // Post-process: ensure alpha==0 pixels map to transparent index.
        // Only remap if we have a valid transparent palette entry.
        // If there is no transparent entry, skip remapping — pixels get their
        // nearest quantized color, which is acceptable degradation.
        let mut indices = result.indices().to_vec();
        if let Some(ti) = transparent_index {
            for (i, p) in pixels.iter().enumerate() {
                if p.a == 0 {
                    indices[i] = ti;
                }
            }
        }

        Ok(QuantizedFrame {
            palette: Self::palette_to_bytes(&result),
            pixels: indices,
            transparent_index,
        })
    }

    /// Shared post-processing for
    /// [`quantize_frame_with_palette`](QuantizerTrait::quantize_frame_with_palette)
    /// and its `_with_stop` variant.
    fn finish_quantize_with_palette(
        &self,
        result: zenquant::QuantizeResult,
        pixels: &[Rgba],
    ) -> Result<QuantizedFrame> {
        // Prefer the remap's own transparent entry; fall back to the slot
        // reserved at shared-palette build time (sweep issue #14).
        let transparent_index = result.transparent_index().or(self.shared_transparent);
        // The frame must reference the palette as COMMITTED to the global
        // color table (which may carry the appended reserved entry).
        let palette_bytes = self
            .shared_palette_bytes
            .clone()
            .unwrap_or_else(|| Self::palette_to_bytes(&result));

        // Post-process: ensure alpha==0 pixels map to the transparent index.
        let mut indices = result.indices().to_vec();
        let mut used_transparent = false;
        if let Some(ti) = transparent_index {
            for (i, p) in pixels.iter().enumerate() {
                if p.a == 0 {
                    indices[i] = ti;
                    used_transparent = true;
                }
            }
        }

        // Declare the transparent index whenever zenquant's own remap used
        // one (its indices may already reference it beyond our a==0 loop);
        // the reserved fallback slot is declared only when actually used.
        let declared = match (result.transparent_index(), used_transparent) {
            (Some(ti), _) => Some(ti),
            (None, true) => self.shared_transparent,
            (None, false) => None,
        };

        Ok(QuantizedFrame {
            palette: palette_bytes,
            pixels: indices,
            transparent_index: declared,
        })
    }

    /// Extract palette bytes (RGB) from a zenquant result.
    fn palette_to_bytes(result: &zenquant::QuantizeResult) -> Vec<u8> {
        result
            .palette()
            .iter()
            .flat_map(|c| [c[0], c[1], c[2]])
            .collect()
    }
}

impl Default for ZenquantQuantizer {
    fn default() -> Self {
        Self::new()
    }
}

impl QuantizerTrait for ZenquantQuantizer {
    fn quantize_frame(
        &mut self,
        pixels: &[Rgba],
        width: u16,
        height: u16,
        _background: Option<&[Rgba]>,
        config: &QuantizeConfig,
    ) -> Result<QuantizedFrame> {
        self.quantize_frame_with_stop(
            pixels,
            width,
            height,
            _background,
            config,
            &enough::Unstoppable,
        )
    }

    fn quantize_frame_with_stop(
        &mut self,
        pixels: &[Rgba],
        width: u16,
        height: u16,
        _background: Option<&[Rgba]>,
        config: &QuantizeConfig,
        stop: &dyn Stop,
    ) -> Result<QuantizedFrame> {
        let zq_config = self.make_config(config);
        let zq_pixels = Self::convert_pixels(pixels);

        let result = zenquant::quantize_rgba_with_stop(
            zq_pixels,
            width as usize,
            height as usize,
            &zq_config,
            stop,
        )
        .map_err(|e| Self::map_zq_err(e, "zenquant quantization failed"))?;

        Self::finish_quantize(result, pixels)
    }

    fn build_shared_palette(
        &mut self,
        frames: &[&[Rgba]],
        width: u16,
        height: u16,
        config: &QuantizeConfig,
        stop: &dyn Stop,
    ) -> Result<Vec<u8>> {
        stop.check().map_err(|r| at!(GifError::Cancelled(r)))?;

        // Multi-frame streams need a transparent slot for frame-diff markers
        // (unchanged pixels are encoded as transparent); a transparent source
        // needs one regardless. zenquant only reserves an entry when the
        // INPUT contains transparency, so for typical fully-opaque animations
        // we cap the palette at 255 and append a reserved slot ourselves
        // (sweep issue #14 — without it, diff markers were nearest-RGB-mapped
        // onto an opaque entry and unchanged regions were repainted).
        let needs_transparent = config.use_background
            && (frames.len() > 1 || frames.iter().any(|f| f.iter().any(|p| p.a < 128)));

        let mut zq_config = self.make_config(config);
        if needs_transparent {
            zq_config = zq_config.with_max_colors(u32::from(self.max_colors - 1));
        }
        let sample_indices = compute_sample_indices(frames.len(), config.max_palette_frames);

        // Build ImgRef slices for sampled frames
        let sampled_pixels: Vec<&[zenquant::RGBA<u8>]> = sample_indices
            .iter()
            .map(|&idx| Self::convert_pixels(frames[idx]))
            .collect();

        let img_refs: Vec<zenquant::ImgRef<'_, zenquant::RGBA<u8>>> = sampled_pixels
            .iter()
            .map(|pixels| zenquant::ImgRef::new(pixels, width as usize, height as usize))
            .collect();

        stop.check().map_err(|r| at!(GifError::Cancelled(r)))?;

        let result = zenquant::build_palette_rgba_with_stop(&img_refs, &zq_config, stop)
            .map_err(|e| Self::map_zq_err(e, "zenquant palette building failed"))?;

        let mut palette_bytes = Self::palette_to_bytes(&result);
        self.shared_transparent = if needs_transparent && result.transparent_index().is_none() {
            debug_assert!(palette_bytes.len() < usize::from(self.max_colors) * 3);
            let idx = (palette_bytes.len() / 3) as u8;
            palette_bytes.extend_from_slice(&[0, 0, 0]);
            Some(idx)
        } else {
            result.transparent_index()
        };
        self.cached_result = Some(result);
        self.shared_palette_bytes = Some(palette_bytes.clone());

        Ok(palette_bytes)
    }

    fn quantize_frame_with_palette(
        &mut self,
        pixels: &[Rgba],
        width: u16,
        height: u16,
        _background: Option<&[Rgba]>,
        config: &QuantizeConfig,
    ) -> Result<QuantizedFrame> {
        self.quantize_frame_with_palette_with_stop(
            pixels,
            width,
            height,
            _background,
            config,
            &enough::Unstoppable,
        )
    }

    fn quantize_frame_with_palette_with_stop(
        &mut self,
        pixels: &[Rgba],
        width: u16,
        height: u16,
        _background: Option<&[Rgba]>,
        config: &QuantizeConfig,
        stop: &dyn Stop,
    ) -> Result<QuantizedFrame> {
        let cached = self.cached_result.as_ref().ok_or_else(|| {
            at!(GifError::QuantizationFailed {
                message: "no shared palette - call build_shared_palette first"
            })
        })?;

        let zq_config = self.make_config(config);
        let zq_pixels = Self::convert_pixels(pixels);

        let result = match cached.remap_rgba_with_stop(
            zq_pixels,
            width as usize,
            height as usize,
            &zq_config,
            stop,
        ) {
            Ok(result) => result,
            Err(zenquant::QuantizeError::NoVisibleColors) => {
                // A transparent prefix cannot supply colors for later frames.
                // The encoder must attach this fresh result as a local table.
                return self.quantize_frame_with_stop(
                    pixels,
                    width,
                    height,
                    _background,
                    config,
                    stop,
                );
            }
            Err(error) => return Err(Self::map_zq_err(error, "zenquant remapping failed")),
        };

        self.finish_quantize_with_palette(result, pixels)
    }

    fn reset(&mut self) {
        self.cached_result = None;
        self.shared_palette_bytes = None;
        self.shared_transparent = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zenquant_quantize_single_frame() {
        let mut quantizer = ZenquantQuantizer::new();
        let config = QuantizeConfig::default();

        let pixels = vec![Rgba::rgb(255, 0, 0); 16];
        let result = quantizer
            .quantize_frame(&pixels, 4, 4, None, &config)
            .expect("quantization should succeed");

        assert!(!result.palette.is_empty());
        assert_eq!(result.pixels.len(), 16);
    }

    #[test]
    fn zenquant_shared_palette_reuses_result() {
        let mut quantizer = ZenquantQuantizer::new();
        let config = QuantizeConfig {
            dithering: 0.0,
            ..QuantizeConfig::default()
        };
        let stop = enough::Unstoppable;

        // Two distinct frames: red and blue
        let red_frame = vec![Rgba::rgb(255, 0, 0); 16];
        let blue_frame = vec![Rgba::rgb(0, 0, 255); 16];
        let frames: Vec<&[Rgba]> = vec![&red_frame, &blue_frame];

        let palette_bytes = quantizer
            .build_shared_palette(&frames, 4, 4, &config, &stop)
            .expect("palette should build");

        // Verify the cached result exists
        assert!(quantizer.cached_result.is_some());

        // Remap both frames using cached result
        let red_result = quantizer
            .quantize_frame_with_palette(&red_frame, 4, 4, None, &config)
            .expect("remap red should work");
        let blue_result = quantizer
            .quantize_frame_with_palette(&blue_frame, 4, 4, None, &config)
            .expect("remap blue should work");

        // Both frames should use the same shared palette
        assert_eq!(red_result.palette, palette_bytes);
        assert_eq!(blue_result.palette, palette_bytes);

        // All pixels in each frame should map to the same index (uniform color)
        assert!(red_result.pixels.iter().all(|&p| p == red_result.pixels[0]));
        assert!(
            blue_result
                .pixels
                .iter()
                .all(|&p| p == blue_result.pixels[0])
        );

        // Red and blue should map to different palette entries
        assert_ne!(red_result.pixels[0], blue_result.pixels[0]);

        // Verify the indices point to correct colors in the palette
        let red_idx = red_result.pixels[0] as usize;
        let blue_idx = blue_result.pixels[0] as usize;
        let red_color = &palette_bytes[red_idx * 3..red_idx * 3 + 3];
        let blue_color = &palette_bytes[blue_idx * 3..blue_idx * 3 + 3];

        // Red entry should be mostly red
        assert!(
            red_color[0] > 200 && red_color[1] < 50 && red_color[2] < 50,
            "expected red, got RGB({}, {}, {})",
            red_color[0],
            red_color[1],
            red_color[2]
        );
        // Blue entry should be mostly blue
        assert!(
            blue_color[0] < 50 && blue_color[1] < 50 && blue_color[2] > 200,
            "expected blue, got RGB({}, {}, {})",
            blue_color[0],
            blue_color[1],
            blue_color[2]
        );
    }

    #[test]
    fn zenquant_reset_clears_cached_result() {
        let mut quantizer = ZenquantQuantizer::new();
        let config = QuantizeConfig::default();
        let stop = enough::Unstoppable;

        let pixels = vec![Rgba::rgb(128, 128, 128); 16];
        let frames: Vec<&[Rgba]> = vec![&pixels];

        quantizer
            .build_shared_palette(&frames, 4, 4, &config, &stop)
            .expect("palette should build");
        assert!(quantizer.cached_result.is_some());

        quantizer.reset();
        assert!(quantizer.cached_result.is_none());
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;

    struct Cancel;
    impl Stop for Cancel {
        fn check(&self) -> core::result::Result<(), enough::StopReason> {
            Err(enough::StopReason::Cancelled)
        }
    }

    #[test]
    fn cancelled_quantization_preserves_error_kind() {
        let pixels = vec![
            Rgba {
                r: 20,
                g: 30,
                b: 40,
                a: 255
            };
            64
        ];
        let mut q = ZenquantQuantizer::new();
        let result =
            q.quantize_frame_with_stop(&pixels, 8, 8, None, &QuantizeConfig::default(), &Cancel);
        let error = result.unwrap_err();
        assert!(matches!(
            error.error(),
            GifError::Cancelled(enough::StopReason::Cancelled)
        ));
    }
}
