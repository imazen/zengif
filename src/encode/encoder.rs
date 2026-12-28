//! Streaming high-level quantizing GIF encoder (`Encoder`).
//!
//! `'static` and holds no stored `Pulse`; every work call accepts `Option<&dyn Pulse>`.
//! Delegates all GIF wire serialization, header/GCT/LCT/GCE/comments/interlacing,
//! per-frame output-size caps, and streaming output draining to [`RawEncoder`].

use alloc::boxed::Box;
use alloc::vec::Vec;
use how_far::Pulse;
use whereat::at;
use zenpixels::{PixelBuf, PixelFormat, PixelView};

use super::palette::{
    compute_remap_rmse, diff_indexed_against_canvas, fill_rendered_canvas,
    find_unused_palette_slot, indexed_pixel_rgba,
};
use super::{GifEncoderConfig, PreparedFrame, RawEncoder, RawEncoderConfig};
use crate::error::{GifError, Result};
use crate::limits::Limits;
#[cfg(feature = "zenquant")]
use crate::quantize::QuantizerBackend;
use crate::quantize::{QuantizeConfig, Quantizer, SharedPaletteRemapper, view_to_rgba};
use crate::stats::Stats;
use crate::types::{
    DisposalMethod, EncodedGif, FrameInput, Metadata, Palette, RawFrameRef, Rgba,
    is_gif_transparent,
};

#[inline]
fn rgba(buf: &PixelBuf) -> &[Rgba] {
    buf.as_view()
        .as_contiguous_transmute()
        .expect("packed RGBA encode canvas")
}

struct PackedFrame {
    pixels: PixelBuf,
    width: u16,
    height: u16,
    delay: u16,
    disposal: Option<DisposalMethod>,
    remap_palette: Option<Palette>,
}

enum QuantizerSource<'q> {
    Owned(Option<Box<dyn Quantizer>>),
    Borrowed(&'q dyn Quantizer),
}

impl QuantizerSource<'_> {
    #[inline]
    fn as_ref(&self) -> Option<&dyn Quantizer> {
        match self {
            Self::Owned(opt) => opt.as_deref(),
            Self::Borrowed(q) => Some(*q),
        }
    }
}

/// Internal encoder implementation parameterized by optional borrowed quantizer lifetime `'q`.
///
/// The public [`Encoder`] wraps `EncoderCore<'static>` so it is strictly `'static`.
pub(crate) struct EncoderCore<'q> {
    raw: Option<RawEncoder>,
    width: u16,
    height: u16,
    has_global_palette: bool,
    config: GifEncoderConfig,
    rendered_canvas: Option<Vec<Rgba>>,
    pending_frame: Option<PackedFrame>,
    first_frame_has_alpha: Option<bool>,
    frame_index: usize,
    stats: Stats,
    buffered_frames: Vec<PackedFrame>,
    buffered_bytes: usize,
    computed_palette: Option<Palette>,
    quantizer: QuantizerSource<'q>,
    remapper: Option<Box<dyn SharedPaletteRemapper>>,
    #[cfg(any(
        feature = "zenquant",
        feature = "__quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    gray_mode: Option<crate::quantize::grayscale::GrayPalette>,
    shared_palette_baseline_rmse: Option<f32>,
    initial_buffered_remaining: usize,
    #[cfg(feature = "zenquant")]
    scene_detector: Option<zenquant::SceneDetector>,
    cumulative_duration_ms: u64,
    failed: bool,
}

