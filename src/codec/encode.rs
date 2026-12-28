//! zencodec encoder trait implementations directly on [`crate::GifEncoderConfig`].

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::vec::Vec;
use whereat::At;
use zencodec::encode::{
    DecodeComplexity, DecodeComplexityError, DecodeComplexityOption, Effort, EffortError,
    EffortSupport, EncodeOutput, EncodeParams, EncodeParamsError, OperatingPoint,
};
use zencodec::estimate::ImageCharacteristics;
use zencodec::{CodecError, ImageFormat, Metadata, ResourceLimits};
use zenpixels::{ChannelOrder, PixelBuf, PixelFormat, PixelView, SampleType};

use super::{
    ENCODE_DESCRIPTORS, GIF_ENCODE_CAPS, check_cumulative_pixels, effective_max_total_pixels,
    gif_input_cicp, merge_resource_limits, operating_point, validate_gif_output_color,
};
use crate::{GifEncoderConfig, GifError, Limits, Repeat};

impl GifEncoderConfig {
    pub(super) fn with_generic_quality_inner(mut self, quality: f32) -> Self {
        let clamped = quality.clamp(0.0, 100.0);
        self.generic_quality = Some(clamped);
        self.quality = (clamped as u8).clamp(1, 100);
        self
    }

    pub(super) fn generic_quality_inner(&self) -> Option<f32> {
        self.generic_quality
    }

    pub(super) fn with_lossless_inner(mut self, lossless: bool) -> Self {
        self.generic_lossless = Some(lossless);
        if lossless {
            self.lossy_tolerance = 0;
            self.generic_quality = Some(100.0);
            self.quality = 100;
        }
        self
    }

    pub(super) fn is_lossless_inner(&self) -> Option<bool> {
        self.generic_lossless
    }
}

impl zencodec::encode::EncoderConfig for GifEncoderConfig {
    type Error = At<CodecError>;
    type Job = GifEncodeJob;

    fn format() -> ImageFormat {
        ImageFormat::Gif
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        ENCODE_DESCRIPTORS
    }

