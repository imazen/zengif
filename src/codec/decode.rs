//! Unified [`GifDecoderConfig`] (`DecoderConfig` alias) and zencodec decode implementations.

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::string::ToString;
use alloc::sync::Arc;
use alloc::vec::Vec;
use whereat::At;
use zencodec::animation::FrameDuration;
use zencodec::decode::{
    AnimationFrame, Decode as _, DecodeOutput, DecoderConfig as _, OutputInfo, OwnedAnimationFrame,
    SinkError,
};
use zencodec::{CodecError, ImageFormat, ImageInfo, ImageSequence, ResourceLimits};
use zenpixels::{PixelBuf, PixelFormat, PixelView};

use super::{
    DECODE_DESCRIPTORS, GIF_DECODE_CAPS, check_cumulative_pixels, effective_max_total_pixels,
    gif_total_plays, incremental, merge_resource_limits, optional_probe, orient_pixel_buf,
    resolve_orientation, wrap_sink,
};
use crate::{FrameBounds, GifError, Limits, Repeat, decode::SliceDecoder};

/// Unified GIF decoder configuration implementing [`zencodec::decode::DecoderConfig`] directly.
///
/// Also re-exported as `DecoderConfig`.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct GifDecoderConfig {
    limits: Limits,
    zencodec_limits: ResourceLimits,
    frame_bounds: FrameBounds,
}

/// Type alias for [`GifDecoderConfig`].
pub type DecoderConfig = GifDecoderConfig;

impl GifDecoderConfig {
    /// Create a new decoder config with server-safe default limits.
    #[must_use]
    pub fn new() -> Self {
        Self {
            limits: Limits::default(),
            zencodec_limits: ResourceLimits::default(),
            frame_bounds: FrameBounds::Clip,
        }
    }

    /// Set resource limits for decoding.
    #[must_use]
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.frame_bounds = limits.frame_bounds;
        self.limits = limits;
        self
    }

    /// Set how decoding handles frames that extend beyond the logical screen.
    ///
    /// The default is [`FrameBounds::Clip`].
    #[must_use]
    pub fn with_frame_bounds(mut self, frame_bounds: FrameBounds) -> Self {
        self.frame_bounds = frame_bounds;
        self.limits = self.limits.with_frame_bounds(frame_bounds);
        self
    }

    /// Return the effective native [`Limits`] configured on this decoder config.
    #[must_use]
    pub fn effective_limits(&self) -> Limits {
        merge_resource_limits(&self.limits, &self.zencodec_limits)
            .with_frame_bounds(self.frame_bounds)
    }

    /// Start a one-shot native [`crate::DecodeRequest`] bound to this configuration.
    #[must_use]
    pub const fn decode_request(&self) -> crate::DecodeRequest<'_> {
        crate::DecodeRequest::new(self)
    }

    fn build_limits(&self, overrides: Option<&ResourceLimits>) -> Limits {
        let base = self.effective_limits();
        match overrides {
            Some(limits) => merge_resource_limits(&base, limits),
            None => base,
        }
    }

    /// Convenience: probe image header without decoding pixels.
    pub fn probe_header(&self, data: &[u8]) -> Result<ImageInfo, At<CodecError>> {
        use zencodec::decode::DecodeJob as _;
        self.clone().job().probe(data)
    }

    /// Convenience: probe with full parse (counts all frames).
    pub fn probe_full(&self, data: &[u8]) -> Result<ImageInfo, At<CodecError>> {
        use zencodec::decode::DecodeJob as _;
        self.clone().job().probe_full(data)
    }

    /// Convenience: decode first frame via zencodec with default job settings.
    pub fn decode(&self, data: &[u8]) -> Result<DecodeOutput, At<CodecError>> {
        use zencodec::decode::{Decode as _, DecodeJob as _};
        self.clone()
            .job()
            .decoder(Cow::Borrowed(data), &[])?
            .decode()
    }
}