impl<'q> EncoderCore<'q> {
    pub(crate) fn new_owned(
        width: u16,
        height: u16,
        config: GifEncoderConfig,
    ) -> Result<EncoderCore<'static>> {
        let backend = config.resolve_quantizer_backend()?;
        let quantizer = match backend {
            #[cfg(feature = "zenquant")]
            Some(QuantizerBackend::Zenquant) => {
                Some(Box::new(crate::quantize::ZenquantQuantizer::with_settings(
                    config.zenquant_sample_cap,
                    config.zenquant_max_colors,
                )) as Box<dyn Quantizer>)
            }
            other => other.and_then(|b| b.create_quantizer()),
        };
        EncoderCore::build(width, height, config, QuantizerSource::Owned(quantizer))
    }

    pub(crate) fn with_borrowed_quantizer(
        width: u16,
        height: u16,
        config: GifEncoderConfig,
        quantizer: &'q dyn Quantizer,
    ) -> Result<Self> {
        Self::build(width, height, config, QuantizerSource::Borrowed(quantizer))
    }

    fn build(
        width: u16,
        height: u16,
        config: GifEncoderConfig,
        quantizer: QuantizerSource<'q>,
    ) -> Result<Self> {
        config.limits.check_dimensions(width, height)?;

        let defer_raw = config.shared_palette
            && config.global_palette.is_none()
            && quantizer.as_ref().is_some();

        let (raw, has_global_palette) = if defer_raw {
            (None, false)
        } else {
            let has_global = config.global_palette.is_some();
            let raw_cfg = make_raw_config(width, height, &config, config.global_palette.clone())?;
            (Some(RawEncoder::new(raw_cfg)?), has_global)
        };

        Ok(Self {
            raw,
            width,
            height,
            has_global_palette,
            config,
            rendered_canvas: None,
            pending_frame: None,
            first_frame_has_alpha: None,
            frame_index: 0,
            stats: Stats::new(),
            buffered_frames: Vec::new(),
            buffered_bytes: 0,
            computed_palette: None,
            quantizer,
            remapper: None,
            #[cfg(any(
                feature = "zenquant",
                feature = "__quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            ))]
            gray_mode: None,
            shared_palette_baseline_rmse: None,
            initial_buffered_remaining: 0,
            #[cfg(feature = "zenquant")]
            scene_detector: None,
            cumulative_duration_ms: 0,
            failed: false,
        })
    }

    fn ensure_raw_created(&mut self, global_palette: Option<Palette>) -> Result<()> {
        if self.raw.is_some() {
            return Ok(());
        }
        self.has_global_palette = global_palette.is_some();
        let raw_cfg = make_raw_config(self.width, self.height, &self.config, global_palette)?;
        self.raw = Some(RawEncoder::new(raw_cfg)?);
        Ok(())
    }

    fn raw_mut(&mut self) -> Result<&mut RawEncoder> {
        if self.raw.is_none() {
            let pal = self.config.global_palette.clone();
            self.ensure_raw_created(pal)?;
        }
        Ok(self.raw.as_mut().expect("raw encoder initialized"))
    }

    #[inline]
    fn shared_palette_pending(&self) -> bool {
        self.raw.is_none()
            && self.config.shared_palette
            && self.config.global_palette.is_none()
            && self.computed_palette.is_none()
            && self.quantizer.as_ref().is_some()
    }

    pub(crate) fn add_frame(
        &mut self,
        input: FrameInput<'_>,
        pulse: Option<&dyn Pulse>,
    ) -> Result<()> {
        let active = pulse.unwrap_or(&how_far::NoPulse);
        active
            .check()
            .map_err(|reason| at!(GifError::Cancelled(reason)))?;

        let width = input.width;
        let height = input.height;
        let delay = input.delay;
        let disposal = input.disposal;
        let remap_palette = input.remap_palette.map(crate::PaletteRef::to_owned);

        if width != self.width || height != self.height {
            return Err(at!(GifError::FrameDimensionMismatch {
                expected_width: self.width,
                expected_height: self.height,
                actual_width: width,
                actual_height: height,
            }));
        }

        let rgba_cow = view_to_rgba(&input.pixels, active)?;
        let expected = usize::from(self.width) * usize::from(self.height);
        if rgba_cow.len() != expected {
            return Err(at!(GifError::FrameBufferLength {
                expected,
                actual: rgba_cow.len(),
            }));
        }

        let mut owned_rgba = Vec::new();
        owned_rgba.try_reserve_exact(expected).map_err(|_| {
            at!(GifError::AllocationFailed {
                requested: (expected as u64).saturating_mul(4),
            })
        })?;
        owned_rgba.extend_from_slice(&rgba_cow);

        let pixels = PixelBuf::from_pod_bytes(
            owned_rgba,
            u32::from(width),
            u32::from(height),
            PixelFormat::RGBA8_SRGB,
        )
        .expect("validated dimensions match the packed RGBA allocation");

        self.add_prepared_frame(
            active,
            PackedFrame {
                pixels,
                width,
                height,
                delay,
                disposal,
                remap_palette,
            },
        )
    }

    pub(crate) fn add_pixel_frame(
        &mut self,
        pixels: PixelBuf,
        width: u16,
        height: u16,
        delay: u16,
        pulse: Option<&dyn Pulse>,
    ) -> Result<()> {
        let active = pulse.unwrap_or(&how_far::NoPulse);
        if width != self.width || height != self.height {
            return Err(at!(GifError::FrameDimensionMismatch {
                expected_width: self.width,
                expected_height: self.height,
                actual_width: width,
                actual_height: height,
            }));
        }
        let expected = usize::from(self.width) * usize::from(self.height);
        let actual = rgba(&pixels).len();
        if actual != expected {
            return Err(at!(GifError::FrameBufferLength { expected, actual }));
        }
        self.add_prepared_frame(
            active,
            PackedFrame {
                pixels,
                width,
                height,
                delay,
                disposal: None,
                remap_palette: None,
            },
        )
    }

    fn add_prepared_frame(&mut self, pulse: &dyn Pulse, input: PackedFrame) -> Result<()> {
        if self.failed {
            return Err(at!(GifError::InvalidEncoderState {
                message: "GIF encoder failed during an earlier frame",
            }));
        }
        pulse
            .check()
            .map_err(|reason| at!(GifError::Cancelled(reason)))?;

        let total_frames = self.frame_index
            + usize::from(self.pending_frame.is_some())
            + self.buffered_frames.len();
        self.config.limits.check_frame_count(total_frames as u64)?;

        let frame_ms = u64::from(input.delay) * 10;
        let duration = self
            .cumulative_duration_ms
            .checked_add(frame_ms)
            .ok_or_else(|| {
                at!(GifError::InvalidEncoderState {
                    message: "animation duration overflow",
                })
            })?;
        self.config.limits.check_animation_duration(duration)?;

        let result = self.accept_frame(input, pulse);
        if result.is_ok() {
            self.cumulative_duration_ms = duration;
        } else {
            self.failed = true;
        }
        result
    }

    fn accept_frame(&mut self, input: PackedFrame, pulse: &dyn Pulse) -> Result<()> {
        if self.first_frame_has_alpha.is_none() {
            self.first_frame_has_alpha =
                Some(rgba(&input.pixels).iter().any(|p| is_gif_transparent(p.a)));
        }

        // Do not buffer frames with an explicit remap palette for an unused GCT.
        if self.shared_palette_pending() {
            if input.remap_palette.is_some() {
                if !self.buffered_frames.is_empty() {
                    self.flush_buffer(pulse)?;
                } else {
                    self.ensure_raw_created(None)?;
                }
            } else {
                return self.buffer_frame(input, pulse);
            }
        }

        self.queue_frame(input, false, false, pulse)
    }

    fn buffer_frame(&mut self, input: PackedFrame, pulse: &dyn Pulse) -> Result<()> {
        let frame_bytes = rgba(&input.pixels).len().checked_mul(4).ok_or_else(|| {
            at!(GifError::AllocationFailed {
                requested: u64::MAX,
            })
        })?;

        self.stats.try_alloc(frame_bytes, &self.config.limits)?;

        let new_total = self
            .buffered_bytes
            .checked_add(frame_bytes)
            .ok_or_else(|| {
                self.stats.track_dealloc(frame_bytes);
                at!(GifError::AllocationFailed {
                    requested: u64::MAX,
                })
            })?;
        self.buffered_bytes = new_total;
        self.buffered_frames.push(input);

        let max_frames = self.config.resolved_buffer_frames(self.width, self.height);
        let should_flush = self.buffered_frames.len() >= max_frames
            || self.buffered_bytes >= self.config.max_buffer_bytes;

        if should_flush {
            self.flush_buffer(pulse)?;
        }

        Ok(())
    }

    fn make_quant_config(&self, force_transparent: bool) -> QuantizeConfig {
        QuantizeConfig {
            quality: self.config.quality,
            dithering: self.config.dithering,
            use_background: self.config.use_transparency,
            max_palette_frames: None,
            lossy_tolerance: self.config.lossy_tolerance,
            force_transparent,
        }
    }

    #[cfg(feature = "zenquant")]
    fn rebuild_active_scene_palette(
        &mut self,
        views: &[PixelView<'_>],
        pulse: &dyn Pulse,
    ) -> Result<()> {
        let quant_config = self.make_quant_config(self.config.use_transparency);
        #[cfg(any(
            feature = "zenquant",
            feature = "__quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        ))]
        {
            self.gray_mode = None;
        }
        self.shared_palette_baseline_rmse = None;
        let q = self.quantizer.as_ref().ok_or_else(|| {
            at!(GifError::QuantizationFailed {
                message: "no quantizer available for shared palette",
            })
        })?;
        let remapper = q.build_shared_palette(views, &quant_config, Some(pulse))?;
        self.remapper = Some(remapper);
        Ok(())
    }

    fn flush_buffer(&mut self, pulse: &dyn Pulse) -> Result<()> {
        if self.buffered_frames.is_empty() {
            return Ok(());
        }

        pulse
            .check()
            .map_err(|reason| at!(GifError::Cancelled(reason)))?;

        let frame_count = self.buffered_frames.len();
        let force_transparent = self.config.use_transparency && frame_count > 1;

        #[cfg(any(
            feature = "zenquant",
            feature = "__quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        ))]
        let gray = {
            let frame_refs: Vec<&[Rgba]> = self
                .buffered_frames
                .iter()
                .map(|f| rgba(&f.pixels))
                .collect();
            self.config
                .allows_exact_gray()
                .then(|| {
                    crate::quantize::grayscale::GrayPalette::try_build(
                        &frame_refs,
                        force_transparent,
                    )
                })
                .flatten()
        };
        #[cfg(not(any(
            feature = "zenquant",
            feature = "__quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        )))]
        let gray: Option<()> = None;

        #[cfg(feature = "zenquant")]
        let cuts: Vec<usize> = if gray.is_none() && self.config.palette_error_threshold.is_some() {
            let mut detector = zenquant::SceneDetector::new();
            let mut found = Vec::new();
            for frame in &self.buffered_frames {
                if let Some(cut) = crate::ZenquantQuantizer::scene_cut(
                    &mut detector,
                    frame.pixels.as_view(),
                    Some(pulse),
                )? && cut > 0
                    && cut < frame_count
                {
                    found.push(cut);
                }
            }
            self.scene_detector = Some(detector);
            found
        } else {
            self.scene_detector = None;
            Vec::new()
        };

        #[cfg(feature = "zenquant")]
        let first_scene_end = cuts.first().copied().unwrap_or(frame_count);
        #[cfg(not(feature = "zenquant"))]
        let first_scene_end = frame_count;

        let quant_config = self.make_quant_config(force_transparent);
        let shared_palette = {
            #[cfg(any(
                feature = "zenquant",
                feature = "__quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            ))]
            if let Some(gray) = gray {
                let pal = Palette::from_rgb_bytes(gray.palette_bytes())?;
                self.gray_mode = Some(gray);
                pal
            } else {
                let views: Vec<PixelView<'_>> = self.buffered_frames[..first_scene_end]
                    .iter()
                    .map(|f| f.pixels.as_view())
                    .collect();
                let q = self.quantizer.as_ref().ok_or_else(|| {
                    at!(GifError::QuantizationFailed {
                        message: "no quantizer available for shared palette",
                    })
                })?;
                let remapper = q.build_shared_palette(&views, &quant_config, Some(pulse))?;
                let pal = remapper.palette().to_owned();
                self.remapper = Some(remapper);
                pal
            }
            #[cfg(not(any(
                feature = "zenquant",
                feature = "__quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            )))]
            {
                let _ = gray;
                let views: Vec<PixelView<'_>> = self.buffered_frames[..first_scene_end]
                    .iter()
                    .map(|f| f.pixels.as_view())
                    .collect();
                let q = self.quantizer.as_ref().ok_or_else(|| {
                    at!(GifError::QuantizationFailed {
                        message: "no quantizer available for shared palette",
                    })
                })?;
                let remapper = q.build_shared_palette(&views, &quant_config, Some(pulse))?;
                let pal = remapper.palette().to_owned();
                self.remapper = Some(remapper);
                pal
            }
        };

        self.ensure_raw_created(Some(shared_palette.clone()))?;
        self.computed_palette = Some(shared_palette);
        self.shared_palette_baseline_rmse = None;

        let mut frames: Vec<Option<PackedFrame>> = core::mem::take(&mut self.buffered_frames)
            .into_iter()
            .map(Some)
            .collect();
        self.buffered_bytes = 0;
        self.initial_buffered_remaining = first_scene_end;

        #[cfg(feature = "zenquant")]
        let mut next_cut_pos = 0usize;

        #[allow(clippy::needless_range_loop)]
        for idx in 0..frames.len() {
            let frame_input = frames[idx].take().expect("buffered frame present");
            self.queue_frame(frame_input, true, true, pulse)?;

            #[cfg(feature = "zenquant")]
            if cuts.get(next_cut_pos).copied() == Some(idx) {
                next_cut_pos += 1;
                let scene_end = cuts.get(next_cut_pos).copied().unwrap_or(frames.len());
                let pending = self.pending_frame.take();
                let mut scene_views: Vec<PixelView<'_>> = Vec::with_capacity(scene_end - idx);
                if let Some(ref p) = pending {
                    scene_views.push(p.pixels.as_view());
                }
                for f in frames[idx + 1..scene_end].iter().flatten() {
                    scene_views.push(f.pixels.as_view());
                }
                let res = self.rebuild_active_scene_palette(&scene_views, pulse);
                self.pending_frame = pending;
                res?;
                self.initial_buffered_remaining = scene_end - idx;
            }
        }

        Ok(())
    }

    fn queue_frame(
        &mut self,
        input: PackedFrame,
        tracked: bool,
        from_buffer: bool,
        pulse: &dyn Pulse,
    ) -> Result<()> {
        if !tracked {
            self.stats
                .try_alloc(rgba(&input.pixels).len() * 4, &self.config.limits)?;
        }
        #[cfg(not(feature = "zenquant"))]
        let _ = from_buffer;
        if let Some(previous) = self.pending_frame.take() {
            #[cfg(feature = "zenquant")]
            if !from_buffer
                && self.computed_palette.is_some()
                && self.config.palette_error_threshold.is_some()
                && let Some(ref mut det) = self.scene_detector
                && crate::ZenquantQuantizer::scene_cut(det, input.pixels.as_view(), Some(pulse))?
                    .is_some()
            {
                let view = previous.pixels.as_view();
                self.rebuild_active_scene_palette(&[view], pulse)?;
                self.initial_buffered_remaining = 1;
            }
            let (explicit_disposal, clear) = match previous.disposal {
                Some(d) => (Some(d), false),
                None => (
                    None,
                    super::needs_canvas_clear(rgba(&previous.pixels), rgba(&input.pixels), pulse)?,
                ),
            };
            self.write_pending_frame(previous, explicit_disposal, clear, pulse)?;
        }
        self.pending_frame = Some(input);
        Ok(())
    }

    fn clear_previous(&mut self) {
        if let Some(previous) = self.rendered_canvas.take() {
            self.stats.track_dealloc(previous.len() * 4);
        }
    }

    fn write_pending_frame(
        &mut self,
        input: PackedFrame,
        explicit_disposal: Option<DisposalMethod>,
        clear_after: bool,
        pulse: &dyn Pulse,
    ) -> Result<()> {
        pulse
            .check()
            .map_err(|reason| at!(GifError::Cancelled(reason)))?;

        if clear_after && explicit_disposal.is_none() {
            self.clear_previous();
        }

        let mut prepared = self.prepare_frame(&input, explicit_disposal.is_some(), pulse)?;

        let global_rgb: &[u8] = self
            .computed_palette
            .as_ref()
            .or(self.config.global_palette.as_ref())
            .map_or(&[], Palette::as_rgb_bytes);

        if let Some(d) = explicit_disposal {
            // Preserve caller's exact disposal verbatim (no clear_disposal slot-stealing).
            prepared.disposal = d;
        } else if clear_after {
            debug_assert_eq!(
                (prepared.left, prepared.top, prepared.width, prepared.height),
                (0, 0, self.width, self.height)
            );
            super::clear_disposal(&mut prepared, global_rgb, pulse)?;
        }

        pulse
            .check()
            .map_err(|reason| at!(GifError::Cancelled(reason)))?;

        // Emit verbatim via RawEncoder!
        {
            let mut raw_frame =
                RawFrameRef::new(prepared.width, prepared.height, &prepared.indices)?
                    .with_offset(prepared.left, prepared.top)
                    .with_delay(prepared.delay)
                    .with_disposal(prepared.disposal)
                    .with_transparent_index(prepared.transparent);
            if let Some(ref lp) = prepared.local_palette {
                raw_frame = raw_frame.with_local_palette(lp.as_ref());
            }
            self.raw_mut()?.add_frame(raw_frame, Some(pulse))?;
        }

        pulse
            .check()
            .map_err(|reason| at!(GifError::Cancelled(reason)))?;

        let input_bytes = rgba(&input.pixels).len() * 4;
        drop(input);
        self.stats.track_dealloc(input_bytes);

        // Recompute global_rgb after mutable borrow of self.raw_mut().
        let global_rgb_after: &[u8] = self
            .computed_palette
            .as_ref()
            .or(self.config.global_palette.as_ref())
            .map_or(&[], Palette::as_rgb_bytes);
        let active_palette_rgb = prepared
            .local_palette
            .as_ref()
            .map_or(global_rgb_after, Palette::as_rgb_bytes);

        if let Some(d) = explicit_disposal {
            match d {
                DisposalMethod::Unspecified | DisposalMethod::Keep => {
                    if self.config.use_transparency {
                        if let Some(ref mut canvas) = self.rendered_canvas {
                            for (dst, &idx) in canvas.iter_mut().zip(&prepared.indices) {
                                if prepared.transparent != Some(idx) {
                                    *dst = indexed_pixel_rgba(
                                        idx,
                                        active_palette_rgb,
                                        prepared.transparent,
                                    );
                                }
                            }
                        } else {
                            self.stats.try_alloc(input_bytes, &self.config.limits)?;
                            self.rendered_canvas = Some(fill_rendered_canvas(
                                &prepared.indices,
                                active_palette_rgb,
                                prepared.transparent,
                            ));
                        }
                    } else {
                        self.clear_previous();
                    }
                }
                DisposalMethod::Background => {
                    self.clear_previous();
                }
                DisposalMethod::Previous => {
                    // Canvas reverts to its state before this frame; keep existing rendered_canvas.
                }
            }
        } else if self.config.use_transparency && !clear_after {
            if self.rendered_canvas.is_none() {
                self.stats.try_alloc(input_bytes, &self.config.limits)?;
                self.rendered_canvas = Some(fill_rendered_canvas(
                    &prepared.indices,
                    active_palette_rgb,
                    prepared.transparent,
                ));
            }
        } else {
            self.clear_previous();
        }

        self.initial_buffered_remaining = self.initial_buffered_remaining.saturating_sub(1);
        self.frame_index += 1;
        Ok(())
    }

    fn prepare_frame(
        &mut self,
        input: &PackedFrame,
        bypass_diff: bool,
        pulse: &dyn Pulse,
    ) -> Result<PreparedFrame> {
        if let Some(palette) = &input.remap_palette {
            return self
                .prepare_frame_passthrough(input, palette, true, bypass_diff, pulse)?
                .ok_or_else(|| {
                    at!(GifError::QuantizationFailed {
                        message: "frame palette cannot represent the input transparency",
                    })
                });
        }
        if let Some(palette) = self.config.global_palette.clone() {
            if let Some(frame) =
                self.prepare_frame_passthrough(input, &palette, false, bypass_diff, pulse)?
            {
                return Ok(frame);
            }
            if self.quantizer.as_ref().is_none() {
                // No quantizer compiled; try emitting a local palette with an extra transparent slot.
                if let Some(frame) =
                    self.prepare_frame_passthrough(input, &palette, true, bypass_diff, pulse)?
                {
                    return Ok(frame);
                }
                return Err(at!(GifError::QuantizationFailed {
                    message: "global palette cannot represent the input transparency",
                }));
            }
        }

        if self.quantizer.as_ref().is_some() {
            return self.prepare_frame_quantized(input, bypass_diff, pulse);
        }

        Err(at!(GifError::QuantizationFailed {
            message: "no quantizer feature enabled and frame has no palette",
        }))
    }

    fn prepare_frame_passthrough(
        &mut self,
        input: &PackedFrame,
        palette: &Palette,
        use_local_palette: bool,
        bypass_diff: bool,
        pulse: &dyn Pulse,
    ) -> Result<Option<PreparedFrame>> {
        let input_pixels = rgba(&input.pixels);
        let has_transparent = input_pixels.iter().any(|p| is_gif_transparent(p.a));

        let (effective_palette, transparent_index, emit_local) = if has_transparent {
            if !use_local_palette {
                // Global palette has no transparent slot unless we emit a local palette or quantize.
                return Ok(None);
            }
            if palette.len() < 256 {
                let mut entries = palette.entries().to_vec();
                let ti = entries.len() as u8;
                entries.push([0, 0, 0]);
                (Palette::new(entries)?, Some(ti), true)
            } else {
                // Full 256-entry palette: check if any slot is unused by opaque pixels.
                let mut used = [false; 256];
                for &p in input_pixels {
                    if !is_gif_transparent(p.a) {
                        used[usize::from(palette.as_ref().nearest_rgb(p, None))] = true;
                    }
                }
                let Some(slot) = used.iter().position(|&u| !u) else {
                    return Ok(None);
                };
                (palette.clone(), Some(slot as u8), true)
            }
        } else {
            (palette.clone(), None, use_local_palette)
        };

        let Some(pixels) =
            effective_palette
                .as_ref()
                .map_gif_pixels(input_pixels, transparent_index, pulse)?
        else {
            return Ok(None);
        };

        let palette_rgb = effective_palette.as_rgb_bytes();
        let (left, top, width, height, pixels) = if !bypass_diff
            && self.config.use_transparency
            && let Some(canvas) = self.rendered_canvas.as_mut()
        {
            let diff = diff_indexed_against_canvas(
                pixels,
                palette_rgb,
                transparent_index,
                input_pixels,
                canvas,
                input.width,
                input.height,
                self.config.lossy_tolerance,
            );
            (diff.left, diff.top, diff.width, diff.height, diff.pixels)
        } else {
            (0, 0, input.width, input.height, pixels)
        };

        Ok(Some(PreparedFrame {
            left,
            top,
            width,
            height,
            delay: input.delay,
            disposal: DisposalMethod::Keep,
            transparent: transparent_index,
            local_palette: emit_local.then_some(effective_palette),
            indices: pixels,
        }))
    }

    fn prepare_frame_quantized(
        &mut self,
        input: &PackedFrame,
        bypass_diff: bool,
        pulse: &dyn Pulse,
    ) -> Result<PreparedFrame> {
        const MAX_BASELINE_RMSE: f32 = 32.0;

        let input_pixels = rgba(&input.pixels);
        let input_view = input.pixels.as_view();
        let quant_config = self.make_quant_config(false);
        let bg_view = if !bypass_diff {
            self.rendered_canvas.as_deref().and_then(|canvas| {
                PixelView::from_bytes(
                    bytemuck::cast_slice(canvas),
                    u32::from(self.width),
                    u32::from(self.height),
                    PixelFormat::RGBA8_SRGB,
                )
                .ok()
            })
        } else {
            None
        };

        let quantizer = self.quantizer.as_ref().ok_or_else(|| {
            at!(GifError::QuantizationFailed {
                message: "no quantizer available",
            })
        })?;

        let (mut palette, pixels, mut transparent_index, use_local_palette) = if self
            .computed_palette
            .is_some()
        {
            let shared = {
                #[cfg(any(
                    feature = "zenquant",
                    feature = "__quantette",
                    feature = "imagequant",
                    feature = "quantizr",
                    feature = "color_quant"
                ))]
                if let Some(ref gray) = self.gray_mode {
                    let representable = input_pixels.iter().all(|p| {
                        if is_gif_transparent(p.a) {
                            gray.transparent_index().is_some()
                        } else {
                            p.r == p.g && p.g == p.b
                        }
                    });
                    representable.then(|| gray.remap(input_pixels))
                } else {
                    let remapper = self.remapper.as_mut().ok_or_else(|| {
                        at!(GifError::QuantizationFailed {
                            message: "shared palette remapper missing",
                        })
                    })?;
                    Some(remapper.remap(
                        input_view.clone(),
                        bg_view.clone(),
                        &quant_config,
                        Some(pulse),
                    )?)
                }
                #[cfg(not(any(
                    feature = "zenquant",
                    feature = "__quantette",
                    feature = "imagequant",
                    feature = "quantizr",
                    feature = "color_quant"
                )))]
                {
                    let remapper = self.remapper.as_mut().ok_or_else(|| {
                        at!(GifError::QuantizationFailed {
                            message: "shared palette remapper missing",
                        })
                    })?;
                    Some(remapper.remap(
                        input_view.clone(),
                        bg_view.clone(),
                        &quant_config,
                        Some(pulse),
                    )?)
                }
            };

            let mut accepted_rmse: Option<f32> = None;
            let needs_per_frame = match &shared {
                None => true,
                Some(q) => {
                    if let Some(t) = self.config.palette_error_threshold {
                        let rmse =
                            compute_remap_rmse(input_pixels, &q.indices, q.palette.as_rgb_bytes());
                        let base = match self.shared_palette_baseline_rmse {
                            Some(b) => b,
                            None => rmse.min(MAX_BASELINE_RMSE),
                        };
                        if rmse > base + t {
                            true
                        } else {
                            accepted_rmse = Some(rmse);
                            false
                        }
                    } else {
                        false
                    }
                }
            };

            if needs_per_frame {
                if let Some(remapper) = self.remapper.as_mut() {
                    remapper.reset_temporal();
                }
                let per_frame = quantizer.quantize_with_background(
                    input_view.clone(),
                    bg_view.clone(),
                    &quant_config,
                    Some(pulse),
                )?;
                (
                    per_frame.palette,
                    per_frame.indices,
                    per_frame.transparent_index,
                    true,
                )
            } else {
                if let Some(rmse) = accepted_rmse {
                    match self.shared_palette_baseline_rmse {
                        None => {
                            self.shared_palette_baseline_rmse = Some(rmse.min(MAX_BASELINE_RMSE));
                        }
                        Some(b) if self.initial_buffered_remaining > 0 => {
                            self.shared_palette_baseline_rmse =
                                Some(b.max(rmse).min(MAX_BASELINE_RMSE));
                        }
                        Some(_) => {}
                    }
                }
                let q = shared.expect("shared is Some when needs_per_frame is false");
                let local = self.computed_palette.as_ref() != Some(&q.palette);
                (q.palette, q.indices, q.transparent_index, local)
            }
        } else {
            #[cfg(any(
                feature = "zenquant",
                feature = "__quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            ))]
            let gray = self
                .config
                .allows_exact_gray()
                .then(|| crate::quantize::grayscale::try_quantize_frame(input_pixels))
                .flatten();
            #[cfg(not(any(
                feature = "zenquant",
                feature = "__quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            )))]
            let gray: Option<crate::QuantizedFrame> = None;

            let quantized = if let Some(gray) = gray {
                gray
            } else {
                quantizer.quantize_with_background(
                    input_view.clone(),
                    bg_view.clone(),
                    &quant_config,
                    Some(pulse),
                )?
            };
            (
                quantized.palette,
                quantized.indices,
                quantized.transparent_index,
                true,
            )
        };

        // Guard: source transparency MUST come back mapped to a transparent index.
        let had_transparent = input_pixels.iter().any(|p| is_gif_transparent(p.a));
        let (pixels, use_local_palette) = if had_transparent && transparent_index.is_none() {
            let per_frame = quantizer.quantize_with_background(
                input_view,
                bg_view,
                &quant_config,
                Some(pulse),
            )?;
            if per_frame.transparent_index.is_none() {
                return Err(at!(GifError::QuantizationFailed {
                    message: "quantizer produced no transparent index for transparent input",
                }));
            }
            palette = per_frame.palette;
            transparent_index = per_frame.transparent_index;
            (per_frame.indices, true)
        } else {
            (pixels, use_local_palette)
        };

        // For local-palette frames when diffing against a previous canvas, secure
        // a transparent slot if none was reserved (only when not bypassing diff).
        if !bypass_diff
            && self.config.use_transparency
            && self.rendered_canvas.is_some()
            && use_local_palette
            && transparent_index.is_none()
        {
            let entries_len = palette.len();
            if entries_len < 256 {
                let mut entries = palette.entries().to_vec();
                entries.push([0, 0, 0]);
                palette = Palette::new(entries)?;
                transparent_index = Some(entries_len as u8);
            } else if let Some(slot) = find_unused_palette_slot(&pixels, entries_len) {
                transparent_index = Some(slot);
            }
        }

        // Post-quantization rendered-canvas diffing (skipped when bypassing diff for explicit disposal).
        let (frame_left, frame_top, frame_width, frame_height, pixels) = if !bypass_diff
            && self.config.use_transparency
            && let Some(canvas) = self.rendered_canvas.as_mut()
        {
            let diff = diff_indexed_against_canvas(
                pixels,
                palette.as_rgb_bytes(),
                transparent_index,
                input_pixels,
                canvas,
                input.width,
                input.height,
                self.config.lossy_tolerance,
            );
            (diff.left, diff.top, diff.width, diff.height, diff.pixels)
        } else {
            (0, 0, input.width, input.height, pixels)
        };

        let local_palette = if self.has_global_palette && !use_local_palette {
            None
        } else {
            Some(palette)
        };

        let frame_transparent = transparent_index.filter(|ti| pixels.contains(ti));

        Ok(PreparedFrame {
            left: frame_left,
            top: frame_top,
            width: frame_width,
            height: frame_height,
            delay: input.delay,
            disposal: DisposalMethod::Keep,
            transparent: frame_transparent,
            local_palette,
            indices: pixels,
        })
    }

    pub(crate) fn pending_output(&self) -> &[u8] {
        self.raw.as_ref().map_or(&[], RawEncoder::pending_output)
    }

    pub(crate) fn consume_output(&mut self, n: usize) {
        if let Some(raw) = self.raw.as_mut() {
            raw.consume_output(n);
        }
    }

    pub(crate) fn take_output(&mut self, into: &mut Vec<u8>) {
        if let Some(raw) = self.raw.as_mut() {
            raw.take_output(into);
        }
    }

    pub(crate) fn handed_out(&self) -> u64 {
        self.raw.as_ref().map_or(0, RawEncoder::handed_out)
    }

    pub(crate) fn max_held_frames(&self) -> usize {
        if self.shared_palette_pending() {
            let max_buf = self.config.resolved_buffer_frames(self.width, self.height);
            return max_buf.saturating_sub(1).max(1);
        }
        1
    }

    pub(crate) fn finish(mut self, pulse: Option<&dyn Pulse>) -> Result<EncodedGif> {
        let active = pulse.unwrap_or(&how_far::NoPulse);
        active
            .check()
            .map_err(|reason| at!(GifError::Cancelled(reason)))?;
        if self.failed {
            return Err(at!(GifError::InvalidEncoderState {
                message: "cannot finish a failed GIF encoder",
            }));
        }

        self.flush_buffer(active)?;

        if let Some(input) = self.pending_frame.take() {
            #[cfg(feature = "zenquant")]
            if self.computed_palette.is_some()
                && self.config.palette_error_threshold.is_some()
                && let Some(ref mut det) = self.scene_detector
                && det.finish().is_some()
            {
                let view = input.pixels.as_view();
                self.rebuild_active_scene_palette(&[view], active)?;
                self.initial_buffered_remaining = 1;
            }
            let (explicit_disposal, clear) = match input.disposal {
                Some(d) => (Some(d), false),
                None => (None, self.first_frame_has_alpha.unwrap_or(false)),
            };
            self.write_pending_frame(input, explicit_disposal, clear, active)?;
        }

        let Some(raw) = self.raw else {
            return Err(at!(GifError::InvalidEncoderState {
                message: "cannot finish a GIF with no frames",
            }));
        };

        raw.finish(Some(active))
    }
}

