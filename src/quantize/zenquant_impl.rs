//! zenquant quantizer backend.

use alloc::{borrow::Cow, vec::Vec};

use super::{QuantizeConfig, QuantizedFrame, QuantizerTrait, compute_sample_indices};
use crate::error::{GifError, Result};
use crate::types::Rgba;
use enough::Stop;
use whereat::{At, at};
use zenpixels::{PixelFormat, PixelView};
use zenquant::how_far::StopOnly;

pub(crate) fn zenquant_quality(quality: u8) -> zenquant::Quality {
    match quality {
        75.. => zenquant::Quality::Best,
        40.. => zenquant::Quality::Balanced,
        _ => zenquant::Quality::Fast,
    }
}

/// zenquant-based quantizer.
///
/// Uses the zenquant library for perceptual-quality color quantization.
/// Produces the best butteraugli/SSIMULACRA2 scores among available backends.
/// Available under AGPL-3.0 or a commercial license.
pub struct ZenquantQuantizer {
    sample_cap: Option<usize>,
    max_colors: u16,
    /// Cached QuantizeResult for shared palette mode.
    cached_result: Option<zenquant::QuantizeResult>,
    /// Cached flat RGB palette bytes corresponding to `cached_result`.
    cached_palette: Vec<u8>,
    /// Stateful temporal remapper + `(quality, dithering_bits, lossy_tolerance)` key.
    temporal_remapper: Option<(zenquant::TemporalRemapper, (u8, u32, u8))>,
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
            cached_palette: Vec::new(),
            temporal_remapper: None,
        }
    }

    fn temporal_tolerance(config: &QuantizeConfig) -> f32 {
        if config.lossy_tolerance > 0 {
            (f32::from(config.lossy_tolerance) / 255.0).clamp(0.005, 0.15)
        } else if config.quality >= 98 {
            // Lossless / exact intent: lock only identical pixels (kills dither
            // cascade shimmer on static regions with zero color-change tolerance).
            0.0
        } else {
            // Default imperceptible OKLab sensor-noise lock (~1.3/255 sRGB).
            0.005
        }
    }

    /// Build a zenquant config from zengif's QuantizeConfig.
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

    /// GIF uses a single alpha bit. Borrow input that already uses it.
    fn binary_pixels<'a>(pixels: &'a [Rgba], stop: &dyn Stop) -> Result<Cow<'a, [Rgba]>> {
        const POLL_PIXELS: usize = 8192;
        for chunk in pixels.chunks(POLL_PIXELS) {
            stop.check()
                .map_err(|reason| at!(GifError::Cancelled(reason)))?;
            if chunk.iter().any(|pixel| pixel.a != 0 && pixel.a != 255) {
                let mut binary = Vec::new();
                binary.try_reserve_exact(pixels.len()).map_err(|_| {
                    at!(GifError::AllocationFailed {
                        requested: pixels.len() as u64 * 4
                    })
                })?;
                for chunk in pixels.chunks(POLL_PIXELS) {
                    stop.check()
                        .map_err(|reason| at!(GifError::Cancelled(reason)))?;
                    binary.extend(chunk.iter().map(|&pixel| {
                        Rgba::new(
                            pixel.r,
                            pixel.g,
                            pixel.b,
                            if pixel.a < 128 { 0 } else { 255 },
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

    fn view<'a>(
        pixels: &'a [Rgba],
        width: u16,
        height: u16,
        config: &zenquant::QuantizeConfig,
    ) -> Result<PixelView<'a>> {
        config
            .validate_input(width.into(), height.into(), pixels.len())
            .map_err(|err| Self::map_zq_err(err, "invalid quantizer input"))?;
        PixelView::from_bytes(
            bytemuck::cast_slice(pixels),
            width.into(),
            height.into(),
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
        stop: &dyn Stop,
    ) -> Result<Option<usize>> {
        detector
            .push_view(view, Some(&StopOnly::borrowed(stop)))
            .map_err(|err| Self::map_zq_err(err, "zenquant scene detection failed"))
    }

    fn quantize_binary(
        pixels: &[Rgba],
        width: u16,
        height: u16,
        config: &zenquant::QuantizeConfig,
        stop: &dyn Stop,
    ) -> Result<QuantizedFrame> {
        let result = zenquant::quantize_rgba_view(
            Self::view(pixels, width, height, config)?,
            config,
            Some(&StopOnly::borrowed(stop)),
        )
        .map_err(|error| Self::map_zq_err(error, "zenquant quantization failed"))?;
        Self::finish_quantize(result, false)
    }

    fn finish_quantize(
        result: zenquant::QuantizeResult,
        keep_reserved_transparent: bool,
    ) -> Result<QuantizedFrame> {
        let indices = result.indices();
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(indices.len()).map_err(|_| {
            at!(GifError::AllocationFailed {
                requested: indices.len() as u64
            })
        })?;
        pixels.extend_from_slice(indices);
        let transparent_index = if keep_reserved_transparent {
            result.transparent_index()
        } else {
            result
                .transparent_index()
                .filter(|index| pixels.contains(index))
        };
        Ok(QuantizedFrame {
            palette: Self::palette_to_bytes(&result),
            pixels,
            transparent_index,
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
        let zq_pixels = Self::binary_pixels(pixels, stop)?;
        if let Some((remapper, _)) = &mut self.temporal_remapper {
            remapper.reset();
        }

        Self::quantize_binary(&zq_pixels, width, height, &zq_config, stop)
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

        if width == 0 || height == 0 {
            return Err(at!(GifError::ZeroDimensionFrame {
                frame_index: 0,
                frame_width: width,
                frame_height: height,
            }));
        }

        let sample_indices = compute_sample_indices(frames.len(), config.max_palette_frames);
        let sampled = sample_indices
            .into_iter()
            .map(|index| Self::binary_pixels(frames[index], stop))
            .collect::<Result<Vec<_>>>()?;
        let zq_config = self.make_config(config);
        // The shared palette samples the declared canvas prefix. A frame's
        // backing slice may be larger, as with the legacy ImgRef adapter.
        let count = usize::from(width) * usize::from(height);
        let mut views = sampled
            .iter()
            .map(|pixels| {
                Self::view(
                    &pixels[..pixels.len().min(count)],
                    width,
                    height,
                    &zq_config,
                )
            })
            .collect::<Result<Vec<_>>>()?;

        // Frame differencing needs a transparent entry even when all the
        // sampled frames are opaque. Let the quantizer reserve that entry.
        let transparent = [Rgba::new(0, 0, 0, 0)];
        if config.use_background
            && (frames.len() > 1 || config.force_transparent)
            && !views.is_empty()
        {
            views.push(Self::view(&transparent, 1, 1, &zq_config)?);
        }

        let result =
            zenquant::build_palette_rgba_views(&views, &zq_config, Some(&StopOnly::borrowed(stop)))
                .map_err(|error| Self::map_zq_err(error, "zenquant palette building failed"))?;
        let palette_bytes = Self::palette_to_bytes(&result);
        let cfg_key = (
            config.quality,
            config.dithering.to_bits(),
            config.lossy_tolerance,
        );
        let remapper = result
            .temporal_remapper(&zq_config)
            .with_tolerance(Self::temporal_tolerance(config));
        self.cached_result = Some(result);
        self.cached_palette = palette_bytes.clone();
        self.temporal_remapper = Some((remapper, cfg_key));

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
        background: Option<&[Rgba]>,
        config: &QuantizeConfig,
        stop: &dyn Stop,
    ) -> Result<QuantizedFrame> {
        let cfg_key = (
            config.quality,
            config.dithering.to_bits(),
            config.lossy_tolerance,
        );
        let needs_rebuild = match &self.temporal_remapper {
            Some((_, key)) => *key != cfg_key,
            None => true,
        };
        if needs_rebuild {
            let cached = self.cached_result.as_ref().ok_or_else(|| {
                at!(GifError::QuantizationFailed {
                    message: "no shared palette - call build_shared_palette first"
                })
            })?;
            let zq_config = self.make_config(config);
            let remapper = cached
                .temporal_remapper(&zq_config)
                .with_tolerance(Self::temporal_tolerance(config));
            self.temporal_remapper = Some((remapper, cfg_key));
        }

        let zq_pixels = Self::binary_pixels(pixels, stop)?;
        let view = Self::view(&zq_pixels, width, height, &self.make_config(config))?;
        let remapper = &mut self.temporal_remapper.as_mut().unwrap().0;
        let indices = match remapper.remap_rgba_view(view, Some(&StopOnly::borrowed(stop))) {
            Ok(indices) => indices,
            Err(error)
                if matches!(
                    error.error(),
                    zenquant::QuantizeError::NoVisibleColors
                        | zenquant::QuantizeError::NoTransparentColor
                ) =>
            {
                // The shared palette cannot represent this frame. Reset temporal
                // lock so the next shared-palette frame does not anchor across a
                // local-palette frame, and encode independently.
                remapper.reset();
                let zq_config = self.make_config(config);
                return Self::quantize_binary(&zq_pixels, width, height, &zq_config, stop);
            }
            Err(error) => return Err(Self::map_zq_err(error, "zenquant remapping failed")),
        };

        let keep_reserved_transparent = config.use_background && background.is_some();
        let transparent_index = if keep_reserved_transparent {
            remapper.transparent_index()
        } else {
            remapper
                .transparent_index()
                .filter(|index| indices.contains(index))
        };
        Ok(QuantizedFrame {
            palette: self.cached_palette.clone(),
            pixels: indices,
            transparent_index,
        })
    }

    fn reset(&mut self) {
        self.cached_result = None;
        self.cached_palette.clear();
        self.temporal_remapper = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_input_borrows_through_view_and_thresholds_only_when_needed() {
        let pixels = [Rgba::BLACK, Rgba::TRANSPARENT];
        let binary = ZenquantQuantizer::binary_pixels(&pixels, &enough::Unstoppable).unwrap();
        assert!(matches!(binary, Cow::Borrowed(_)));
        let cfg = zenquant::QuantizeConfig::new(zenquant::OutputFormat::Gif);
        let view = ZenquantQuantizer::view(&binary, 2, 1, &cfg).unwrap();
        assert_eq!(
            view.as_contiguous_bytes().unwrap().as_ptr(),
            pixels.as_ptr().cast()
        );
        let partial = [Rgba::new(1, 2, 3, 127), Rgba::new(4, 5, 6, 128)];
        let converted = ZenquantQuantizer::binary_pixels(&partial, &enough::Unstoppable).unwrap();
        assert!(matches!(converted, Cow::Owned(_)));
        assert_eq!(
            converted.as_ref(),
            [Rgba::new(1, 2, 3, 0), Rgba::rgb(4, 5, 6)]
        );
    }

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
    fn shared_two_color_palette_can_reserve_transparency() {
        let mut quantizer = ZenquantQuantizer::with_settings(None, 2);
        let config = QuantizeConfig::default().max_palette_frames(1);
        let opaque = [Rgba::rgb(255, 0, 0); 2];
        let diff = [opaque[0], Rgba::TRANSPARENT];
        let palette = quantizer
            .build_shared_palette(&[&opaque, &opaque], 2, 1, &config, &enough::Unstoppable)
            .unwrap();
        let opaque_frame = quantizer
            .quantize_frame_with_palette(&opaque, 2, 1, None, &config)
            .unwrap();
        assert_eq!(opaque_frame.transparent_index, None);
        let frame = quantizer
            .quantize_frame_with_palette(&diff, 2, 1, None, &config)
            .unwrap();
        assert_eq!(frame.palette, palette);
        assert_eq!(frame.palette.len(), 6);
        assert_eq!(Some(frame.pixels[1]), frame.transparent_index);
        assert_ne!(frame.pixels[0], frame.pixels[1]);
        let visible = usize::from(frame.pixels[0]) * 3;
        assert_eq!(&palette[visible..visible + 3], &[255, 0, 0]);
    }

    #[test]
    fn shared_palette_without_transparency_falls_back_for_a_clear_pixel() {
        let mut quantizer = ZenquantQuantizer::new();
        let config = QuantizeConfig::default();
        let opaque = [Rgba::rgb(255, 0, 0), Rgba::rgb(0, 255, 0)];
        let diff = [opaque[0], Rgba::TRANSPARENT];
        let shared = quantizer
            .build_shared_palette(&[&opaque], 2, 1, &config, &enough::Unstoppable)
            .unwrap();
        let frame = quantizer
            .quantize_frame_with_palette(&diff, 2, 1, None, &config)
            .unwrap();
        assert_ne!(shared, frame.palette);
        assert_eq!(Some(frame.pixels[1]), frame.transparent_index);
        let opaque_again = quantizer
            .quantize_frame_with_palette(&opaque, 2, 1, None, &config)
            .unwrap();
        assert_eq!(opaque_again.palette, shared);
    }

    #[test]
    fn zenquant_error_keeps_dependency_location_and_input_details() {
        let mut quantizer = ZenquantQuantizer::new();
        let config = QuantizeConfig::default();
        let error = quantizer
            .quantize_frame(&[Rgba::BLACK], 2, 1, None, &config)
            .unwrap_err();
        assert!(matches!(error.error(), GifError::QuantizationFailed { .. }));
        assert_eq!(error.crate_info().unwrap().name(), "zenquant");
        assert!(error.frame_count() >= 2);
        let trace = alloc::format!("{}", error.display_with_meta());
        assert!(
            trace.contains("https://github.com/imazen/zenquant/blob/"),
            "{trace}"
        );
        assert!(
            trace.contains("https://github.com/imazen/zengif/blob/"),
            "{trace}"
        );
        let dependency_links: Vec<_> = trace
            .lines()
            .filter(|line| line.contains("/src/lib.rs#L"))
            .collect();
        assert!(dependency_links.len() >= 2, "{trace}");
        assert!(
            dependency_links
                .iter()
                .all(|link| link.contains("imazen/zenquant/blob/")),
            "{trace}"
        );
        assert!(
            trace.contains("pixel buffer length 1 does not match dimensions 2x1"),
            "{trace}"
        );
    }

    #[test]
    fn shared_palette_rejects_zero_width_and_use_before_building() {
        let mut quantizer = ZenquantQuantizer::default();
        let config = QuantizeConfig::default();
        let error = quantizer
            .build_shared_palette(&[&[]], 0, 1, &config, &enough::Unstoppable)
            .unwrap_err();
        assert!(matches!(
            error.error(),
            GifError::ZeroDimensionFrame {
                frame_width: 0,
                frame_height: 1,
                ..
            }
        ));
        let error = quantizer
            .quantize_frame_with_palette(&[Rgba::BLACK], 1, 1, None, &config)
            .unwrap_err();
        assert!(matches!(error.error(), GifError::QuantizationFailed { .. }));
    }

    #[test]
    fn gif_encoding_maps_alpha_127_to_clear_and_128_to_opaque() {
        let pixels = vec![Rgba::new(255, 0, 0, 127), Rgba::new(0, 255, 0, 128)];
        let config = crate::EncoderConfig::new().quality(80);
        let output = crate::encode_gif(
            vec![crate::FrameInput::new(2, 1, 1, pixels)],
            2,
            1,
            config,
            crate::Limits::default(),
            &enough::Unstoppable,
        )
        .unwrap();
        let mut options = ::gif::DecodeOptions::new();
        options.set_color_output(::gif::ColorOutput::RGBA);
        let mut reader = options.read_info(output.as_slice()).unwrap();
        let frame = reader.read_next_frame().unwrap().unwrap();
        assert_eq!(frame.buffer[3], 0);
        assert_eq!(&frame.buffer[4..8], &[0, 255, 0, 255]);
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
        assert!(quantizer.temporal_remapper.is_none());
    }

    #[test]
    fn zenquant_shared_palette_locks_static_dithered_region() {
        let (w, h) = (64usize, 64usize);
        let make = |box_y: usize| -> Vec<Rgba> {
            let mut px = Vec::with_capacity(w * h);
            for y in 0..h {
                for x in 0..w {
                    if x < 12 && y >= box_y && y < box_y + 12 {
                        px.push(Rgba::rgb(250, 220, 40));
                    } else {
                        px.push(Rgba::rgb((40 + x * 2) as u8, (60 + y * 2) as u8, 140));
                    }
                }
            }
            px
        };
        let f0 = make(4);
        let f1 = make(28);
        let mut quantizer = ZenquantQuantizer::with_settings(None, 16);
        let config = QuantizeConfig::default();
        quantizer
            .build_shared_palette(
                &[&f0, &f1],
                w as u16,
                h as u16,
                &config,
                &enough::Unstoppable,
            )
            .unwrap();
        let q0 = quantizer
            .quantize_frame_with_palette(&f0, w as u16, h as u16, None, &config)
            .unwrap();
        let q1 = quantizer
            .quantize_frame_with_palette(&f1, w as u16, h as u16, Some(&f0), &config)
            .unwrap();
        let mut flipped = 0usize;
        for y in 0..h {
            for x in 16..w {
                if q0.pixels[y * w + x] != q1.pixels[y * w + x] {
                    flipped += 1;
                }
            }
        }
        assert_eq!(
            flipped, 0,
            "static dithered background should lock with zero shimmer"
        );
        assert!(
            q1.transparent_index.is_some(),
            "shared palette must expose reserved transparent index when background is present"
        );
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
    fn scene_detection_forwards_cancellation() {
        let pixels = [Rgba::BLACK; 64];
        let cfg = zenquant::QuantizeConfig::new(zenquant::OutputFormat::Gif);
        let view = ZenquantQuantizer::view(&pixels, 8, 8, &cfg).unwrap();
        let mut detector = zenquant::SceneDetector::new();
        let error = ZenquantQuantizer::scene_cut(&mut detector, view, &Cancel).unwrap_err();
        assert!(matches!(
            error.error(),
            GifError::Cancelled(enough::StopReason::Cancelled)
        ));
        assert_eq!(error.crate_info().unwrap().name(), "zenquant");
        let trace = alloc::format!("{}", error.display_with_meta());
        assert!(trace.contains("imazen/zenquant/blob/"), "{trace}");
        assert!(trace.contains("imazen/zengif/blob/"), "{trace}");
    }

    #[test]
    fn alpha_conversion_surfaces_the_stop_during_copy() {
        use core::sync::atomic::{AtomicUsize, Ordering};

        struct StopDuringCopy(AtomicUsize);
        impl Stop for StopDuringCopy {
            fn check(&self) -> core::result::Result<(), enough::StopReason> {
                if self.0.fetch_add(1, Ordering::Relaxed) == 1 {
                    Err(enough::StopReason::TimedOut)
                } else {
                    Ok(())
                }
            }
        }

        let stop = StopDuringCopy(AtomicUsize::new(0));
        let error = ZenquantQuantizer::new()
            .quantize_frame_with_stop(
                &[Rgba::new(255, 0, 0, 127)],
                1,
                1,
                None,
                &QuantizeConfig::default(),
                &stop,
            )
            .unwrap_err();
        assert!(matches!(
            error.error(),
            GifError::Cancelled(enough::StopReason::TimedOut)
        ));
        assert_eq!(error.crate_info().unwrap().name(), "zengif");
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