    fn capabilities() -> &'static zencodec::encode::EncodeCapabilities {
        &GIF_ENCODE_CAPS
    }

    fn with_fidelity(self, fidelity: zencodec::encode::Fidelity) -> Self {
        use zencodec::encode::{Fidelity, LossyTarget};
        match fidelity {
            Fidelity::Lossless => self.with_lossless_inner(true),
            Fidelity::Lossy(LossyTarget::CodecSpecificQuality(q)) => self
                .with_lossless_inner(false)
                .with_generic_quality_inner(q),
            Fidelity::Lossy(LossyTarget::ApproxSsim2(s)) => self
                .with_lossless_inner(false)
                .with_generic_quality_inner(s),
            Fidelity::Lossy(LossyTarget::ApproxButteraugli(d)) => {
                let q = (100.0 - 12.0 * d).clamp(0.0, 100.0);
                self.with_lossless_inner(false)
                    .with_generic_quality_inner(q)
            }
            _ => self.with_lossless_inner(false),
        }
    }

    fn resolved_target_fidelity(&self) -> Option<zencodec::encode::Fidelity> {
        use zencodec::encode::Fidelity;
        if self.is_lossless_inner() == Some(true) {
            Some(Fidelity::Lossless)
        } else {
            self.generic_quality_inner().map(Fidelity::codec_quality)
        }
    }

    fn with_generic_effort(self, effort: i32) -> Self {
        let [min, max] = operating_point::SAMPLE_RANGE;
        if self.effort_support().is_supported() {
            let mut config = self;
            config.effort = Some(Effort::CodecSpecific(effort.clamp(min, max)));
            config
        } else {
            self
        }
    }

    fn generic_effort(&self) -> Option<i32> {
        self.native_effort()
    }

    fn try_with_effort(self, effort: Effort) -> Result<Self, EffortError> {
        self.set_effort(effort)
    }

    fn effort(&self) -> Option<Effort> {
        self.effort
    }

    fn supported_efforts(&self) -> EffortSupport {
        self.effort_support()
    }

    fn try_with_decode_complexity(
        mut self,
        tier: DecodeComplexity,
    ) -> Result<Self, DecodeComplexityError> {
        operating_point::check_decode_complexity(tier)?;
        self.decode_complexity = Some(tier);
        Ok(self)
    }

    fn decode_complexity(&self) -> Option<DecodeComplexity> {
        self.decode_complexity
    }

    fn supported_decode_complexities(&self) -> Cow<'static, [DecodeComplexityOption]> {
        operating_point::decode_options()
    }

    fn try_with_params(self, params: &EncodeParams) -> Result<Self, EncodeParamsError> {
        self.configure(params).map(|(config, _)| config)
    }

    fn try_resolve_operating_point(
        &self,
        image: &ImageCharacteristics,
    ) -> Result<OperatingPoint, EncodeParamsError> {
        self.resolve_point(image)
    }

    fn try_resolve_operating_point_with(
        &self,
        params: &EncodeParams,
        image: &ImageCharacteristics,
    ) -> Result<OperatingPoint, EncodeParamsError> {
        let (config, adjustments) = self.clone().configure(params)?;
        let mut point = config.resolve_point(image)?;
        if let Some(fidelity) = params.fidelity() {
            point = point.with_requested_fidelity(fidelity);
        }
        if let Some(effort) = operating_point::requested_effort(params) {
            point = point.with_requested_effort(effort);
        }
        if let Some(tier) = params.decode_complexity() {
            point = point.with_requested_decode_complexity(tier);
        }
        for adjustment in adjustments {
            point = point.with_adjustment(adjustment);
        }
        Ok(point)
    }

    fn estimate_encode_resources(
        &self,
        image: &zencodec::estimate::ImageCharacteristics,
        compute: &zencodec::estimate::ComputeEnvironment,
    ) -> zencodec::estimate::ResourceEstimate {
        use zencodec::estimate::{ResourceEstimate, ThreadingInformation};

        let frame_count = image.frame_count().max(1);
        let backend = self.resolve_quantizer_backend().ok().flatten();
        let input = image.uncompressed_frame_bytes();
        const PARALLEL_QUANTIZER_PAGE_ALLOWANCE: u64 = 8 << 20;

        if let Some(est) =
            crate::heuristics::estimate_encode(image.width(), image.height(), frame_count, backend)
        {
            ResourceEstimate::new(
                est.peak_memory_bytes.saturating_add(input),
                est.time_ms as u64,
            )
            .with_peak_memory_bytes_max(
                est.peak_memory_bytes_max
                    .saturating_add(input)
                    .saturating_add(PARALLEL_QUANTIZER_PAGE_ALLOWANCE),
            )
            .with_threading(ThreadingInformation::SERIAL)
            .at_cores(compute.cores())
        } else {
            ResourceEstimate::new(u64::MAX, u64::MAX)
                .with_peak_memory_bytes_max(u64::MAX)
                .with_threading(ThreadingInformation::SERIAL)
                .at_cores(compute.cores())
        }
    }

    fn job(self) -> GifEncodeJob {
        GifEncodeJob {
            config: self,
            pulse: zencodec::SharedPulse::default(),
            limits: None,
            policy: None,
            metadata: None,
            canvas_size: None,
            loop_count: None,
        }
    }
}

// ── GifEncodeJob ─────────────────────────────────────────────────────

/// Per-operation GIF encode job.
pub struct GifEncodeJob {
    config: GifEncoderConfig,
    pulse: zencodec::SharedPulse,
    limits: Option<ResourceLimits>,
    pub(super) policy: Option<zencodec::encode::EncodePolicy>,
    metadata: Option<Metadata>,
    canvas_size: Option<(u32, u32)>,
    loop_count: Option<Option<u32>>,
}

impl zencodec::encode::EncodeJob for GifEncodeJob {
    type Error = At<CodecError>;
    type Enc = GifEncoder;
    type RowEnc = zencodec::encode::Unsupported<Self::Error>;
    type AnimationFrameEnc = GifAnimationFrameEncoder;