impl Default for GifDecoderConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl zencodec::decode::DecoderConfig for GifDecoderConfig {
    type Error = At<CodecError>;
    type Job<'a> = GifDecodeJob;

    fn formats() -> &'static [ImageFormat] {
        &[ImageFormat::Gif]
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        DECODE_DESCRIPTORS
    }

    fn capabilities() -> &'static zencodec::decode::DecodeCapabilities {
        &GIF_DECODE_CAPS
    }

    fn estimate_decode_resources(
        &self,
        image: &zencodec::estimate::ImageCharacteristics,
        compute: &zencodec::estimate::ComputeEnvironment,
    ) -> zencodec::estimate::ResourceEstimate {
        use zencodec::estimate::{ResourceEstimate, ThreadingInformation};

        let frame_count = image.frame_count().max(1);
        if let Some(est) =
            crate::heuristics::estimate_decode(image.width(), image.height(), frame_count)
        {
            ResourceEstimate::new(est.peak_memory_bytes, est.time_ms as u64)
                .with_peak_memory_bytes_max(est.peak_memory_bytes_max)
                .with_threading(ThreadingInformation::SERIAL)
                .at_cores(compute.cores())
        } else {
            ResourceEstimate::new(u64::MAX, u64::MAX)
                .with_peak_memory_bytes_max(u64::MAX)
                .with_threading(ThreadingInformation::SERIAL)
                .at_cores(compute.cores())
        }
    }

    fn job<'a>(self) -> Self::Job<'a> {
        GifDecodeJob {
            config: self,
            pulse: zencodec::SharedPulse::default(),
            limits: None,
            policy: None,
            start_frame_index: 0,
            orientation: zencodec::OrientationHint::Preserve,
        }
    }
}

// ── GifDecodeJob ─────────────────────────────────────────────────────

/// Per-operation GIF decode job.
pub struct GifDecodeJob {
    config: GifDecoderConfig,
    pulse: zencodec::SharedPulse,
    limits: Option<ResourceLimits>,
    policy: Option<zencodec::decode::DecodePolicy>,
    start_frame_index: u32,
    orientation: zencodec::OrientationHint,
}

impl GifDecodeJob {
    fn build_limits(&self) -> Limits {
        self.config.build_limits(self.limits.as_ref())
    }

    fn check_file_size(&self, data: &[u8]) -> Result<(), At<CodecError>> {
        let size = data.len() as u64;
        if let Some(max) = self.config.limits.max_file_size
            && size > max
        {
            return Err(GifError::FileTooLarge { size, max }.into());
        }
        if let Some(max) = self.config.zencodec_limits.max_input_bytes
            && size > max
        {
            return Err(GifError::FileTooLarge { size, max }.into());
        }
        if let Some(ref job_limits) = self.limits
            && let Some(max) = job_limits.max_input_bytes
            && size > max
        {
            return Err(GifError::FileTooLarge { size, max }.into());
        }
        Ok(())
    }
}

/// Buffered streaming decoder for GIF.
pub struct GifStreamingDecoder {
    pixels: PixelBuf,
    info: ImageInfo,
    y: u32,
    batch_size: u32,
}

impl GifStreamingDecoder {
    const DEFAULT_BATCH: u32 = 16;
}

impl zencodec::decode::StreamingDecode for GifStreamingDecoder {
    type Error = At<CodecError>;

    fn next_batch(&mut self) -> Result<Option<(u32, PixelView<'_>)>, At<CodecError>> {
        let h = self.info.height;
        if self.y >= h {
            return Ok(None);
        }
        let rows = self.batch_size.min(h - self.y);
        let slice = self.pixels.as_view().sub_rows(self.y, rows).map_err(|_| {
            GifError::InvalidEncoderState {
                message: "streaming row range",
            }
        })?;
        let y = self.y;
        self.y += rows;
        Ok(Some((y, slice)))
    }

    fn info(&self) -> &ImageInfo {
        &self.info
    }
}