fn make_raw_config(
    width: u16,
    height: u16,
    config: &GifEncoderConfig,
    global_palette: Option<Palette>,
) -> Result<RawEncoderConfig> {
    let mut raw_cfg = RawEncoderConfig::new(width, height)?
        .with_background_color_index(config.background_color_index)
        .with_pixel_aspect_ratio(config.pixel_aspect_ratio)
        .with_repeat(config.repeat)
        .with_comments(config.comments.clone())
        .with_limits(config.limits.clone());
    if let Some(pal) = global_palette {
        raw_cfg = raw_cfg.with_global_palette(pal);
    }
    Ok(raw_cfg)
}

/// High-level streaming GIF encoder (`'static`, no stored `Pulse`).
///
/// Accepts RGBA/RGB/BGRA/grayscale [`FrameInput`] frames, handles color
/// quantization, shared palettes, scene-cut detection, and canvas differencing,
/// and delegates wire emission to [`RawEncoder`].
pub struct Encoder(EncoderCore<'static>);

impl core::fmt::Debug for Encoder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Encoder")
            .field("width", &self.0.width)
            .field("height", &self.0.height)
            .field("frame_index", &self.frame_index())
            .field("failed", &self.0.failed)
            .finish()
    }
}

impl Encoder {
    /// Create a new streaming GIF encoder for a `width × height` canvas.
    pub fn new(width: u16, height: u16, config: GifEncoderConfig) -> Result<Self> {
        EncoderCore::new_owned(width, height, config).map(Self)
    }