    fn with_pulse(mut self, pulse: zencodec::SharedPulse) -> Self {
        self.pulse = pulse;
        self
    }

    fn try_set_policy(
        &mut self,
        policy: zencodec::encode::EncodePolicy,
    ) -> Result<(), zencodec::UnsupportedOperation> {
        let supported = match policy.color {
            Some(color) => zencodec::encode::EncodePolicy::none().with_color(color),
            None => zencodec::encode::EncodePolicy::none(),
        };
        if policy != supported {
            return Err(zencodec::UnsupportedOperation::EncodePolicy);
        }
        self.policy = Some(policy);
        Ok(())
    }

    fn with_unfiltered_metadata(mut self, meta: Metadata) -> Self {
        self.metadata = Some(meta);
        self
    }

    fn try_set_metadata_policy(
        &mut self,
        meta: Metadata,
        policy: zencodec::MetadataPolicy,
    ) -> Result<(), zencodec::encode::BoxedError> {
        if zenmeta::metadata::filter(&meta, &policy) != Metadata::none() {
            let error: At<CodecError> =
                GifError::from(zencodec::UnsupportedOperation::MetadataRetention).into();
            return Err(Box::new(error));
        }
        self.metadata = None;
        Ok(())
    }

    fn with_limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = Some(limits);
        self
    }

    fn with_canvas_size(mut self, width: u32, height: u32) -> Self {
        self.canvas_size = Some((width, height));
        self
    }

    fn with_loop_count(mut self, count: Option<u32>) -> Self {
        self.loop_count = Some(count);
        self
    }

    fn encoder(self) -> Result<GifEncoder, At<CodecError>> {
        validate_gif_output_color(self.metadata.as_ref(), self.policy.as_ref())?;
        Ok(GifEncoder {
            config: self.config,
            pulse: self.pulse,
            limits: self.limits,
            metadata: self.metadata,
        })
    }

    fn row_encoder(
        self,
        _declaration: &zencodec::encode::EncodeDeclaration,
    ) -> Result<Self::RowEnc, Self::Error> {
        Err(GifError::from(zencodec::UnsupportedOperation::RowLevelEncode).into())
    }

    fn animation_frame_encoder(self) -> Result<GifAnimationFrameEncoder, At<CodecError>> {
        let mut config = self.config;
        if let Some(count) = self.loop_count {
            config.repeat = match count {
                Some(0) => Repeat::Infinite,
                Some(1) | None => Repeat::Once,
                Some(n) => Repeat::Count(u16::try_from(n - 1).map_err(|_| {
                    GifError::InvalidEncoderState {
                        message: "GIF supports at most 65536 total animation plays",
                    }
                })?),
            };
        }
        validate_gif_output_color(self.metadata.as_ref(), self.policy.as_ref())?;
        let base = merge_resource_limits(&config.limits, &config.zencodec_limits);
        let gif_limits = match self.limits {
            Some(ref job_limits) => merge_resource_limits(&base, job_limits),
            None => base,
        };
        let max_total_pixels =
            effective_max_total_pixels(&config.zencodec_limits, self.limits.as_ref());
        Ok(GifAnimationFrameEncoder {
            config,
            gif_limits,
            max_total_pixels,
            cumulative_pixels: 0,
            canvas_size: self.canvas_size,
            encoder: None,
            has_frames: false,
            pulse: self.pulse,
            metadata: self.metadata,
            declared_spec: None,
            declared_frames: None,
            pushed: 0,
            timing: GIF_TIMING,
        })
    }
}

// ── GifEncoder ───────────────────────────────────────────────────────

/// Single-image GIF encoder.
pub struct GifEncoder {
    config: GifEncoderConfig,
    pulse: zencodec::SharedPulse,
    limits: Option<ResourceLimits>,
    metadata: Option<Metadata>,
}