impl<'a> zencodec::decode::DecodeJob<'a> for GifDecodeJob {
    type Error = At<CodecError>;
    type Dec = GifDecoder<'a>;
    type StreamDec = GifStreamingDecoder;
    type AnimationFrameDec = GifAnimationFrameDecoder;

    fn with_pulse(mut self, pulse: zencodec::SharedPulse) -> Self {
        self.pulse = pulse;
        self
    }

    fn with_limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = Some(limits);
        self
    }

    fn try_set_policy(
        &mut self,
        policy: zencodec::decode::DecodePolicy,
    ) -> Result<(), zencodec::UnsupportedOperation> {
        let supported = match policy.allow_animation {
            Some(allow) => zencodec::decode::DecodePolicy::none().with_allow_animation(allow),
            None => zencodec::decode::DecodePolicy::none(),
        };
        if policy != supported {
            return Err(zencodec::UnsupportedOperation::DecodePolicy);
        }
        self.policy = Some(policy);
        Ok(())
    }

    fn with_orientation(mut self, hint: zencodec::OrientationHint) -> Self {
        self.orientation = hint;
        self
    }

    fn with_start_frame_index(mut self, index: u32) -> Self {
        self.start_frame_index = index;
        self
    }

    fn probe(&self, data: &[u8]) -> Result<ImageInfo, At<CodecError>> {
        self.check_file_size(data)?;

        let gif_limits = self.build_limits();
        let pulse: &dyn how_far::Pulse = &self.pulse;
        let probe = optional_probe(data, &gif_limits, Some(pulse))?;

        let decoder = SliceDecoder::new(data, gif_limits, Some(pulse)).map_err(CodecError::of)?;

        let resolved = resolve_orientation(self.orientation);
        let (width, height) =
            resolved.output_dimensions(decoder.width().into(), decoder.height().into());

        let has_alpha = probe.as_ref().is_none_or(|p| p.has_transparency);

        let mut info = ImageInfo::new(width, height, ImageFormat::Gif).with_alpha(has_alpha);

        if let Some(ref p) = probe {
            info = info
                .with_sequence(if p.is_animated {
                    ImageSequence::Animation {
                        frame_count: Some(p.frame_count),
                        loop_count: Some(gif_total_plays(p.repeat)),
                        random_access: false,
                    }
                } else {
                    ImageSequence::Single
                })
                .with_progressive(p.has_interlacing);
        }
        if let Some(p) = probe {
            info = info.with_source_encoding_details(p);
        }
        Ok(info)
    }

    fn probe_full(&self, data: &[u8]) -> Result<ImageInfo, At<CodecError>> {
        self.check_file_size(data)?;

        let gif_limits = self.build_limits();
        let pulse: &dyn how_far::Pulse = &self.pulse;
        let probe = optional_probe(data, &gif_limits, Some(pulse))?;

        let mut decoder =
            SliceDecoder::new(data, gif_limits, Some(pulse)).map_err(CodecError::of)?;

        let resolved = resolve_orientation(self.orientation);
        let (width, height) =
            resolved.output_dimensions(decoder.width().into(), decoder.height().into());

        let has_alpha = probe.as_ref().is_none_or(|p| p.has_transparency);

        let max_total_pixels =
            effective_max_total_pixels(&self.config.zencodec_limits, self.limits.as_ref());
        let frame_px = u64::from(decoder.width()).saturating_mul(u64::from(decoder.height()));
        let mut cumulative_pixels = 0u64;
        let mut frame_count = 0u32;
        while decoder
            .advance_composited_frame(Some(pulse))
            .map_err(CodecError::of)?
            .is_some()
        {
            cumulative_pixels =
                check_cumulative_pixels(cumulative_pixels, frame_px, max_total_pixels)?;
            frame_count += 1;
        }

        let loop_count = probe.as_ref().map(|p| gif_total_plays(p.repeat));
        let has_interlacing = probe.as_ref().is_some_and(|p| p.has_interlacing);

        let mut info = ImageInfo::new(width, height, ImageFormat::Gif)
            .with_alpha(has_alpha)
            .with_progressive(has_interlacing)
            .with_sequence(if frame_count > 1 {
                ImageSequence::Animation {
                    frame_count: Some(frame_count),
                    loop_count,
                    random_access: false,
                }
            } else {
                ImageSequence::Single
            });

        if let Some(p) = probe {
            info = info.with_source_encoding_details(p);
        }

        Ok(info)
    }

    #[cfg(feature = "inventory")]
    fn inventory(&self, data: &[u8]) -> Result<zencodec::inventory::Inventory, At<CodecError>> {
        use crate::inventory::WalkError;
        self.check_file_size(data)?;
        let stop: &dyn enough::Stop = &self.pulse;
        let max_parts = self
            .build_limits()
            .max_memory
            .map_or(zencodec::inventory::DEFAULT_MAX_PARTS, |m| {
                u32::try_from(m / crate::inventory::BYTES_PER_PART)
                    .unwrap_or(u32::MAX)
                    .min(zencodec::inventory::DEFAULT_MAX_PARTS)
            })
            .max(64);
        let limits = self.build_limits();
        match crate::inventory::walk(data, stop, max_parts, &limits) {
            Ok(inv) => Ok(inv),
            Err(WalkError::Cancelled(reason)) => Err(GifError::Cancelled(reason).into()),
            Err(WalkError::Parts(zencodec::inventory::InventoryError::TooManyParts { max }))
                if max < zencodec::inventory::DEFAULT_MAX_PARTS =>
            {
                let part = crate::inventory::BYTES_PER_PART;
                Err(GifError::MemoryLimitExceeded {
                    current: (u64::from(max) + 1) * part,
                    limit: u64::from(max) * part,
                }
                .into())
            }
            Err(WalkError::Parts(error)) => {
                use zencodec::errors::CategorizedError;
                Err(
                    CodecError::from_parts(Some("zengif"), error.category(), Box::new(error))
                        .into(),
                )
            }
        }
    }

    fn output_info(&self, data: &[u8]) -> Result<OutputInfo, At<CodecError>> {
        self.check_file_size(data)?;
        let gif_limits = self.build_limits();
        let pulse: &dyn how_far::Pulse = &self.pulse;
        let has_alpha =
            optional_probe(data, &gif_limits, Some(pulse))?.is_none_or(|p| p.has_transparency);
        let decoder = SliceDecoder::new(data, gif_limits, Some(pulse)).map_err(CodecError::of)?;
        let resolved = resolve_orientation(self.orientation);
        let (width, height) =
            resolved.output_dimensions(decoder.width().into(), decoder.height().into());

        Ok(
            OutputInfo::full_decode(width, height, PixelFormat::RGBA8_SRGB)
                .with_alpha(has_alpha)
                .with_orientation_applied(resolved),
        )
    }

    fn decoder(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<GifDecoder<'a>, At<CodecError>> {
        Ok(GifDecoder {
            config: self.config,
            pulse: self.pulse,
            limits: self.limits,
            orientation: self.orientation,
            data,
            preferences: GifPreferences::new(preferred),
        })
    }

    fn wrap_sink_error(error: SinkError) -> Self::Error {
        wrap_sink(error)
    }

    fn streaming_decoder(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<GifStreamingDecoder, At<CodecError>> {
        let decoder_obj = self.decoder(data, preferred)?;
        let output = decoder_obj.decode()?;
        let info = output.info().clone();
        Ok(GifStreamingDecoder {
            pixels: output.into_buffer(),
            info,
            y: 0,
            batch_size: GifStreamingDecoder::DEFAULT_BATCH,
        })
    }

    fn animation_frame_decoder(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<GifAnimationFrameDecoder, At<CodecError>> {
        if let Some(ref policy) = self.policy
            && !policy.resolve_animation(true)
        {
            return Err(GifError::from(zencodec::UnsupportedOperation::AnimationDecode).into());
        }
        self.check_file_size(&data)?;
        let limits = self.build_limits();
        let pulse: &dyn how_far::Pulse = &self.pulse;
        enough::Stop::check(&self.pulse).map_err(GifError::Cancelled)?;
        let probe = optional_probe(&data, &limits, Some(pulse))?;
        enough::Stop::check(&self.pulse).map_err(GifError::Cancelled)?;
        let has_alpha = probe.as_ref().is_none_or(|p| p.has_transparency);
        let has_interlacing = probe.as_ref().is_some_and(|p| p.has_interlacing);
        let decoder =
            SliceDecoder::new(data.into_owned(), limits, Some(pulse)).map_err(CodecError::of)?;
        let resolved = resolve_orientation(self.orientation);
        let (width, height) =
            resolved.output_dimensions(decoder.width().into(), decoder.height().into());
        let shared_info = Arc::new(
            ImageInfo::new(width, height, ImageFormat::Gif)
                .with_alpha(has_alpha)
                .with_progressive(has_interlacing)
                .with_sequence(if probe.as_ref().is_some_and(|p| p.is_animated) {
                    ImageSequence::Animation {
                        frame_count: probe.as_ref().map(|p| p.frame_count),
                        loop_count: probe.as_ref().map(|p| gif_total_plays(p.repeat)),
                        random_access: false,
                    }
                } else {
                    ImageSequence::Single
                }),
        );
        let max_total_pixels =
            effective_max_total_pixels(&self.config.zencodec_limits, self.limits.as_ref());
        Ok(GifAnimationFrameDecoder {
            decoder,
            job_pulse: self.pulse,
            failed: false,
            shared_info,
            loop_count: probe.as_ref().map(|p| {
                if p.is_animated {
                    gif_total_plays(p.repeat)
                } else {
                    1
                }
            }),
            converted: None,
            frame_index: 0,
            start_frame_index: self.start_frame_index,
            preferences: GifPreferences::new(preferred),
            orientation: resolved,
            max_total_pixels,
            cumulative_pixels: 0,
        })
    }

    fn dyn_incremental_decoder(
        self,
        preferred: &[PixelFormat],
    ) -> Result<Box<zencodec::decode::DynIncrementalDecoder>, zencodec::decode::BoxedError> {
        let limits = self.build_limits();
        let orientation = resolve_orientation(self.orientation);
        Ok(zencodec::decode::erase_incremental(
            zencodec::decode::FusedIncrementalDecoder::new(incremental::IncrementalGif::new(
                limits,
                self.pulse,
                preferred,
                orientation,
            )),
        ))
    }
}

// ── GifDecoder ───────────────────────────────────────────────────────

/// Single-image GIF decoder (decodes first frame).
pub struct GifDecoder<'a> {
    config: GifDecoderConfig,
    pulse: zencodec::SharedPulse,
    limits: Option<ResourceLimits>,
    orientation: zencodec::OrientationHint,
    data: Cow<'a, [u8]>,
    preferences: GifPreferences,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum GifOutput {
    Rgba,
    Rgb,
    Bgra,
}

impl GifOutput {
    pub(super) const fn format(self) -> PixelFormat {
        match self {
            Self::Rgba => PixelFormat::RGBA8_SRGB,
            Self::Rgb => PixelFormat::RGB8_SRGB,
            Self::Bgra => PixelFormat::BGRA8_SRGB,
        }
    }
}

pub(super) struct GifPreferences {
    with_alpha: GifOutput,
    opaque: GifOutput,
}

impl GifPreferences {
    pub(super) fn new(preferred: &[PixelFormat]) -> Self {
        let candidates = [GifOutput::Rgba, GifOutput::Rgb, GifOutput::Bgra];
        let first = |allow_rgb| {
            preferred
                .iter()
                .find_map(|spec| {
                    candidates.into_iter().find(|&candidate| {
                        (allow_rgb || candidate != GifOutput::Rgb) && candidate.format() == *spec
                    })
                })
                .unwrap_or(GifOutput::Rgba)
        };
        Self {
            with_alpha: first(false),
            opaque: first(true),
        }
    }

    pub(super) fn select(&self, all_opaque: impl FnOnce() -> bool) -> GifOutput {
        if self.with_alpha != self.opaque && all_opaque() {
            self.opaque
        } else {
            self.with_alpha
        }
    }

    pub(super) fn for_canvas(&self, pixels: &[crate::Rgba]) -> GifOutput {
        self.select(|| pixels.iter().all(|pixel| pixel.a == u8::MAX))
    }
}

pub(super) fn convert_decoded_format(mut pixels: PixelBuf, target: GifOutput) -> PixelBuf {
    if target == GifOutput::Rgba || pixels.format() != &PixelFormat::RGBA8_SRGB {
        return pixels;
    }

    match target {
        GifOutput::Rgb => {
            let mut opaque = pixels
                .into_opaque_verified()
                .expect("verified opaque GIF RGBA pixels");
            opaque
                .drop_unused_lane_in_place(zenpixels::ChannelOrder::Rgb)
                .expect("drop opaque alpha lane to RGB8");
            opaque
        }
        GifOutput::Bgra => {
            pixels
                .swizzle_in_place(zenpixels::ChannelOrder::Bgra)
                .expect("in-place RGBA8 -> BGRA8 swizzle");
            pixels
        }
        GifOutput::Rgba => unreachable!(),
    }
}

impl zencodec::decode::Decode for GifDecoder<'_> {
    type Error = At<CodecError>;

    fn decode(self) -> Result<DecodeOutput, At<CodecError>> {
        let size = self.data.len() as u64;

        if let Some(max) = self.config.limits.max_file_size
            && size > max
        {
            return Err(GifError::FileTooLarge { size, max }.into());
        }
        if let Some(max) = self.config.zencodec_limits.max_input_bytes
            && size > max
        {
            return Err(GifError::FileTooLarge { size, max }.into());
        }
        if let Some(ref job_limits) = self.limits
            && let Some(max) = job_limits.max_input_bytes
            && size > max
        {
            return Err(GifError::FileTooLarge { size, max }.into());
        }

        let limits = self.config.build_limits(self.limits.as_ref());
        let max_memory = limits.max_memory;
        let pulse: &dyn how_far::Pulse = &self.pulse;
        let source_probe = optional_probe(&self.data, &limits, Some(pulse))?;
        let max_total_pixels =
            effective_max_total_pixels(&self.config.zencodec_limits, self.limits.as_ref());
        let mut decoder =
            SliceDecoder::new(self.data, limits, Some(pulse)).map_err(CodecError::of)?;
        check_cumulative_pixels(
            0,
            u64::from(decoder.width()).saturating_mul(u64::from(decoder.height())),
            max_total_pixels,
        )?;

        let buf = decoder
            .take_next_canvas(Some(pulse))
            .map_err(CodecError::of)?
            .ok_or(GifError::UnexpectedEof)?;
        let format = self
            .preferences
            .for_canvas(buf.as_contiguous_transmute().expect("packed RGBA canvas"));

        let has_alpha = source_probe.as_ref().is_none_or(|p| p.has_transparency);
        let has_interlacing = source_probe.as_ref().is_some_and(|p| p.has_interlacing);

        let buf = convert_decoded_format(buf, format);
        let resolved = resolve_orientation(self.orientation);
        let buf = if resolved.is_identity() {
            buf
        } else {
            let bpp = buf.format().layout().bytes_per_pixel() as u64;
            let needed = u64::from(buf.width())
                .saturating_mul(u64::from(buf.height()))
                .saturating_mul(bpp)
                .saturating_mul(2);
            if let Some(limit) = max_memory
                && needed > limit
            {
                return Err(GifError::MemoryLimitExceeded {
                    current: needed,
                    limit,
                }
                .into());
            }
            orient_pixel_buf(buf, resolved, &self.pulse)?
        };
        let (width, height) = (buf.width(), buf.height());

        let info = ImageInfo::new(width, height, ImageFormat::Gif)
            .with_alpha(has_alpha)
            .with_progressive(has_interlacing)
            .with_sequence(if source_probe.as_ref().is_some_and(|p| p.is_animated) {
                ImageSequence::Animation {
                    frame_count: source_probe.as_ref().map(|p| p.frame_count),
                    loop_count: source_probe.as_ref().map(|p| gif_total_plays(p.repeat)),
                    random_access: false,
                }
            } else {
                ImageSequence::Single
            });

        let mut output = DecodeOutput::new(buf, info);
        if let Some(probe) = source_probe {
            output = output.with_source_encoding_details(probe);
        }
        Ok(output)
    }
}