    /// Create an encoder initialized from decoded [`Metadata`] and [`Limits`].
    ///
    /// Preserves the original global palette, repeat, background color index,
    /// pixel aspect ratio, and comments, using round-trip settings (zero dithering).
    pub fn from_metadata(metadata: &Metadata, limits: Limits) -> Result<Self> {
        let config = GifEncoderConfig::from_metadata(metadata).with_limits(limits);
        Self::new(metadata.width(), metadata.height(), config)
    }

    /// Get the encoder configuration.
    #[inline]
    #[must_use]
    pub fn config(&self) -> &GifEncoderConfig {
        &self.0.config
    }

    /// Number of frames accepted so far (including the lookahead frame).
    #[inline]
    #[must_use]
    pub fn frame_index(&self) -> usize {
        self.0.frame_index
            + usize::from(self.0.pending_frame.is_some())
            + self.0.buffered_frames.len()
    }

    /// Add a frame to the animation.
    pub fn add_frame(&mut self, frame: FrameInput<'_>, pulse: Option<&dyn Pulse>) -> Result<()> {
        self.0.add_frame(frame, pulse)
    }

    pub(crate) fn add_pixel_frame(
        &mut self,
        pixels: PixelBuf,
        width: u16,
        height: u16,
        delay: u16,
        pulse: Option<&dyn Pulse>,
    ) -> Result<()> {
        self.0.add_pixel_frame(pixels, width, height, delay, pulse)
    }

    /// Encoded bytes written so far and not yet handed out.
    #[inline]
    #[must_use]
    pub fn pending_output(&self) -> &[u8] {
        self.0.pending_output()
    }

    /// Mark the first `n` pending bytes as handed out.
    pub fn consume_output(&mut self, n: usize) {
        self.0.consume_output(n);
    }

    /// Append pending output bytes into `into` and mark them handed out.
    pub fn take_output(&mut self, into: &mut Vec<u8>) {
        self.0.take_output(into);
    }

    /// Total bytes already handed out via [`Self::consume_output`] or [`Self::take_output`].
    #[inline]
    #[must_use]
    pub fn handed_out(&self) -> u64 {
        self.0.handed_out()
    }

    pub(crate) fn max_held_frames(&self) -> usize {
        self.0.max_held_frames()
    }

    /// Finish encoding, flush any buffered frames, write the GIF trailer, and return [`EncodedGif`].
    pub fn finish(self, pulse: Option<&dyn Pulse>) -> Result<EncodedGif> {
        self.0.finish(pulse)
    }
}