impl GifEncoder {
    fn build_limits(&self) -> Limits {
        let base = merge_resource_limits(&self.config.limits, &self.config.zencodec_limits);
        match self.limits {
            Some(ref job_limits) => merge_resource_limits(&base, job_limits),
            None => base,
        }
    }

    fn do_encode(
        &self,
        rgba_pixels: PixelBuf,
        w: u16,
        h: u16,
    ) -> Result<EncodeOutput, At<CodecError>> {
        let effective_limits = match &self.limits {
            Some(job_limits) => job_limits,
            None => &self.config.zencodec_limits,
        };
        check_cumulative_pixels(
            0,
            u64::from(w).saturating_mul(u64::from(h)),
            effective_max_total_pixels(&self.config.zencodec_limits, self.limits.as_ref()),
        )?;
        let estimated_mem = u64::from(w) * u64::from(h) * 4;
        if let Some(max_mem) = effective_limits.max_memory_bytes
            && estimated_mem > max_mem
        {
            return Err(GifError::MemoryLimitExceeded {
                current: estimated_mem,
                limit: max_mem,
            }
            .into());
        }

        let limits = self.build_limits();
        let image = ImageCharacteristics::new(w.into(), h.into(), ENCODE_DESCRIPTORS[0].clone());
        let mut settings = self
            .config
            .encoder_settings(Some(&image))
            .map_err(|_| GifError::from(zencodec::UnsupportedOperation::Effort))?
            .into_owned();
        settings.limits = limits;
        let pulse: &dyn how_far::Pulse = &self.pulse;
        let mut encoder = crate::Encoder::new(w, h, settings).map_err(CodecError::of)?;
        encoder
            .add_pixel_frame(rgba_pixels, w, h, 0, Some(pulse))
            .map_err(CodecError::of)?;
        let encoded = encoder.finish(Some(pulse)).map_err(CodecError::of)?;

        Ok(EncodeOutput::new(encoded.into_vec(), ImageFormat::Gif))
    }
}

impl zencodec::encode::Encoder for GifEncoder {
    type Error = At<CodecError>;

    fn reject(op: zencodec::UnsupportedOperation) -> At<CodecError> {
        GifError::from(op).into()
    }

    fn encode(self, pixels: PixelView<'_>) -> Result<EncodeOutput, At<CodecError>> {
        validate_gif_metadata(pixels.format(), self.metadata.as_ref())?;
        let (rgba, w, h) =
            pixels_to_gif_rgba(&pixels, &self.pulse, self.build_limits().max_memory)?;
        self.do_encode(rgba, w, h)
    }
}

fn validate_input_spec(spec: &PixelFormat) -> Result<(), At<CodecError>> {
    if ENCODE_DESCRIPTORS.contains(spec) {
        return Ok(());
    }
    Err(GifError::from(zencodec::UnsupportedOperation::PixelFormat).into())
}