// ── GifAnimationFrameDecoder ──────────────────────────────────────────────

/// Animation GIF decoder — yields frames one at a time.
pub struct GifAnimationFrameDecoder {
    pub(super) decoder: SliceDecoder<Vec<u8>>,
    job_pulse: zencodec::SharedPulse,
    failed: bool,
    shared_info: Arc<ImageInfo>,
    loop_count: Option<u32>,
    converted: Option<PixelBuf>,
    frame_index: u32,
    start_frame_index: u32,
    preferences: GifPreferences,
    orientation: zencodec::Orientation,
    max_total_pixels: Option<u64>,
    cumulative_pixels: u64,
}

impl GifAnimationFrameDecoder {
    fn advance(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Option<(u32, FrameDuration)>, At<CodecError>> {
        if self.failed {
            return Err(GifError::InvalidEncoderState {
                message: "animation decoder failed",
            }
            .into());
        }
        self.failed = true;
        let frame_px =
            u64::from(self.decoder.width()).saturating_mul(u64::from(self.decoder.height()));
        if self.cumulative_pixels == 0 {
            check_cumulative_pixels(0, frame_px, self.max_total_pixels)?;
        }
        let job = self.job_pulse.clone();
        let stop = crate::stop::AnimationStops(&job, &pulse);
        let combined = how_far::StopOnly::borrowed(&stop);
        loop {
            enough::Stop::check(&stop).map_err(GifError::Cancelled)?;
            let Some((_index, delay)) = self
                .decoder
                .advance_composited_frame(Some(&combined))
                .map_err(CodecError::of)?
            else {
                self.converted = None;
                self.failed = false;
                return Ok(None);
            };
            self.cumulative_pixels =
                check_cumulative_pixels(self.cumulative_pixels, frame_px, self.max_total_pixels)?;
            let index = self.frame_index;
            self.frame_index += 1;
            if index >= self.start_frame_index {
                self.failed = false;
                let duration =
                    FrameDuration::new(u64::from(delay), 100).expect("GIF clock is nonzero");
                return Ok(Some((index, duration)));
            }
        }
    }

    fn convert_canvas(&mut self, format: GifOutput) -> Result<(), At<CodecError>> {
        let canvas = self.decoder.canvas_view();
        let src = canvas.as_contiguous_bytes().expect("packed RGBA canvas");
        let spec = format.format();
        if self.converted.as_ref().is_none_or(|buf| {
            buf.format() != &spec
                || (buf.width(), buf.height()) != (canvas.width(), canvas.height())
        }) {
            self.converted = None;
            let requested = (src.len() as u64 / 4) * spec.layout().bytes_per_pixel() as u64;
            self.converted = Some(
                PixelBuf::new_raw_zeroed(canvas.width(), canvas.height(), spec)
                    .map_err(|_| GifError::AllocationFailed { requested })?,
            );
        }
        let mut view = self
            .converted
            .as_mut()
            .expect("GIF output buffer")
            .as_view_mut();
        let dst = view.as_contiguous_bytes_mut().expect("packed GIF output");
        match format {
            GifOutput::Rgb => garb::bytes::rgba_to_rgb(src, dst),
            GifOutput::Bgra => garb::bytes::rgba_to_bgra(src, dst),
            GifOutput::Rgba => unreachable!(),
        }
        .expect("GIF staging matches packed canvas dimensions");
        Ok(())
    }
}

impl zencodec::decode::AnimationFrameDecoder for GifAnimationFrameDecoder {
    type Error = At<CodecError>;