fn pixels_to_gif_rgba(
    pixels: &PixelView<'_>,
    stop: &dyn enough::Stop,
    max_bytes: Option<u64>,
) -> Result<(PixelBuf, u16, u16), At<CodecError>> {
    stop.check().map_err(GifError::Cancelled)?;
    let invalid = |message| GifError::InvalidEncoderState { message };
    let desc = pixels.format();
    validate_input_spec(desc)?;
    let w = u16::try_from(pixels.width()).map_err(|_| invalid("GIF width exceeds 65535"))?;
    let h = u16::try_from(pixels.height()).map_err(|_| invalid("GIF height exceeds 65535"))?;
    if w == 0 || h == 0 {
        return Err(invalid("GIF canvas must be nonempty").into());
    }
    let count = usize::from(w)
        .checked_mul(usize::from(h))
        .ok_or_else(|| invalid("pixel count overflow"))?;
    let bytes = (count as u64) * 4;
    if let Some(limit) = max_bytes
        && bytes > limit
    {
        return Err(GifError::MemoryLimitExceeded {
            current: bytes,
            limit,
        }
        .into());
    }
    let mut rgba = PixelBuf::new_raw_zeroed(w.into(), h.into(), PixelFormat::RGBA8_SRGB)
        .map_err(|_| GifError::AllocationFailed { requested: bytes })?;
    let mut output = rgba.as_view_mut();
    let bpp = desc.layout().bytes_per_pixel();
    for y in 0..pixels.height() {
        stop.check().map_err(GifError::Cancelled)?;
        let row = output.row_mut(y);
        for (pixel, dst) in pixels
            .row(y)
            .chunks_exact(bpp)
            .zip(row.as_chunks_mut::<4>().0)
        {
            let value = match (desc.layout().sample(), desc.layout().order()) {
                (SampleType::U8, ChannelOrder::Rgb) => {
                    crate::Rgba::rgb(pixel[0], pixel[1], pixel[2])
                }
                (SampleType::U8, ChannelOrder::Gray) => {
                    crate::Rgba::rgb(pixel[0], pixel[0], pixel[0])
                }
                (
                    SampleType::U8,
                    ChannelOrder::Rgba
                    | ChannelOrder::Bgra
                    | ChannelOrder::Rgbx
                    | ChannelOrder::Bgrx,
                ) => {
                    let (r, b) = if desc.layout().order().is_bgr() {
                        (pixel[2], pixel[0])
                    } else {
                        (pixel[0], pixel[2])
                    };
                    let a = if desc.layout().order().has_padding_slot() {
                        255
                    } else {
                        pixel[3]
                    };
                    crate::Rgba::new(r, pixel[1], b, a)
                }
                (SampleType::F32, layout) => {
                    let mut channels = [0.0; 4];
                    for (i, bytes) in pixel.as_chunks::<4>().0.iter().enumerate() {
                        let value = f32::from_ne_bytes(*bytes);
                        if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                            return Err(invalid("GIF linear float input must be finite SDR in 0..1; choose tone mapping or clipping explicitly").into());
                        }
                        channels[i] = value;
                    }
                    let to_srgb = linear_srgb::default::linear_to_srgb_u8;
                    if layout == ChannelOrder::Gray {
                        let value = to_srgb(channels[0]);
                        crate::Rgba::rgb(value, value, value)
                    } else {
                        let a = if layout == ChannelOrder::Rgba {
                            (channels[3] * 255.0 + 0.5) as u8
                        } else {
                            255
                        };
                        crate::Rgba::new(
                            to_srgb(channels[0]),
                            to_srgb(channels[1]),
                            to_srgb(channels[2]),
                            a,
                        )
                    }
                }
                _ => return Err(invalid("unsupported pixel format for GIF encoding").into()),
            };
            dst.copy_from_slice(bytemuck::bytes_of(&value));
        }
    }
    Ok((rgba, w, h))
}

fn validate_gif_metadata(
    spec: &PixelFormat,
    metadata: Option<&Metadata>,
) -> Result<(), At<CodecError>> {
    if metadata.is_some_and(|m| {
        m.icc_profile.is_some() || m.cicp.is_some_and(|c| Some(c) != gif_input_cicp(spec))
    }) {
        return Err(GifError::InvalidEncoderState {
            message: "resolve source ICC and conflicting color metadata before GIF encoding",
        }
        .into());
    }
    Ok(())
}

// ── GifAnimationFrameEncoder ──────────────────────────────────────────────

/// Animation GIF encoder — streams frames to the underlying `'static` [`crate::Encoder`].
pub struct GifAnimationFrameEncoder {
    config: GifEncoderConfig,
    gif_limits: Limits,
    max_total_pixels: Option<u64>,
    cumulative_pixels: u64,
    canvas_size: Option<(u32, u32)>,
    encoder: Option<crate::Encoder>,
    has_frames: bool,
    pulse: zencodec::SharedPulse,
    metadata: Option<Metadata>,
    declared_spec: Option<PixelFormat>,
    declared_frames: Option<u32>,
    pushed: u32,
    timing: zencodec::animation::TimingQuantizer,
}

const GIF_TIMING: zencodec::animation::TimingQuantizer =
    match zencodec::animation::TimingQuantizer::new(100, u16::MAX as u64) {
        Ok(q) => q,
        Err(_) => panic!("GIF timing clock is nonzero"),
    };

impl GifAnimationFrameEncoder {
    fn ensure_encoder(
        &mut self,
        frame_w: u16,
        frame_h: u16,
        frame_count: Option<u32>,
    ) -> Result<&mut crate::Encoder, At<CodecError>> {
        if self.encoder.is_none() {
            let (w, h) = (frame_w, frame_h);
            let image = frame_count.map(|count| {
                ImageCharacteristics::new(w.into(), h.into(), ENCODE_DESCRIPTORS[0].clone())
                    .with_frame_count(count)
            });
            let mut settings = self
                .config
                .encoder_settings(image.as_ref())
                .map_err(|_| GifError::from(zencodec::UnsupportedOperation::Effort))?
                .into_owned();
            settings.limits = self.gif_limits.clone();

            let enc = crate::Encoder::new(w, h, settings).map_err(CodecError::of)?;
            self.encoder = Some(enc);
        }
        Ok(self.encoder.as_mut().unwrap())
    }
}

impl zencodec::encode::AnimationFrameEncoder for GifAnimationFrameEncoder {
    type Error = At<CodecError>;

    fn reject(op: zencodec::UnsupportedOperation) -> At<CodecError> {
        GifError::from(op).into()
    }

    fn push_frame_exact(
        &mut self,
        pixels: PixelView<'_>,
        duration: zencodec::animation::FrameDuration,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), At<CodecError>> {
        let delay_cs = duration
            .ticks_at(100)
            .ok()
            .and_then(|v| u16::try_from(v).ok())
            .ok_or_else(|| Self::reject(zencodec::UnsupportedOperation::AnimationTiming))?;
        self.push_frame_centiseconds(pixels, delay_cs, pulse)
    }

    fn push_frame(
        &mut self,
        pixels: PixelView<'_>,
        duration: zencodec::animation::FrameDuration,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<zencodec::animation::FrameDuration, At<CodecError>> {
        let mut next = self.timing.clone();
        let encoded = next
            .quantize(duration)
            .map_err(|_| Self::reject(zencodec::UnsupportedOperation::AnimationTiming))?;
        self.push_frame_exact(pixels, encoded, pulse)?;
        self.timing = next;
        Ok(encoded)
    }

    fn begin(
        &mut self,
        width: u32,
        height: u32,
        descriptor: PixelFormat,
        frame_count: Option<u32>,
    ) -> Result<zencodec::encode::AnimationOutputTiming, At<CodecError>> {
        use zencodec::encode::AnimationOutputTiming;
        let refuse = |message: &'static str| -> At<CodecError> {
            GifError::InvalidEncoderState { message }.into()
        };
        if self.declared_spec.is_some() {
            return Err(refuse("begin called twice"));
        }
        if self.has_frames {
            return Err(refuse("begin after push_frame"));
        }
        if width == 0 || height == 0 || width > u32::from(u16::MAX) || height > u32::from(u16::MAX)
        {
            return Err(refuse("GIF canvas must be 1 to 65535 pixels on each side"));
        }
        if self.canvas_size.is_some_and(|c| c != (width, height)) {
            return Err(refuse("begin: canvas differs from with_canvas_size"));
        }
        if frame_count == Some(0) {
            return Err(refuse("GIF needs at least one frame"));
        }
        let declaration = zencodec::encode::EncodeDeclaration::new(width, height, descriptor);
        declaration
            .validate_format()
            .map_err(|_| GifError::from(zencodec::UnsupportedOperation::PixelFormat))?;
        validate_input_spec(&declaration.pixel_format)?;
        validate_gif_metadata(&declaration.pixel_format, self.metadata.as_ref())?;
        let held = self
            .ensure_encoder(width as u16, height as u16, frame_count)?
            .max_held_frames();
        self.canvas_size = Some((width, height));
        self.declared_spec = Some(declaration.pixel_format);
        self.declared_frames = frame_count;
        let lag = u32::try_from(held).unwrap_or(u32::MAX);
        if frame_count.is_some_and(|n| lag >= n) {
            return Ok(AnimationOutputTiming::AT_FINISH);
        }
        Ok(AnimationOutputTiming::streaming(lag))
    }