    fn wrap_sink_error(err: SinkError) -> At<CodecError> {
        GifError::SinkWrite {
            message: err.to_string(),
        }
        .into()
    }

    fn info(&self) -> &ImageInfo {
        &self.shared_info
    }

    fn frame_count(&self) -> Option<u32> {
        let count = self.decoder.metadata().frame_count();
        if count > 0 { Some(count as u32) } else { None }
    }

    fn loop_count(&self) -> Option<u32> {
        self.loop_count.or_else(|| {
            (self.frame_index > 0).then(|| match self.decoder.metadata().repeat() {
                Repeat::Infinite => 0,
                Repeat::Count(n) => u32::from(n) + 1,
                Repeat::Once => 1,
            })
        })
    }

    fn render_next_frame(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Option<AnimationFrame<'_>>, At<CodecError>> {
        let Some((index, duration)) = self.advance(pulse)? else {
            return Ok(None);
        };
        let format = self.preferences.for_canvas(self.decoder.canvas_pixels());
        let view = if format == GifOutput::Rgba && self.orientation.is_identity() {
            self.decoder.canvas_view()
        } else {
            let job = self.job_pulse.clone();
            let stop = crate::stop::AnimationStops(&job, &pulse);
            if format == GifOutput::Rgba {
                let copy = self.decoder.copy_canvas().map_err(|e| {
                    self.failed = true;
                    CodecError::of(e)
                })?;
                match orient_pixel_buf(copy, self.orientation, &stop) {
                    Ok(buf) => self.converted = Some(buf),
                    Err(err) => {
                        self.failed = true;
                        return Err(err);
                    }
                }
            } else {
                if let Err(err) = self.convert_canvas(format) {
                    self.failed = true;
                    return Err(err);
                }
                if !self.orientation.is_identity() {
                    let buf = self.converted.take().expect("GIF output buffer");
                    match orient_pixel_buf(buf, self.orientation, &stop) {
                        Ok(oriented) => self.converted = Some(oriented),
                        Err(err) => {
                            self.failed = true;
                            return Err(err);
                        }
                    }
                }
            }
            self.converted
                .as_ref()
                .expect("GIF output buffer")
                .as_view()
        };
        Ok(Some(AnimationFrame::with_duration(view, duration, index)))
    }