    fn pending_output(&self) -> &[u8] {
        self.encoder.as_ref().map_or(&[], |e| e.pending_output())
    }

    fn consume_output(&mut self, n: usize) {
        if let Some(e) = &mut self.encoder {
            e.consume_output(n);
        }
    }

    fn take_output(&mut self, into: &mut Vec<u8>) {
        if let Some(e) = &mut self.encoder {
            e.take_output(into);
        }
    }

    fn finish(self, pulse: Option<&dyn zencodec::Pulse>) -> Result<EncodeOutput, At<CodecError>> {
        self.finish_inner(pulse)
    }
}

impl GifAnimationFrameEncoder {
    fn push_frame_centiseconds(
        &mut self,
        pixels: PixelView<'_>,
        delay_cs: u16,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), At<CodecError>> {
        let job = self.pulse.clone();
        let stop = crate::stop::AnimationStops(&job, &pulse);
        let combined = how_far::StopOnly::borrowed(&stop);
        enough::Stop::check(&stop).map_err(GifError::Cancelled)?;
        if pixels.width() == 0
            || pixels.height() == 0
            || self
                .canvas_size
                .is_some_and(|size| size != (pixels.width(), pixels.height()))
        {
            return Err(GifError::InvalidEncoderState {
                message: "animation frame must match its nonempty canvas",
            }
            .into());
        }
        if self
            .declared_spec
            .as_ref()
            .is_some_and(|spec| spec != pixels.format())
        {
            return Err(GifError::from(zencodec::UnsupportedOperation::PixelFormat).into());
        }
        validate_gif_metadata(pixels.format(), self.metadata.as_ref())?;
        if let Some(n) = self.declared_frames
            && self.pushed >= n
        {
            return Err(GifError::InvalidEncoderState {
                message: "more frames than begin declared",
            }
            .into());
        }
        let frame_px = u64::from(pixels.width()).saturating_mul(u64::from(pixels.height()));
        let next_total_pixels =
            check_cumulative_pixels(self.cumulative_pixels, frame_px, self.max_total_pixels)?;
        let (rgba, w, h) = pixels_to_gif_rgba(&pixels, &stop, self.gif_limits.max_memory)?;

        let enc = self.ensure_encoder(w, h, None)?;
        enc.add_pixel_frame(rgba, w, h, delay_cs, Some(&combined))
            .map_err(CodecError::of)?;
        let total = enc.handed_out() + enc.pending_output().len() as u64;
        self.gif_limits
            .check_output_bytes(total)
            .map_err(CodecError::of)?;
        self.has_frames = true;
        self.canvas_size = Some((u32::from(w), u32::from(h)));
        self.pushed += 1;
        self.cumulative_pixels = next_total_pixels;
        Ok(())
    }

    fn finish_inner(
        self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<EncodeOutput, At<CodecError>> {
        let stop = crate::stop::AnimationStops(&self.pulse, &pulse);
        let combined = how_far::StopOnly::borrowed(&stop);
        enough::Stop::check(&stop).map_err(GifError::Cancelled)?;
        if let Some(n) = self.declared_frames
            && self.pushed != n
        {
            return Err(GifError::InvalidEncoderState {
                message: "finish: a different number of frames than begin declared",
            }
            .into());
        }
        let enc = match self.encoder {
            Some(enc) => enc,
            None => {
                return Err(GifError::InvalidEncoderState {
                    message: "no frames to encode",
                }
                .into());
            }
        };

        if !self.has_frames {
            return Err(GifError::InvalidEncoderState {
                message: "no frames to encode",
            }
            .into());
        }

        let encoded = enc.finish(Some(&combined)).map_err(CodecError::of)?;
        Ok(EncodeOutput::new(encoded.into_vec(), ImageFormat::Gif))
    }
}