    fn render_next_frame_owned(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Option<OwnedAnimationFrame>, At<CodecError>> {
        let Some((index, duration)) = self.advance(pulse)? else {
            return Ok(None);
        };
        let format = self.preferences.for_canvas(self.decoder.canvas_pixels());
        let mut buf = if format == GifOutput::Rgba {
            self.decoder.copy_canvas().map_err(|e| {
                self.failed = true;
                CodecError::of(e)
            })?
        } else {
            if let Err(err) = self.convert_canvas(format) {
                self.failed = true;
                return Err(err);
            }
            self.converted.take().expect("GIF output buffer")
        };
        if !self.orientation.is_identity() {
            let job = self.job_pulse.clone();
            let stop = crate::stop::AnimationStops(&job, &pulse);
            buf = match orient_pixel_buf(buf, self.orientation, &stop) {
                Ok(oriented) => oriented,
                Err(err) => {
                    self.failed = true;
                    return Err(err);
                }
            };
        }
        Ok(Some(OwnedAnimationFrame::with_duration(
            buf, duration, index,
        )))
    }

    fn render_next_frame_to_sink(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
        sink: &mut dyn zencodec::decode::DecodeRowSink,
    ) -> Result<Option<OutputInfo>, Self::Error> {
        let output = zencodec::helpers::copy_frame_to_sink(self, pulse, sink)?;
        Ok(output.map(|info| info.with_orientation_applied(self.orientation)))
    }
}
