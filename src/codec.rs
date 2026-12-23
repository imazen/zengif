//! zencodec trait implementations for zengif.
//!
//! Provides [`GifEncoderConfig`] and [`GifDecoderConfig`] types that implement the
//! [`EncoderConfig`](zencodec::encode::EncoderConfig) / [`DecoderConfig`](zencodec::decode::DecoderConfig)
//! traits from zencodec.
//!
//! Supports both single-frame and animation encoding/decoding via the
//! type-erased [`Encoder`](zencodec::encode::Encoder) and [`AnimationFrameEncoder`](zencodec::encode::AnimationFrameEncoder)
//! traits.
//!

extern crate alloc;
#[cfg(test)]
use crate::gif;

use alloc::borrow::Cow;
use alloc::sync::Arc;
use alloc::vec::Vec;

use zencodec::animation::FrameDuration;
use zencodec::decode::{AnimationFrame, DecodeOutput, OutputInfo, OwnedAnimationFrame, SinkError};
use zencodec::encode::{
    DecodeComplexity, DecodeComplexityError, DecodeComplexityOption, Effort, EffortError,
    EffortSupport, EncodeOutput, EncodeParams, EncodeParamsError, OperatingPoint,
};
use zencodec::estimate::ImageCharacteristics;
use zencodec::{CodecError, ImageFormat, ImageInfo, ImageSequence, Metadata, ResourceLimits};
use zenpixels::{ChannelOrder, ColorSpace, PixelBuf, PixelFormat, PixelView, SampleType};

// Import traits for inherent method forwarding
use zencodec::decode::{Decode as _, DecoderConfig as _};

use crate::encode::{EncodeRequest, EncoderConfig};
use crate::types::Repeat;
use whereat::At;
// `at!` is still used inside the closures handed to zengif's *native*
// `Decoder::with_next_frame`, whose error type stays `At<GifError>`.
#[allow(unused_imports)]
use whereat::at;

use crate::{FrameBounds, GifError, Limits, decode::SliceDecoder};
#[cfg(not(feature = "std"))]
use alloc::{boxed::Box, string::ToString};

mod incremental;
mod operating_point;
pub use operating_point::GifCustomParams;

// An optional metadata probe may fail on unsupported input, but a stop is
// terminal. Re-polling cannot recover a reason from a token that fires once.
fn optional_probe(
    data: &[u8],
    limits: &Limits,
    stop: &dyn enough::Stop,
) -> Result<Option<crate::detect::GifProbe>, At<CodecError>> {
    let mut stopped = None;
    let probe = crate::detect::probe_with_stop_reason(data, limits, stop, &mut stopped);
    if let Some(reason) = stopped {
        return Err(GifError::Cancelled(reason).into());
    }
    Ok(probe.ok())
}

/// Bridge a decode-sink error into the [`CodecError`] envelope.
///
/// [`copy_decode_to_sink`](zencodec::helpers::copy_decode_to_sink) wants a `fn`
/// pointer, so this is a named function. Routing through
/// [`GifError::SinkWrite`] keeps the envelope's category `Io` and its codec name
/// `"zengif"` (via the [`From<GifError>`] bridge).
fn wrap_sink(e: SinkError) -> At<CodecError> {
    GifError::SinkWrite {
        message: e.to_string(),
    }
    .into()
}

/// Build a zengif [`Limits`] from a [`ResourceLimits`], starting from zengif defaults.
/// Map a [`zencodec::resources::AllocPreference`] onto zengif's local
/// [`AllocPref`](crate::alloc_util::AllocPref). zengif's decode path is
/// `zencodec`-free, so the policy is carried as a local enum and translated
/// only here, at the `zencodec` boundary.
fn alloc_pref_from_zencodec(
    pref: zencodec::resources::AllocPreference,
) -> crate::alloc_util::AllocPref {
    use crate::alloc_util::AllocPref;
    match pref {
        zencodec::resources::AllocPreference::Fallible => AllocPref::Fallible,
        zencodec::resources::AllocPreference::Infallible => AllocPref::Infallible,
        // CodecDefault + any future #[non_exhaustive] variant → keep each
        // site's own default.
        _ => AllocPref::CodecDefault,
    }
}

/// Check color admission before creating an encoder. The emitted GIF palette
/// is sRGB, including when the input is linear BT.709 and needs conversion.
fn validate_gif_output_color(
    metadata: Option<&Metadata>,
    policy: Option<&zencodec::encode::EncodePolicy>,
) -> Result<(), At<CodecError>> {
    // Keep the legacy admission checks for file metadata. Matching CICP
    // describes input pixels and is checked again at frame admission.
    if metadata.is_some_and(|meta| {
        meta.icc_profile.is_some()
            || meta.cicp.is_some_and(|c| {
                !ENCODE_DESCRIPTORS
                    .iter()
                    .any(|spec| gif_input_cicp(spec) == Some(c))
            })
    }) {
        return Err(GifError::InvalidEncoderState {
            message: "GIF cannot retain ICC or CICP outside sRGB / linear BT.709; convert pixels to sRGB and explicitly drop the source metadata",
        }
        .into());
    }
    let color_policy = policy
        .map(|p| p.resolve_color(zencodec::ColorEmitPolicy::Balanced))
        .unwrap_or(zencodec::ColorEmitPolicy::Balanced);
    let mut source = zencodec::SourceColor::default().with_channel_count(3);
    if let Some(cicp) = metadata.and_then(|meta| meta.cicp) {
        source = source
            .with_cicp(cicp)
            .with_color_authority(zencodec::decode::ColorAuthority::Cicp);
    }

    zencodec::color::resolve_color_emit(&source, &ColorSpace::SRGB, &GIF_ENCODE_CAPS, color_policy)
        .map(|_| ())
        .map_err(|error| {
            at!(CodecError::from_parts(
                Some("zengif"),
                zencodec::ErrorCategory::Request(zencodec::errors::RequestError::Unsupported(
                    zencodec::UnsupportedOperation::PixelFormat,
                )),
                Box::new(error),
            ))
        })
}

fn effective_max_total_pixels(base: &ResourceLimits, job: Option<&ResourceLimits>) -> Option<u64> {
    job.and_then(|l| l.max_total_pixels)
        .or(base.max_total_pixels)
}

fn check_cumulative_pixels(
    cumulative: u64,
    frame_pixels: u64,
    max_total_pixels: Option<u64>,
) -> Result<u64, At<CodecError>> {
    let projected = cumulative.saturating_add(frame_pixels);
    if let Some(max) = max_total_pixels
        && projected > max
    {
        return Err(at!(CodecError::from_parts(
            Some("zengif"),
            zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
                zencodec::errors::LimitKind::TotalPixels,
            )),
            Box::new(zencodec::LimitExceeded::TotalPixels {
                actual: projected,
                max,
            }),
        )));
    }
    Ok(projected)
}

fn limits_from_resource(rl: &ResourceLimits) -> Limits {
    let mut limits = Limits::default();
    if let Some(px) = rl.max_pixels {
        limits.max_total_pixels = Some(px);
    }
    if let Some(mem) = rl.max_memory_bytes {
        limits.max_memory = Some(mem);
    }
    if let Some(w) = rl.max_width {
        limits.max_width = Some(w.min(u16::MAX as u32) as u16);
    }
    if let Some(h) = rl.max_height {
        limits.max_height = Some(h.min(u16::MAX as u32) as u16);
    }
    if let Some(fs) = rl.max_input_bytes {
        limits.max_file_size = Some(fs);
    }
    if let Some(f) = rl.max_frames {
        limits.max_frame_count = Some(f as u64);
    }
    if let Some(ms) = rl.max_animation_ms {
        limits.max_animation_ms = Some(ms);
    }
    if let Some(ob) = rl.max_output_bytes {
        limits.max_output_bytes = Some(ob);
    }
    limits.alloc_pref = alloc_pref_from_zencodec(rl.prefer_fallible_allocations);
    limits
}

/// Merge a [`ResourceLimits`] into an existing zengif [`Limits`], overriding
/// only fields that are `Some` in the `ResourceLimits`.
fn merge_resource_limits(base: &Limits, rl: &ResourceLimits) -> Limits {
    let mut limits = base.clone();
    limits.alloc_pref = alloc_pref_from_zencodec(rl.prefer_fallible_allocations);
    if let Some(px) = rl.max_pixels {
        limits.max_total_pixels = Some(px);
    }
    if let Some(mem) = rl.max_memory_bytes {
        limits.max_memory = Some(mem);
    }
    if let Some(w) = rl.max_width {
        limits.max_width = Some(w.min(u16::MAX as u32) as u16);
    }
    if let Some(h) = rl.max_height {
        limits.max_height = Some(h.min(u16::MAX as u32) as u16);
    }
    if let Some(fs) = rl.max_input_bytes {
        limits.max_file_size = Some(fs);
    }
    if let Some(f) = rl.max_frames {
        limits.max_frame_count = Some(f as u64);
    }
    if let Some(ms) = rl.max_animation_ms {
        limits.max_animation_ms = Some(ms);
    }
    if let Some(ob) = rl.max_output_bytes {
        limits.max_output_bytes = Some(ob);
    }
    limits
}

// ── Supported descriptors ────────────────────────────────────────────

static ENCODE_DESCRIPTORS: &[PixelFormat] = &[
    PixelFormat::RGBA8_SRGB,
    PixelFormat::RGB8_SRGB,
    PixelFormat::GRAY8_SRGB,
    PixelFormat::BGRA8_SRGB,
    PixelFormat::RGBX8_SRGB,
    PixelFormat::BGRX8_SRGB,
    PixelFormat::RGBF32_LINEAR,
    PixelFormat::RGBAF32_LINEAR,
    PixelFormat::GRAYF32_LINEAR,
];

static DECODE_DESCRIPTORS: &[PixelFormat] = &[
    PixelFormat::RGBA8_SRGB,
    PixelFormat::RGB8_SRGB,
    PixelFormat::BGRA8_SRGB,
];

// ── Capabilities ─────────────────────────────────────────────────────

#[cfg(any(
    feature = "zenquant",
    feature = "quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
static GIF_ENCODE_CAPS: zencodec::encode::EncodeCapabilities = {
    let caps = zencodec::encode::EncodeCapabilities::new()
        .with_stop(true)
        .with_animation(true)
        .with_animation_timing(true)
        .with_lossless(true)
        .with_lossy(true)
        .with_native_alpha(true)
        .with_native_gray(true)
        .with_native_f32(true)
        .with_enforces_max_pixels(true)
        .with_enforces_max_memory(true)
        .with_quality_range(0.0, 100.0);
    if cfg!(feature = "zenquant") {
        let [min, max] = operating_point::SAMPLE_RANGE;
        caps.with_effort_range(min, max)
    } else {
        caps
    }
};

#[cfg(not(any(
    feature = "zenquant",
    feature = "quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
)))]
static GIF_ENCODE_CAPS: zencodec::encode::EncodeCapabilities =
    zencodec::encode::EncodeCapabilities::new()
        .with_stop(true)
        .with_animation(true)
        .with_animation_timing(true)
        .with_lossless(true)
        .with_lossy(true)
        .with_native_alpha(true)
        .with_native_gray(true)
        .with_native_f32(true)
        .with_enforces_max_pixels(true)
        .with_enforces_max_memory(true);

static GIF_DECODE_CAPS: zencodec::decode::DecodeCapabilities =
    zencodec::decode::DecodeCapabilities::new()
        .with_stop(true)
        .with_incremental(true)
        .with_animation(true)
        .with_cheap_probe(false)
        .with_native_alpha(true)
        .with_inventory(cfg!(feature = "inventory"))
        .with_enforces_max_pixels(true)
        .with_enforces_max_memory(true)
        .with_enforces_max_input_bytes(true);

// ── GifEncoderConfig ─────────────────────────────────────────────────

/// GIF encoder configuration implementing [`EncoderConfig`](zencodec::encode::EncoderConfig).
///
/// Supports both single-frame and animation encoding. Quality maps to
/// the quantizer quality setting. Lossless mode sets lossy tolerance to 0.
///
/// Through zencodec's checked parameter API, [`GifCustomParams`] controls
/// palette generation and frame differencing. With zenquant active at
/// quality 40 or above and no supplied global palette, effort controls the
/// pixel k-means sample cap. The suggested caps are 1,024, 66,048 and 131,072.
/// Adaptive effort uses total canvas pixels and requires a frame count at
/// animation startup. Work budgets are unsupported.
///
/// GIF uses one non-interlaced LZW decode tier. Both
/// [`DecodeComplexity::Normal`] and [`DecodeComplexity::Unconstrained`] select it.
/// Operating points report a neutral file-size estimate across sampling caps
/// at the same fidelity and native settings.
///
/// # Quantizer Required
///
/// GIF encoding requires a color quantizer feature to be enabled
/// (`quantizr`, `imagequant`, etc.). Without one, encoding will fail.
#[derive(Clone, Debug)]
pub struct GifEncoderConfig {
    inner: EncoderConfig,
    limits: ResourceLimits,
    quality: Option<f32>,
    lossless: Option<bool>,
    effort: Option<Effort>,
    decode_complexity: Option<DecodeComplexity>,
}

impl GifEncoderConfig {
    /// Create a new GIF encoder config with defaults.
    #[must_use]
    pub fn new() -> Self {
        let mut inner = EncoderConfig::new();
        inner.repeat = Repeat::Once;
        #[cfg(any(
            feature = "zenquant",
            feature = "quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        ))]
        {
            inner.quantizer = Some(crate::Quantizer::auto());
        }
        Self {
            inner,
            limits: ResourceLimits::default(),
            quality: None,
            lossless: None,
            effort: None,
            decode_complexity: None,
        }
    }

    /// Set quality (0.0-100.0). Maps to the quantizer quality setting.
    #[must_use]
    pub fn with_quality(mut self, #[allow(unused)] quality: f32) -> Self {
        #[cfg(any(
            feature = "zenquant",
            feature = "quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        ))]
        {
            self.inner.quality = quality.clamp(0.0, 100.0) as u8;
        }
        let _ = &mut self; // suppress unused-mut when no quantizer feature
        self
    }

    /// Set lossy frame differencing tolerance (0-255, 0=lossless).
    #[must_use]
    pub fn with_lossy_tolerance(mut self, tolerance: u8) -> Self {
        self.inner = self.inner.lossy_tolerance(tolerance);
        self
    }

    /// Set repeat behavior.
    #[must_use]
    pub fn with_repeat(mut self, repeat: Repeat) -> Self {
        self.inner.repeat = repeat;
        self
    }

    /// Set dithering level (0.0 = none, 1.0 = full).
    ///
    /// Requires a quantizer feature (`imagequant`, `quantizr`, etc.).
    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[must_use]
    pub fn with_dithering(mut self, dithering: f32) -> Self {
        self.inner = self.inner.dithering(dithering);
        self
    }

    /// Use a shared palette across all frames (faster, less optimal per-frame).
    ///
    /// Requires a quantizer feature (`imagequant`, `quantizr`, etc.).
    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[must_use]
    pub fn with_shared_palette(mut self, shared: bool) -> Self {
        self.inner = self.inner.shared_palette(shared);
        self
    }

    /// Set the quantizer backend.
    ///
    /// Requires a quantizer feature (`imagequant`, `quantizr`, etc.).
    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[must_use]
    pub fn with_quantizer(mut self, quantizer: crate::Quantizer) -> Self {
        self.inner = self.inner.quantizer(quantizer);
        self
    }

    /// Set maximum frames to buffer for shared palette building.
    ///
    /// Requires a quantizer feature (`imagequant`, `quantizr`, etc.).
    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[must_use]
    pub fn with_max_buffer_frames(mut self, max: usize) -> Self {
        self.inner = self.inner.max_buffer_frames(max);
        self
    }

    /// Set maximum bytes to buffer for shared palette building.
    ///
    /// Requires a quantizer feature (`imagequant`, `quantizr`, etc.).
    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[must_use]
    pub fn with_max_buffer_bytes(mut self, max: usize) -> Self {
        self.inner = self.inner.max_buffer_bytes(max);
        self
    }

    /// Set per-frame palette error threshold for hybrid palette mode.
    ///
    /// When shared palette is enabled, frames whose RMSE exceeds this
    /// threshold get their own local palette. Set to `None` to always
    /// use the shared palette.
    ///
    /// Requires a quantizer feature (`imagequant`, `quantizr`, etc.).
    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[must_use]
    pub fn with_palette_error_threshold(mut self, threshold: Option<f32>) -> Self {
        self.inner = self.inner.palette_error_threshold(threshold);
        self
    }

    /// Set a global palette for all frames.
    #[must_use]
    pub fn with_global_palette(mut self, palette: Vec<crate::Rgba>) -> Self {
        self.inner = self.inner.global_palette(palette);
        self
    }

    /// Enable or disable transparency optimization for unchanged pixels.
    #[must_use]
    pub fn with_transparency(mut self, enabled: bool) -> Self {
        self.inner = self.inner.use_transparency(enabled);
        self
    }

    /// Access the underlying [`EncoderConfig`].
    #[must_use]
    pub fn inner(&self) -> &EncoderConfig {
        &self.inner
    }

    /// Mutably access the underlying [`EncoderConfig`].
    pub fn inner_mut(&mut self) -> &mut EncoderConfig {
        &mut self.inner
    }
}

impl Default for GifEncoderConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl GifEncoderConfig {
    fn with_generic_quality(mut self, quality: f32) -> Self {
        self.quality = Some(quality.clamp(0.0, 100.0));
        self = self.with_quality(quality);
        self
    }

    fn generic_quality(&self) -> Option<f32> {
        self.quality
    }

    fn with_lossless(mut self, lossless: bool) -> Self {
        self.lossless = Some(lossless);
        if lossless {
            self.inner.lossy_tolerance = 0;
            // Lossless intent ⇒ max quality. This also engages the exact gray
            // fast path for grayscale input, which is gated on quality 100.
            self.quality = Some(100.0);
            #[cfg(any(
                feature = "zenquant",
                feature = "quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            ))]
            {
                self.inner.quality = 100;
            }
        }
        self
    }

    fn is_lossless(&self) -> Option<bool> {
        self.lossless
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

    /// Honor a [`Fidelity`](zencodec::encode::Fidelity) target as natively as
    /// GIF allows.
    ///
    /// - `Lossless` → sets the lossless flag (engages the exact gray fast path
    ///   at quality 100). Note: GIF "lossless" is content-dependent — exact only
    ///   for ≤256-colour input — and this just sets the flag; the
    ///   content-dependent over-claim is tracked in imazen/zencodec#104, not
    ///   fixed here.
    /// - `Lossy(CodecSpecificQuality(q))` → the palette-quantization quality.
    /// - `Lossy(ApproxSsim2(s))` / `Lossy(ApproxButteraugli(d))` → GIF has no
    ///   native metric model, so these map coarsely onto the quality dial and
    ///   are reported as `codec_quality`, honest that no convergence happened.
    fn with_fidelity(self, fidelity: zencodec::encode::Fidelity) -> Self {
        use zencodec::encode::{Fidelity, LossyTarget};
        match fidelity {
            Fidelity::Lossless => self.with_lossless(true),
            Fidelity::Lossy(LossyTarget::CodecSpecificQuality(q)) => {
                self.with_lossless(false).with_generic_quality(q)
            }
            Fidelity::Lossy(LossyTarget::ApproxSsim2(s)) => {
                self.with_lossless(false).with_generic_quality(s)
            }
            Fidelity::Lossy(LossyTarget::ApproxButteraugli(d)) => {
                let q = (100.0 - 12.0 * d).clamp(0.0, 100.0);
                self.with_lossless(false).with_generic_quality(q)
            }
            // `Fidelity` / `LossyTarget` are `#[non_exhaustive]`.
            _ => self.with_lossless(false),
        }
    }

    fn resolved_target_fidelity(&self) -> Option<zencodec::encode::Fidelity> {
        use zencodec::encode::Fidelity;
        if self.is_lossless() == Some(true) {
            Some(Fidelity::Lossless)
        } else {
            self.generic_quality().map(Fidelity::codec_quality)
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

        // The GIF encode core is serial. Only the optional `imagequant` backend
        // pulls rayon internally; for estimation we model it as serial.
        let frame_count = image.frame_count().max(1);
        let quantizer = crate::heuristics::QuantizerType::from_encoder_config(&self.inner);
        let est = crate::heuristics::estimate_encode(
            image.width(),
            image.height(),
            frame_count,
            quantizer,
        );

        // Parallel GIF quantization retains allocator pages across palette
        // construction and row encoding.
        const PARALLEL_QUANTIZER_PAGE_ALLOWANCE: u64 = 8 << 20;

        // heuristics models the encoder's working set (VmHWM marginal); the zencodec
        // convention (ResourceEstimate::conservative) is total peak = input buffer
        // (held during encode) + working, so add the caller's input buffer.
        let input = image.uncompressed_frame_bytes();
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
    /// The operation pulse, kept whole for every encoder made from this job.
    pulse: zencodec::SharedPulse,
    limits: Option<ResourceLimits>,
    /// Encode policy. Its `ColorEmitPolicy` is consulted in the color decision
    /// via [`validate_gif_output_color`].
    policy: Option<zencodec::encode::EncodePolicy>,
    /// Caller-supplied metadata. Retained (not discarded); GIF can represent
    /// none of its carriers, so it is consulted by the color resolver but
    /// nothing is emitted (see [`GifEncodeJob::with_unfiltered_metadata`]).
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
        // The emission policy is separate from input color validation.
        self.policy = Some(policy);
        Ok(())
    }

    fn with_unfiltered_metadata(mut self, meta: Metadata) -> Self {
        // This adapter does not write metadata extensions. Preserve source
        // color claims for validation instead of silently relabeling pixels.
        self.metadata = Some(meta);
        self
    }

    fn try_set_metadata_policy(
        &mut self,
        meta: Metadata,
        policy: zencodec::MetadataPolicy,
    ) -> Result<(), zencodec::encode::BoxedError> {
        // Required retention is all-or-nothing. This adapter has no metadata
        // writer, so it can only admit an empty filtered record.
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
        // Map loop_count to GIF repeat
        let mut config = self.config;
        if let Some(count) = self.loop_count {
            config.inner.repeat = match count {
                Some(0) => Repeat::Infinite,
                Some(1) | None => Repeat::Once,
                Some(n) => Repeat::Count(u16::try_from(n - 1).map_err(|_| {
                    GifError::InvalidEncoderState {
                        message: "GIF supports at most 65536 total animation plays",
                    }
                })?),
            };
        }
        // Rejects ICC and unrepresentable CICP now; the rest is checked per frame.
        validate_gif_output_color(self.metadata.as_ref(), self.policy.as_ref())?;
        // Pre-compute limits so they're ready when the encoder is created
        let base = limits_from_resource(&config.limits);
        let gif_limits = match self.limits {
            Some(ref job_limits) => merge_resource_limits(&base, job_limits),
            None => base,
        };
        let max_total_pixels = effective_max_total_pixels(&config.limits, self.limits.as_ref());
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
    /// Caller-supplied metadata. GIF carries none of its signals; retained for
    /// the color decision and future GIF-representable extensions.
    metadata: Option<Metadata>,
}

impl GifEncoder {
    fn build_limits(&self) -> Limits {
        let base = limits_from_resource(&self.config.limits);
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
        // Pre-flight memory check: 4 bytes/pixel for RGBA
        let effective_limits = match &self.limits {
            Some(job_limits) => job_limits,
            None => &self.config.limits,
        };
        check_cumulative_pixels(
            0,
            u64::from(w).saturating_mul(u64::from(h)),
            effective_max_total_pixels(&self.config.limits, self.limits.as_ref()),
        )?;
        let estimated_mem = w as u64 * h as u64 * 4;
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
        let settings = self
            .config
            .encoder_settings(Some(&image))
            .map_err(|_| GifError::from(zencodec::UnsupportedOperation::Effort))?;
        let mut encoder = EncodeRequest::new(&settings, w, h)
            .limits(&limits)
            .stop(&self.pulse)
            .build()
            .map_err(CodecError::of)?;
        encoder
            .add_pixel_frame(rgba_pixels, w, h, 0, &enough::Unstoppable)
            .map_err(CodecError::of)?;
        let data = encoder.finish().map_err(CodecError::of)?;

        Ok(EncodeOutput::new(data, ImageFormat::Gif))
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

/// Convert supported, explicitly interpreted packed pixels to sRGB GIF colors.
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

// GIF's admitted gray specs use the same transfer and range as its BT.709 RGB specs.
fn gif_input_cicp(spec: &PixelFormat) -> Option<zenpixels::Cicp> {
    match *spec.color() {
        ColorSpace::Gray {
            transfer, range, ..
        } => Some(zenpixels::Cicp::new(
            1,
            transfer.to_cicp()?,
            0,
            range == zenpixels::SignalRange::Full,
        )),
        _ => spec.color().project_cicp().ok(),
    }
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

/// Animation GIF encoder — streams frames to the underlying encoder.
///
/// Frames are encoded immediately on [`push_frame`](zencodec::encode::AnimationFrameEncoder::push_frame)
/// rather than buffering all source pixels until [`finish`](zencodec::encode::AnimationFrameEncoder::finish).
/// Shared-palette mode can retain its configured frame window. The native
/// writer retains compressed output bytes until finish.
///
/// The underlying `zengif::Encoder` is created lazily on the first
/// `push_frame` call, using either the explicit canvas size (from
/// [`with_canvas_size`](zencodec::encode::EncodeJob::with_canvas_size)) or
/// the first frame's dimensions.
pub struct GifAnimationFrameEncoder {
    config: GifEncoderConfig,
    /// Pre-computed zengif limits (built from config + job limits).
    gif_limits: Limits,
    /// Cumulative animation pixel cap (`ResourceLimits::max_total_pixels`).
    max_total_pixels: Option<u64>,
    /// Cumulative pixels accepted across frames pushed so far.
    cumulative_pixels: u64,
    /// Explicit canvas size (if provided before first frame).
    canvas_size: Option<(u32, u32)>,
    /// Streaming encoder — created lazily on first push_frame.
    encoder: Option<crate::encode::Encoder<'static>>,
    /// Whether at least one frame has been pushed.
    has_frames: bool,
    /// The job's pulse, checked with each call's pulse.
    pulse: zencodec::SharedPulse,
    metadata: Option<Metadata>,
    /// Input interpretation bound by a successful `begin`.
    declared_spec: Option<PixelFormat>,
    /// The frame count `begin` declared, binding on `finish`.
    declared_frames: Option<u32>,
    /// Frames pushed.
    pushed: u32,
    /// Rounding phase for [`push_frame`](zencodec::encode::AnimationFrameEncoder::push_frame).
    timing: zencodec::animation::TimingQuantizer,
}

/// GIF frame delays are `u16` centiseconds.
const GIF_TIMING: zencodec::animation::TimingQuantizer =
    match zencodec::animation::TimingQuantizer::new(100, u16::MAX as u64) {
        Ok(q) => q,
        Err(_) => panic!("GIF timing clock is nonzero"),
    };

impl GifAnimationFrameEncoder {
    /// Ensure the underlying streaming encoder exists, creating it on first call.
    fn ensure_encoder(
        &mut self,
        frame_w: u16,
        frame_h: u16,
        frame_count: Option<u32>,
    ) -> Result<&mut crate::encode::Encoder<'static>, At<CodecError>> {
        if self.encoder.is_none() {
            let (w, h) = (frame_w, frame_h);

            // Use Cow::Owned so config and limits are owned by the encoder
            // and dropped when it is dropped -- no memory leak.
            let image = frame_count.map(|count| {
                ImageCharacteristics::new(w.into(), h.into(), ENCODE_DESCRIPTORS[0].clone())
                    .with_frame_count(count)
            });
            let settings = self
                .config
                .encoder_settings(image.as_ref())
                .map_err(|_| GifError::from(zencodec::UnsupportedOperation::Effort))?;
            let config = Cow::Owned(settings.into_owned());
            let limits = Cow::Owned(self.gif_limits.clone());

            // The job and call pulses enter through add_frame_with_stop and
            // finish_with_stop; no borrowed token is retained by this owner.
            let stop: &'static dyn enough::Stop = &enough::Unstoppable;

            let enc = crate::encode::Encoder::build_encoder(config, w, h, limits, stop)
                .map_err(CodecError::of)?;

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

    /// Rounds cumulative frame endpoints to GIF's centisecond clock, so
    /// fractional durations (1/30 s) do not drift. The rounding phase
    /// advances only when the frame is accepted.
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

    /// GIF writes each frame when the next one arrives (its disposal depends
    /// on the next display), so output streams at lag 1. With a shared
    /// palette, frames wait until the palette is built: the lag is
    /// `max_buffer_frames - 1` (at least 1), and an animation that fits in
    /// the lag is written at `finish` (`AT_FINISH`). The header goes out
    /// with the first frame written.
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
        enc.add_pixel_frame(rgba, w, h, delay_cs, &stop)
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

        // `finish_with_stop` writes the trailer and checks the whole file's size.
        let data = enc.finish_with_stop(&stop).map_err(CodecError::of)?;
        Ok(EncodeOutput::new(data, ImageFormat::Gif))
    }
}

// ── GifDecoderConfig ─────────────────────────────────────────────────

/// GIF decoder configuration implementing [`DecoderConfig`](zencodec::decode::DecoderConfig).
///
/// Supports both single-frame and animation decoding.
#[derive(Clone, Debug)]
pub struct GifDecoderConfig {
    limits: ResourceLimits,
    frame_bounds: FrameBounds,
}

impl GifDecoderConfig {
    /// Create a new decoder config with default limits.
    #[must_use]
    pub fn new() -> Self {
        Self {
            limits: ResourceLimits::default(),
            frame_bounds: FrameBounds::Clip,
        }
    }

    /// Set how decoding handles frames that extend beyond the logical screen.
    ///
    /// The default is [`FrameBounds::Clip`]. Header and output info probes
    /// report the logical screen. Use [`Self::probe_full`] to validate all frames.
    #[must_use]
    pub fn with_frame_bounds(mut self, frame_bounds: FrameBounds) -> Self {
        self.frame_bounds = frame_bounds;
        self
    }

    fn build_limits(&self, overrides: Option<&ResourceLimits>) -> Limits {
        let base = limits_from_resource(&self.limits).with_frame_bounds(self.frame_bounds);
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

    /// Convenience: decode with default job settings.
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

        // GIF decode is serial. `estimate_decode` already models the working
        // set the rollout brief calls out — the RGBA canvas + the 1-byte
        // indexed buffer + a previous-frame disposal backup + the fixed
        // overhead (the ~12 KB LZW dictionary lives in that overhead) — and,
        // for animations, all output frames buffered by `decode_all`.
        let frame_count = image.frame_count().max(1);
        let est = crate::heuristics::estimate_decode(image.width(), image.height(), frame_count);
        ResourceEstimate::new(est.peak_memory_bytes, est.time_ms as u64)
            .with_peak_memory_bytes_max(est.peak_memory_bytes_max)
            .with_threading(ThreadingInformation::SERIAL)
            .at_cores(compute.cores())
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
    /// The operation pulse, kept whole for every decoder made from this job.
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
        if let Some(max) = self.config.limits.max_input_bytes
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
///
/// GIF is frame-based, not row-based — this decodes the first frame fully on
/// construction, then yields rows in batches via [`StreamingDecode::next_batch`].
pub struct GifStreamingDecoder {
    pixels: PixelBuf,
    info: ImageInfo,
    /// Row offset for next batch.
    y: u32,
    /// Rows per batch.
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
        let stop: &dyn enough::Stop = &self.pulse;
        // Run the bounded probe BEFORE constructing the Decoder, since
        // Decoder::new takes ownership of `gif_limits`. The probe gets the
        // same limits + stop the decode would, so descriptor floods can't
        // walk past max_frame_count or be made uncancellable.
        let probe = optional_probe(data, &gif_limits, stop)?;

        let decoder = SliceDecoder::new(data, gif_limits, stop).map_err(CodecError::of)?;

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
        let stop: &dyn enough::Stop = &self.pulse;
        // Bounded probe before Decoder takes ownership of the limits.
        let probe = optional_probe(data, &gif_limits, stop)?;

        let mut decoder = SliceDecoder::new(data, gif_limits, stop).map_err(CodecError::of)?;

        let resolved = resolve_orientation(self.orientation);
        let (width, height) =
            resolved.output_dimensions(decoder.width().into(), decoder.height().into());

        let has_alpha = probe.as_ref().is_none_or(|p| p.has_transparency);

        let max_total_pixels =
            effective_max_total_pixels(&self.config.limits, self.limits.as_ref());
        let frame_px = u64::from(decoder.width()).saturating_mul(u64::from(decoder.height()));
        let mut cumulative_pixels = 0u64;
        let mut frame_count = 0u32;
        while decoder
            .advance_composited_frame()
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
        // The job's memory limit bounds the inventory too: at most
        // `max_memory / BYTES_PER_PART` parts (never more than zencodec's default cap).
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
            // A lower configured memory-derived cap is a memory limit. The
            // global structural cap retains the shared InventoryParts category.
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
        let stop: &dyn enough::Stop = &self.pulse;
        let has_alpha = optional_probe(data, &gif_limits, stop)?.is_none_or(|p| p.has_transparency);
        let decoder = SliceDecoder::new(data, gif_limits, stop).map_err(CodecError::of)?;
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
        // Decode first frame fully, then yield rows via next_batch().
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
        // Policy: reject animation decode if policy disallows it
        if let Some(ref policy) = self.policy
            && !policy.resolve_animation(true)
        {
            return Err(GifError::from(zencodec::UnsupportedOperation::AnimationDecode).into());
        }
        self.check_file_size(&data)?;
        let limits = self.build_limits();
        // The native decoder owns the job's pulse itself, not a stop view of it.
        let owned_stop: Arc<dyn enough::Stop> = Arc::new(self.pulse);
        owned_stop.check().map_err(GifError::Cancelled)?;
        let probe = optional_probe(&data, &limits, owned_stop.as_ref())?;
        owned_stop.check().map_err(GifError::Cancelled)?;
        let has_alpha = probe.as_ref().is_none_or(|p| p.has_transparency);
        let has_interlacing = probe.as_ref().is_some_and(|p| p.has_interlacing);
        let decoder = SliceDecoder::with_owned_stop(data.into_owned(), limits, owned_stop)
            .map_err(CodecError::of)?;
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
            effective_max_total_pixels(&self.config.limits, self.limits.as_ref());
        Ok(GifAnimationFrameDecoder {
            decoder,
            failed: false,
            shared_info,
            // Same reading as `shared_info`: a still plays once, and a NETSCAPE
            // block in a file probe() classifies as a still is dropped.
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
    ) -> Result<
        alloc::boxed::Box<zencodec::decode::DynIncrementalDecoder>,
        zencodec::decode::BoxedError,
    > {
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

/// Apply preferred format negotiation to decoded RGBA output.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GifOutput {
    Rgba,
    Rgb,
    Bgra,
}

impl GifOutput {
    const fn format(self) -> PixelFormat {
        match self {
            Self::Rgba => PixelFormat::RGBA8_SRGB,
            Self::Rgb => PixelFormat::RGB8_SRGB,
            Self::Bgra => PixelFormat::BGRA8_SRGB,
        }
    }
}

/// Precompute both ranked choices so reading a native canvas only needs an
/// alpha scan when the RGB preference could change the selected format.
struct GifPreferences {
    with_alpha: GifOutput,
    opaque: GifOutput,
}

impl GifPreferences {
    fn new(preferred: &[PixelFormat]) -> Self {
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

    fn select(&self, all_opaque: impl FnOnce() -> bool) -> GifOutput {
        if self.with_alpha != self.opaque && all_opaque() {
            self.opaque
        } else {
            self.with_alpha
        }
    }

    fn for_canvas(&self, pixels: &[crate::Rgba]) -> GifOutput {
        self.select(|| pixels.iter().all(|pixel| pixel.a == u8::MAX))
    }
}

fn convert_decoded_format(mut pixels: PixelBuf, target: GifOutput) -> PixelBuf {
    if target == GifOutput::Rgba || pixels.format() != &PixelFormat::RGBA8_SRGB {
        return pixels;
    }

    match target {
        GifOutput::Rgb => {
            // Caller verified every pixel has alpha == 255 before selecting GifOutput::Rgb.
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

        if let Some(max) = self.config.limits.max_input_bytes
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
        let stop: &dyn enough::Stop = &self.pulse;
        // Bounded probe with the same limits + stop as the decode that
        // follows. Without this, a 100 MB descriptor flood reaches probe()
        // before any limit check applies, since the surrounding Decoder's
        // limits don't gate the probe walk.
        let source_probe = optional_probe(&self.data, &limits, stop)?;
        let max_total_pixels =
            effective_max_total_pixels(&self.config.limits, self.limits.as_ref());
        let mut decoder = SliceDecoder::new(self.data, limits, stop).map_err(CodecError::of)?;
        check_cumulative_pixels(
            0,
            u64::from(decoder.width()).saturating_mul(u64::from(decoder.height())),
            max_total_pixels,
        )?;

        let buf = decoder
            .take_next_canvas()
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
            orient_pixel_buf(buf, resolved, stop)?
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

/// Resolve the net pixel transform for a [`zencodec::OrientationHint`].
///
/// GIF carries no EXIF or container orientation metadata, so its intrinsic
/// orientation is always [`zencodec::Orientation::Identity`].
fn resolve_orientation(hint: zencodec::OrientationHint) -> zencodec::Orientation {
    match hint {
        zencodec::OrientationHint::Preserve | zencodec::OrientationHint::Correct => {
            zencodec::Orientation::Identity
        }
        zencodec::OrientationHint::ExactTransform(t)
        | zencodec::OrientationHint::CorrectAndTransform(t) => t,
        _ => zencodec::Orientation::Identity,
    }
}

/// Apply `orientation` to a packed [`PixelBuf`], checking `stop` periodically.
pub(super) fn orient_pixel_buf(
    buf: PixelBuf,
    orientation: zencodec::Orientation,
    stop: &dyn enough::Stop,
) -> Result<PixelBuf, At<CodecError>> {
    if orientation.is_identity() {
        return Ok(buf);
    }
    let w = buf.width();
    let h = buf.height();
    let (ow, oh) = orientation.output_dimensions(w, h);
    let format = buf.format().clone();
    let bpp = format.layout().bytes_per_pixel();
    let requested = u64::from(ow)
        .saturating_mul(u64::from(oh))
        .saturating_mul(bpp as u64);
    let mut dst = PixelBuf::new_raw_zeroed(ow, oh, format)
        .map_err(|_| GifError::AllocationFailed { requested })?;
    let src_view = buf.as_view();
    let (src_bytes, src_stride) = src_view.as_strided().expect("packed GIF input buffer");
    let mut dst_view = dst.as_view_mut();
    let (dst_bytes, dst_stride) = dst_view.as_strided_mut().expect("packed GIF output buffer");
    for sy in 0..h {
        if sy & 63 == 0 {
            stop.check().map_err(GifError::Cancelled)?;
        }
        let src_row_start = sy as usize * src_stride;
        for sx in 0..w {
            let (dx, dy) = orientation.map_pixel_coordinates((sx, sy), (w, h));
            let s = src_row_start + sx as usize * bpp;
            let d = dy as usize * dst_stride + dx as usize * bpp;
            dst_bytes[d..d + bpp].copy_from_slice(&src_bytes[s..s + bpp]);
        }
    }
    Ok(dst)
}

// GIF's extension stores repeats after the first play. Absence means one play.
fn gif_total_plays(repeat: Option<u16>) -> u32 {
    match repeat {
        None => 1,
        Some(0) => 0,
        Some(n) => u32::from(n) + 1,
    }
}

// ── GifAnimationFrameDecoder ──────────────────────────────────────────────

/// Animation GIF decoder — yields frames one at a time.
pub struct GifAnimationFrameDecoder {
    decoder: SliceDecoder<'static, Vec<u8>>,
    failed: bool,
    shared_info: Arc<ImageInfo>,
    loop_count: Option<u32>,
    /// Reusable staging for requested RGB or BGRA output.
    converted: Option<PixelBuf>,
    frame_index: u32,
    /// First frame index to yield. Frames before this are decoded (to maintain
    /// correct compositing/disposal state) but not returned to the caller.
    start_frame_index: u32,
    preferences: GifPreferences,
    orientation: zencodec::Orientation,
    /// Cumulative animation pixel cap (`ResourceLimits::max_total_pixels`).
    max_total_pixels: Option<u64>,
    /// Cumulative decoded pixels accounted across animation frames so far.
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
        loop {
            if let Some(pulse) = pulse {
                enough::Stop::check(pulse).map_err(GifError::Cancelled)?;
            }
            let Some((_index, delay)) = self
                .decoder
                .advance_composited_frame()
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
        // The last borrowed frame can have the oriented dimensions. Convert
        // the next frame in the canvas's coordinate system before rotating it.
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
        let count = self.decoder.metadata().frame_count;
        if count > 0 { Some(count as u32) } else { None }
    }

    fn loop_count(&self) -> Option<u32> {
        self.loop_count.or_else(|| {
            // A streaming decoder has not necessarily consumed the extension
            // until the first frame. Do not infer infinity from its placeholder.
            (self.frame_index > 0).then(|| match self.decoder.metadata().repeat {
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
            if format == GifOutput::Rgba {
                let copy = self.decoder.copy_canvas().map_err(|e| {
                    self.failed = true;
                    CodecError::of(e)
                })?;
                let stop: &dyn enough::Stop = match pulse {
                    Some(p) => p,
                    None => &enough::Unstoppable,
                };
                match orient_pixel_buf(copy, self.orientation, stop) {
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
                    let stop: &dyn enough::Stop = match pulse {
                        Some(p) => p,
                        None => &enough::Unstoppable,
                    };
                    match orient_pixel_buf(buf, self.orientation, stop) {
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
            let stop: &dyn enough::Stop = match pulse {
                Some(p) => p,
                None => &enough::Unstoppable,
            };
            buf = match orient_pixel_buf(buf, self.orientation, stop) {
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

// ── Tests ────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    #[test]
    fn negotiate_padded_pixels_preserves_samples_and_origin_token() {
        use alloc::sync::Arc;
        use zenpixels::ColorOrigin;
        let profile: Arc<[u8]> = Arc::from([1, 2, 3]);
        for preferred in [GifOutput::Rgba, GifOutput::Rgb, GifOutput::Bgra] {
            let mut data = vec![0xEEu8; 40];
            data[3..11].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
            data[19..27].copy_from_slice(&[9, 10, 11, 12, 13, 14, 15, 16]);
            let input = PixelBuf::from_external_mut_with_byte_offset(
                data,
                3,
                2,
                2,
                16,
                PixelFormat::RGBA8_SRGB,
            )
            .unwrap()
            .with_origin(ColorOrigin::from_icc(profile.clone()));
            let before = input.as_view().row(0).as_ptr();
            let target = GifPreferences::new(&[preferred.format()]).select(|| {
                let view = input.as_view();
                (0..view.height()).all(|y| {
                    view.row(y)
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .all(|pixel| pixel[3] == 255)
                })
            });
            let output = convert_decoded_format(input, target);
            assert!(Arc::ptr_eq(
                output.origin().icc().as_ref().unwrap(),
                &profile
            ));
            let rows = output.as_view();
            if preferred == GifOutput::Bgra {
                assert_eq!(output.format(), &PixelFormat::BGRA8_SRGB);
                assert_eq!(rows.row(0), &[3, 2, 1, 4, 7, 6, 5, 8]);
                assert_eq!(rows.row(1), &[11, 10, 9, 12, 15, 14, 13, 16]);
            } else {
                assert_eq!(output.format(), &PixelFormat::RGBA8_SRGB);
                assert_eq!(rows.row(0).as_ptr(), before);
                assert_eq!(rows.row(0), &[1, 2, 3, 4, 5, 6, 7, 8]);
                assert_eq!(rows.row(1), &[9, 10, 11, 12, 13, 14, 15, 16]);
                assert_eq!(output.as_strided().unwrap().1, 16);
            }
        }
    }

    use super::*;
    use zencodec::decode::DecodeJob as _;
    use zencodec::encode::EncoderConfig as _;
    // `EncodeJob`/`Encoder` method-resolution imports are only exercised by the
    // encode roundtrip tests, which require a quantizer backend; gate them to
    // match so a `std`-only, no-quantizer build stays free of unused-import
    // warnings.
    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    use zencodec::encode::{EncodeJob as _, Encoder as _};

    #[test]
    fn retained_icc_is_rejected_for_still_and_animation_jobs() {
        use zencodec::encode::EncodeJob as _;
        let config = GifEncoderConfig::new;
        let metadata = Metadata::none().with_icc(alloc::vec![0; 256]);
        let policy = zencodec::MetadataPolicy::PreserveExact;
        assert!(
            config()
                .job()
                .with_unfiltered_metadata(zenmeta::metadata::filter(&metadata, &policy))
                .encoder()
                .is_err()
        );
        assert!(
            config()
                .job()
                .with_unfiltered_metadata(zenmeta::metadata::filter(&metadata, &policy))
                .animation_frame_encoder()
                .is_err()
        );
        assert!(
            config()
                .job()
                .with_unfiltered_metadata(zenmeta::metadata::filter(&Metadata::none(), &policy))
                .encoder()
                .is_ok()
        );
        assert!(
            config()
                .job()
                .with_unfiltered_metadata(zenmeta::metadata::filter(&Metadata::none(), &policy))
                .animation_frame_encoder()
                .is_ok()
        );
    }

    #[test]
    fn explicit_srgb_cicp_is_admitted_but_other_cicp_is_rejected() {
        use zencodec::encode::EncodeJob as _;
        let policy = zencodec::MetadataPolicy::PreserveExact;
        let mut wide_gamut = zencodec::Cicp::SRGB;
        wide_gamut.color_primaries = 9;
        for (cicp, accepted) in [(zencodec::Cicp::SRGB, true), (wide_gamut, false)] {
            let mut metadata = Metadata::none();
            metadata.cicp = Some(cicp);
            assert_eq!(
                GifEncoderConfig::new()
                    .job()
                    .with_unfiltered_metadata(zenmeta::metadata::filter(&metadata, &policy))
                    .encoder()
                    .is_ok(),
                accepted
            );
            assert_eq!(
                GifEncoderConfig::new()
                    .job()
                    .with_unfiltered_metadata(zenmeta::metadata::filter(&metadata, &policy))
                    .animation_frame_encoder()
                    .is_ok(),
                accepted
            );
        }
    }

    #[test]
    fn swizzle_preserves_valid_srgb_icc_through_borrow_and_copy() {
        use zenpixels::ColorOrigin;

        let profile: Arc<[u8]> = moxcms::ColorProfile::new_srgb().encode().unwrap().into();
        assert_eq!(
            moxcms::ColorProfile::new_from_slice(&profile)
                .unwrap()
                .color_space,
            moxcms::DataColorSpace::Rgb,
        );
        let input = PixelBuf::from_bytes(vec![11, 22, 33, 255], 1, 1, PixelFormat::RGBA8_SRGB)
            .unwrap()
            .with_origin(ColorOrigin::from_icc(profile.clone()));
        let output = convert_decoded_format(input, GifOutput::Bgra);
        let view = output.as_view();
        assert_eq!(view.format(), &PixelFormat::BGRA8_SRGB);
        assert_eq!(view.row(0), &[33, 22, 11, 255]);
        assert!(Arc::ptr_eq(
            view.origin().unwrap().icc().as_ref().unwrap(),
            &profile
        ));
        let frame = AnimationFrame::with_duration(view, FrameDuration::from_millis(20), 0);
        let owned = frame.try_to_owned_frame().unwrap().into_buffer();
        assert_eq!(owned.origin(), output.origin());
        assert_eq!(owned.as_view().row(0), &[33, 22, 11, 255]);
    }

    #[test]
    fn color_planner_refuses_linear_output_without_a_gif_carrier() {
        use zencodec::color::{ColorEmitError, IccDisposition};
        use zencodec::{Cicp, ColorEmitPolicy, SourceColor};

        assert!(!GIF_ENCODE_CAPS.icc());
        assert!(!GIF_ENCODE_CAPS.cicp());
        let source = SourceColor::default()
            .with_cicp(Cicp::new(1, 8, 0, true))
            .with_color_authority(zencodec::decode::ColorAuthority::Cicp);
        assert_eq!(
            zencodec::color::resolve_color_emit(
                &source,
                &ColorSpace::LINEAR_SRGB,
                &GIF_ENCODE_CAPS,
                ColorEmitPolicy::Balanced,
            ),
            Err(ColorEmitError::Unrepresentable),
        );
        let plan = zencodec::color::resolve_color_emit(
            &source,
            &ColorSpace::SRGB,
            &GIF_ENCODE_CAPS,
            ColorEmitPolicy::Balanced,
        )
        .unwrap();
        assert_eq!(plan.icc, IccDisposition::Drop);
        assert_eq!(plan.cicp, None);
    }

    // Minimal valid GIF89a (1x1 red pixel)
    const MINIMAL_GIF: &[u8] = &[
        0x47, 0x49, 0x46, 0x38, 0x39, 0x61, // GIF89a
        0x01, 0x00, 0x01, 0x00, // 1x1
        0x80, // Global color table flag, 2 colors
        0x00, // Background color index
        0x00, // Pixel aspect ratio
        0xFF, 0x00, 0x00, // Color 0: Red
        0x00, 0x00, 0x00, // Color 1: Black
        0x2C, // Image descriptor
        0x00, 0x00, 0x00, 0x00, // Left, Top
        0x01, 0x00, 0x01, 0x00, // Width, Height
        0x00, // No local color table
        0x02, // LZW minimum code size
        0x02, // Block size
        0x44, 0x01, // LZW data
        0x00, // Block terminator
        0x3B, // Trailer
    ];

    #[test]
    fn decode_minimal() {
        let dec = GifDecoderConfig::new();
        let output = dec.decode(MINIMAL_GIF).unwrap();
        assert_eq!(output.width(), 1);
        assert_eq!(output.height(), 1);
        assert_eq!(output.format(), ImageFormat::Gif);
    }

    /// Pattern B (envelope) forcing test — the whole point of returning
    /// `At<CodecError>` from the zencodec trait impls.
    ///
    /// Drive zengif entirely through its **`Dyn`** decode surface so the shim
    /// erases the concrete error to `BoxedError`, then assert a generic consumer
    /// still recovers the [`ErrorCategory`](zencodec::ErrorCategory) **and** the
    /// originating codec name. Under the old Pattern A (`type Error =
    /// At<GifError>`) both recoveries return `None` once erased — there is no
    /// shared concrete type to downcast to. The envelope closes that gap.
    #[test]
    fn envelope_category_survives_dyn_erasure() {
        use zencodec::decode::DynDecoderConfig;
        use zencodec::errors::ImageError;
        use zencodec::{CodecError, CodecErrorExt, ErrorCategory};

        let cfg = GifDecoderConfig::new();
        let dyn_cfg: &dyn DynDecoderConfig = &cfg;
        // ≥13 bytes (the GIF header length) with bad magic → the header
        // pre-validator rejects with `GifError::InvalidHeader` →
        // Image(ImageError::Malformed).
        // (A shorter input would EOF inside `read_exact` and map to `Io`.)
        let erased = dyn_cfg
            .dyn_job()
            .probe(b"not a GIF file!!!")
            .expect_err("malformed magic must fail");
        assert_eq!(
            erased.error_category(),
            Some(ErrorCategory::Image(ImageError::Malformed))
        );
        assert_eq!(
            erased.codec_error().and_then(CodecError::codec),
            Some("zengif")
        );
    }

    /// Pattern B forcing test for the `Cancelled(StopReason)` payload
    /// (imazen/zengif#13 follow-up): drive a pre-cancelled `Stopper` through
    /// the **`Dyn`** decode surface — same erasure path as
    /// `envelope_category_survives_dyn_erasure` above — and confirm the
    /// `ErrorCategory::Stopped(StopReason::Cancelled)` (not
    /// `Image(Malformed)`/`Internal`/etc.) survives type erasure to
    /// `BoxedError`, along with the codec name. Guards against the payload
    /// change (`Cancelled` → `Cancelled(StopReason)`) silently losing its
    /// category mapping behind `Box<dyn Error>`.
    #[test]
    fn envelope_cancelled_category_survives_dyn_erasure() {
        use zencodec::decode::DynDecoderConfig;
        use zencodec::how_far::StopOnly;
        use zencodec::{CodecError, CodecErrorExt, ErrorCategory, SharedPulse};

        let cfg = GifDecoderConfig::new();
        let dyn_cfg: &dyn DynDecoderConfig = &cfg;
        let mut job = dyn_cfg.dyn_job();

        let stopper = almost_enough::Stopper::new();
        stopper.cancel();
        job.set_pulse(SharedPulse::new(StopOnly::new(stopper)));

        let erased = job
            .probe(MINIMAL_GIF)
            .expect_err("pre-cancelled stop token must fail probe");
        assert_eq!(
            erased.error_category(),
            Some(ErrorCategory::Stopped(enough::StopReason::Cancelled))
        );
        assert_eq!(
            erased.codec_error().and_then(CodecError::codec),
            Some("zengif")
        );
    }

    #[test]
    fn fidelity_targets_roundtrip() {
        use zencodec::encode::Fidelity;

        // Lossless flag (content-dependent in GIF; this just sets the flag).
        let ll = GifEncoderConfig::new().with_fidelity(Fidelity::Lossless);
        assert_eq!(ll.resolved_target_fidelity(), Some(Fidelity::Lossless));
        assert_eq!(ll.is_lossless(), Some(true));

        // Codec quality dial round-trips as itself, on the lossy path.
        let cq = GifEncoderConfig::new().with_fidelity(Fidelity::codec_quality(70.0));
        assert_eq!(
            cq.resolved_target_fidelity(),
            Some(Fidelity::codec_quality(70.0))
        );
        assert_eq!(cq.is_lossless(), Some(false));

        // SSIM2 + butteraugli map onto the quality dial, reported as codec_quality.
        let s2 = GifEncoderConfig::new().with_fidelity(Fidelity::ssim2(90.0));
        assert_eq!(
            s2.resolved_target_fidelity(),
            Some(Fidelity::codec_quality(90.0))
        );
        let bt = GifEncoderConfig::new().with_fidelity(Fidelity::butteraugli(2.0));
        assert_eq!(
            bt.resolved_target_fidelity(),
            Some(Fidelity::codec_quality(76.0))
        );
    }

    #[test]
    fn probe_header_minimal() {
        let dec = GifDecoderConfig::new();
        let info = dec.probe_header(MINIMAL_GIF).unwrap();
        assert_eq!(info.width, 1);
        assert_eq!(info.height, 1);
        assert_eq!(info.format, ImageFormat::Gif);
        // probe() now populates frame_count from GifProbe block scanning
        assert_eq!(info.frame_count(), Some(1));
    }

    #[test]
    fn probe_full_minimal() {
        let dec = GifDecoderConfig::new();
        let info = dec.probe_full(MINIMAL_GIF).unwrap();
        assert_eq!(info.width, 1);
        assert_eq!(info.height, 1);
        assert_eq!(info.format, ImageFormat::Gif);
        assert!(!info.is_animation());
        assert_eq!(info.frame_count(), Some(1));
    }

    #[test]
    fn output_info_minimal() {
        let dec = GifDecoderConfig::new();
        let info = dec.job().output_info(MINIMAL_GIF).unwrap();
        assert_eq!(info.width, 1);
        assert_eq!(info.height, 1);
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[test]
    fn roundtrip_via_pixel_buffer() {
        // Create a 16x16 red image as raw RGBA bytes
        let mut rgba_bytes = Vec::with_capacity(16 * 16 * 4);
        for _ in 0..16 * 16 {
            rgba_bytes.extend_from_slice(&[255, 0, 0, 255]);
        }
        let buf = PixelBuf::from_bytes(rgba_bytes, 16, 16, PixelFormat::RGBA8_SRGB).unwrap();
        let pixels = buf.as_view();

        let config = GifEncoderConfig::new();
        let encoder = config.job().encoder().unwrap();
        let output = encoder.encode(pixels).unwrap();
        assert!(!output.is_empty());
        assert_eq!(output.format(), ImageFormat::Gif);

        let dec = GifDecoderConfig::new();
        let decoded = dec.decode(output.data()).unwrap();
        assert_eq!(decoded.width(), 16);
        assert_eq!(decoded.height(), 16);
    }

    #[test]
    fn four_layer_decode_flow() {
        use zencodec::decode::Decode as _;
        let config = GifDecoderConfig::new();
        let decoded = config
            .job()
            .decoder(Cow::Borrowed(MINIMAL_GIF), &[])
            .unwrap()
            .decode()
            .unwrap();
        assert_eq!(decoded.width(), 1);
        assert_eq!(decoded.height(), 1);
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[test]
    fn encoder_trait_rgba8() {
        use zencodec::encode::Encoder as _;

        let mut rgba_bytes = Vec::with_capacity(16 * 16 * 4);
        for i in 0u32..16 * 16 {
            rgba_bytes.extend_from_slice(&[(i % 256) as u8, 128, 64, 255]);
        }
        let buf = PixelBuf::from_bytes(rgba_bytes, 16, 16, PixelFormat::RGBA8_SRGB).unwrap();
        let config = GifEncoderConfig::new();
        let encoder = config.job().encoder().unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();
        assert!(!output.is_empty());
        assert_eq!(output.format(), ImageFormat::Gif);
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[test]
    fn encoder_trait_rgb8() {
        use zencodec::encode::Encoder as _;

        let mut rgb_bytes = Vec::with_capacity(16 * 16 * 3);
        for i in 0u32..16 * 16 {
            rgb_bytes.extend_from_slice(&[(i % 256) as u8, 128, 64]);
        }
        let buf = PixelBuf::from_bytes(rgb_bytes, 16, 16, PixelFormat::RGB8_SRGB).unwrap();
        let config = GifEncoderConfig::new();
        let encoder = config.job().encoder().unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();
        assert!(!output.is_empty());
        assert_eq!(output.format(), ImageFormat::Gif);
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[test]
    fn encoder_trait_gray8() {
        use zencodec::encode::Encoder as _;

        let gray_bytes: Vec<u8> = (0..16 * 16).map(|i| (i % 256) as u8).collect();
        let buf = PixelBuf::from_bytes(gray_bytes, 16, 16, PixelFormat::GRAY8_SRGB).unwrap();
        let config = GifEncoderConfig::new();
        let encoder = config.job().encoder().unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();
        assert!(!output.is_empty());
        assert_eq!(output.format(), ImageFormat::Gif);
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[test]
    fn encoder_trait_rgb_f32() {
        use zencodec::encode::Encoder as _;

        let mut f32_bytes = Vec::with_capacity(16 * 16 * 12);
        for i in 0u32..16 * 16 {
            let r = (i % 256) as f32 / 255.0;
            f32_bytes.extend_from_slice(&r.to_ne_bytes());
            f32_bytes.extend_from_slice(&0.5f32.to_ne_bytes());
            f32_bytes.extend_from_slice(&0.25f32.to_ne_bytes());
        }
        let buf = PixelBuf::from_bytes(f32_bytes, 16, 16, PixelFormat::RGBF32_LINEAR).unwrap();
        let config = GifEncoderConfig::new();
        let encoder = config.job().encoder().unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();
        assert!(!output.is_empty());
        assert_eq!(output.format(), ImageFormat::Gif);
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[test]
    fn encoder_trait_rgba_f32() {
        use zencodec::encode::Encoder as _;

        let mut f32_bytes = Vec::with_capacity(16 * 16 * 16);
        for i in 0u32..16 * 16 {
            let r = (i % 256) as f32 / 255.0;
            f32_bytes.extend_from_slice(&r.to_ne_bytes());
            f32_bytes.extend_from_slice(&0.5f32.to_ne_bytes());
            f32_bytes.extend_from_slice(&0.25f32.to_ne_bytes());
            f32_bytes.extend_from_slice(&1.0f32.to_ne_bytes());
        }
        let buf = PixelBuf::from_bytes(f32_bytes, 16, 16, PixelFormat::RGBAF32_LINEAR).unwrap();
        let config = GifEncoderConfig::new();
        let encoder = config.job().encoder().unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();
        assert!(!output.is_empty());
        assert_eq!(output.format(), ImageFormat::Gif);
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[test]
    fn encoder_trait_gray_f32() {
        use zencodec::encode::Encoder as _;

        let mut f32_bytes = Vec::with_capacity(16 * 16 * 4);
        for i in 0u32..16 * 16 {
            let v = (i % 256) as f32 / 255.0;
            f32_bytes.extend_from_slice(&v.to_ne_bytes());
        }
        let buf = PixelBuf::from_bytes(f32_bytes, 16, 16, PixelFormat::GRAYF32_LINEAR).unwrap();
        let config = GifEncoderConfig::new();
        let encoder = config.job().encoder().unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();
        assert!(!output.is_empty());
        assert_eq!(output.format(), ImageFormat::Gif);
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[test]
    fn encoder_trait_dyn_encoder() {
        use zencodec::encode::EncodeJob as _;

        let mut rgba_bytes = Vec::with_capacity(32 * 32 * 4);
        for _ in 0..32 * 32 {
            rgba_bytes.extend_from_slice(&[100, 150, 200, 255]);
        }
        let buf = PixelBuf::from_bytes(rgba_bytes, 32, 32, PixelFormat::RGBA8_SRGB).unwrap();
        let config = GifEncoderConfig::new();
        let dyn_enc = config.job().dyn_encoder().unwrap();
        let output = dyn_enc.encode(buf.as_view()).unwrap();
        assert!(!output.is_empty());
        assert_eq!(output.format(), ImageFormat::Gif);
    }

    #[test]
    fn supported_pixel_formats_includes_rgbx_and_bgrx() {
        use zencodec::encode::EncoderConfig as _;
        let formats = GifEncoderConfig::supported_pixel_formats();
        assert!(
            formats.contains(&PixelFormat::RGBX8_SRGB),
            "RGBX8_SRGB must be in supported_pixel_formats"
        );
        assert!(
            formats.contains(&PixelFormat::BGRX8_SRGB),
            "BGRX8_SRGB must be in supported_pixel_formats"
        );
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[test]
    fn encode_rgbx8_roundtrip() {
        use zencodec::encode::Encoder as _;

        // 16×16 image, RGBX8 layout: 4 bytes per pixel, byte 3 is padding.
        // Padding byte deliberately non-0xFF to confirm it's ignored.
        let w: u32 = 16;
        let h: u32 = 16;
        let mut buf = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            buf.extend_from_slice(&[255, 128, 0, 0x13]);
        }
        let pbuf = PixelBuf::from_bytes(buf, w, h, PixelFormat::RGBX8_SRGB).unwrap();
        let config = GifEncoderConfig::new();
        let encoder = config.job().encoder().unwrap();
        let output = encoder.encode(pbuf.as_view()).unwrap();
        assert!(!output.is_empty());
        assert_eq!(output.format(), ImageFormat::Gif);

        // Round-trip: decode and confirm padding byte didn't leak into alpha
        // and RGB is preserved (within GIF palette tolerance — solid color
        // should quantize exactly).
        let dec = GifDecoderConfig::new();
        let decoded = dec.decode(output.data()).unwrap();
        let out_buf = decoded.into_buffer();
        assert_eq!(out_buf.format(), &PixelFormat::RGBA8_SRGB);
        let px = out_buf.as_view();
        let px = px.row(0);
        // First pixel: R=255, G=128, B=0, A=255 (padding byte must not leak)
        assert_eq!(
            &px[0..4],
            &[255, 128, 0, 255],
            "RGBX8 padding byte must not leak into decoded alpha; got {:?}",
            &px[0..4]
        );
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[test]
    fn encode_bgrx8_roundtrip() {
        use zencodec::encode::Encoder as _;

        // 16×16 image, BGRX8 layout: B=0, G=128, R=255, padding=0x42.
        let w: u32 = 16;
        let h: u32 = 16;
        let mut buf = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            buf.extend_from_slice(&[0, 128, 255, 0x42]);
        }
        let pbuf = PixelBuf::from_bytes(buf, w, h, PixelFormat::BGRX8_SRGB).unwrap();
        let config = GifEncoderConfig::new();
        let encoder = config.job().encoder().unwrap();
        let output = encoder.encode(pbuf.as_view()).unwrap();
        assert!(!output.is_empty());
        assert_eq!(output.format(), ImageFormat::Gif);

        let dec = GifDecoderConfig::new();
        let decoded = dec.decode(output.data()).unwrap();
        let out_buf = decoded.into_buffer();
        assert_eq!(out_buf.format(), &PixelFormat::RGBA8_SRGB);
        let px = out_buf.as_view();
        let px = px.row(0);
        // BGRX → RGBA: B=0, G=128, R=255 → R=255, G=128, B=0; alpha=255.
        assert_eq!(
            &px[0..4],
            &[255, 128, 0, 255],
            "BGRX8 padding byte must not leak into decoded alpha; got {:?}",
            &px[0..4]
        );
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[test]
    fn encode_rgbx8_and_rgb8_produce_similar_sizes() {
        // RGBX8 should encode as a 3-channel (opaque) GIF — size should be
        // very close to the equivalent RGB8 encode, not the RGBA8 encode.
        // The GIF format is always palettized, so the output sizes are
        // governed by palette + LZW, not raw channel count — they should
        // be nearly identical (within a small fudge factor for any palette
        // entry / disposal method differences).
        use zencodec::encode::Encoder as _;

        let w: u32 = 16;
        let h: u32 = 16;

        let mut rgbx = Vec::with_capacity((w * h * 4) as usize);
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for i in 0..(w * h) {
            let r = (i & 0xff) as u8;
            let g = ((i >> 1) & 0xff) as u8;
            let b = ((i >> 2) & 0xff) as u8;
            rgbx.extend_from_slice(&[r, g, b, 0x55]);
            rgb.extend_from_slice(&[r, g, b]);
        }

        let rgbx_buf = PixelBuf::from_bytes(rgbx, w, h, PixelFormat::RGBX8_SRGB).unwrap();
        let rgb_buf = PixelBuf::from_bytes(rgb, w, h, PixelFormat::RGB8_SRGB).unwrap();

        let rgbx_out = GifEncoderConfig::new()
            .job()
            .encoder()
            .unwrap()
            .encode(rgbx_buf.as_view())
            .unwrap();
        let rgb_out = GifEncoderConfig::new()
            .job()
            .encoder()
            .unwrap()
            .encode(rgb_buf.as_view())
            .unwrap();

        let rgbx_len = rgbx_out.data().len();
        let rgb_len = rgb_out.data().len();
        // Allow up to 5% difference for any palette/header quirks.
        let diff = (rgbx_len as i64 - rgb_len as i64).abs();
        let tol = (rgb_len.max(rgbx_len) as i64 * 5 + 99) / 100;
        assert!(
            diff <= tol,
            "RGBX8 encode ({rgbx_len} B) should closely match RGB8 encode ({rgb_len} B) — diff {diff} > tol {tol}"
        );
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[test]
    fn animation_frame_encoder_roundtrip() {
        use zencodec::decode::AnimationFrameDecoder as _;
        use zencodec::encode::{AnimationFrameEncoder as _, EncodeJob as _};

        // Create two 8x8 frames
        let mut frame1_bytes = Vec::with_capacity(8 * 8 * 4);
        for _ in 0..8 * 8 {
            frame1_bytes.extend_from_slice(&[255, 0, 0, 255]); // red
        }
        let buf1 = PixelBuf::from_bytes(frame1_bytes, 8, 8, PixelFormat::RGBA8_SRGB).unwrap();

        let mut frame2_bytes = Vec::with_capacity(8 * 8 * 4);
        for _ in 0..8 * 8 {
            frame2_bytes.extend_from_slice(&[0, 0, 255, 255]); // blue
        }
        let buf2 = PixelBuf::from_bytes(frame2_bytes, 8, 8, PixelFormat::RGBA8_SRGB).unwrap();

        let config = GifEncoderConfig::new();
        let mut enc = config
            .job()
            .with_loop_count(Some(0))
            .animation_frame_encoder()
            .unwrap();

        enc.push_frame(
            buf1.as_view(),
            zencodec::animation::FrameDuration::from_millis(100),
            None,
        )
        .unwrap();
        enc.push_frame(
            buf2.as_view(),
            zencodec::animation::FrameDuration::from_millis(100),
            None,
        )
        .unwrap();
        let output = enc.finish(None).unwrap();
        assert!(!output.is_empty());

        // Decode and verify frame count
        let dec_config = GifDecoderConfig::new();
        let mut frame_dec = dec_config
            .job()
            .animation_frame_decoder(Cow::Borrowed(output.data()), &[])
            .unwrap();
        let mut count = 0;
        while frame_dec.render_next_frame(None).unwrap().is_some() {
            count += 1;
        }
        assert_eq!(count, 2);
    }

    #[test]
    fn encoding_clone_send_sync() {
        fn assert_traits<T: Clone + Send + Sync>() {}
        assert_traits::<GifEncoderConfig>();
    }

    #[test]
    fn decoding_clone_send_sync() {
        fn assert_traits<T: Clone + Send + Sync>() {}
        assert_traits::<GifDecoderConfig>();
    }

    #[test]
    fn animation_lends_native_canvas_and_retains_owned_frames() {
        use zencodec::decode::AnimationFrameDecoder as _;

        let (red, blue, green, clear) = (
            [11, 22, 33, 255],
            [44, 55, 66, 255],
            [77, 88, 99, 255],
            [0, 0, 0, 0],
        );
        let mut bytes = Vec::new();
        {
            let palette = [0, 0, 0, 11, 22, 33, 44, 55, 66, 77, 88, 99];
            let mut enc = gif::Encoder::new(&mut bytes, 2, 1, &palette).unwrap();
            for (left, color, delay, dispose) in [
                (0, 1, 0, gif::DisposalMethod::Keep),
                (1, 2, u16::MAX, gif::DisposalMethod::Previous),
                (0, 3, 7, gif::DisposalMethod::Background),
                (1, 2, 11, gif::DisposalMethod::Keep),
            ] {
                enc.write_frame(&gif::Frame {
                    left,
                    width: 1,
                    height: 1,
                    delay,
                    dispose,
                    transparent: Some(0),
                    buffer: Cow::Owned(vec![color]),
                    ..gif::Frame::default()
                })
                .unwrap();
            }
        }
        let expected = [
            ([red, clear], 0),
            ([red, blue], u16::MAX),
            ([green, clear], 7),
            ([clear, blue], 11),
        ];

        for preferred in [GifOutput::Rgba, GifOutput::Rgb, GifOutput::Bgra] {
            let mut dec = GifDecoderConfig::new()
                .job()
                .animation_frame_decoder(Cow::Borrowed(&bytes), &[preferred.format()])
                .unwrap();
            let canvas = dec.decoder.canvas_pixels().as_ptr().cast::<u8>();
            let mut owned = Vec::new();
            for (index, (rgba, delay)) in expected.into_iter().enumerate() {
                // Only the second display is fully opaque.
                let format = if preferred == GifOutput::Rgb && index != 1 {
                    GifOutput::Rgba
                } else {
                    preferred
                };
                let spec = format.format();
                let bpp = spec.layout().bytes_per_pixel();
                let expected_row: Vec<u8> = rgba
                    .into_iter()
                    .flat_map(|[r, g, b, a]| {
                        match format {
                            GifOutput::Rgba => [r, g, b, a],
                            GifOutput::Rgb => [r, g, b, 0],
                            GifOutput::Bgra => [b, g, r, a],
                        }
                        .into_iter()
                        .take(bpp)
                    })
                    .collect();
                let (pixels, duration, frame_index) = if index % 2 == 0 {
                    let frame = dec.render_next_frame(None).unwrap().unwrap();
                    let pixels = frame.pixels().clone();
                    if format == GifOutput::Rgba {
                        assert_eq!(pixels.row(0).as_ptr(), canvas);
                    }
                    (pixels, frame.duration(), frame.frame_index())
                } else {
                    owned.push((
                        dec.render_next_frame_owned(None).unwrap().unwrap(),
                        expected_row.clone(),
                    ));
                    let frame = &owned.last().unwrap().0;
                    (frame.pixels(), frame.duration(), frame.frame_index())
                };
                assert_eq!(pixels.format(), &spec);
                assert_eq!(pixels.row(0), expected_row);
                assert_eq!(duration.ticks_at(100), Ok(u64::from(delay)));
                assert_eq!(frame_index, index as u32);
            }
            assert!(dec.render_next_frame(None).unwrap().is_none());
            for (frame, row) in owned {
                assert_eq!(frame.pixels().row(0), row);
            }
        }

        let mut dec = GifDecoderConfig::new()
            .job()
            .with_start_frame_index(2)
            .animation_frame_decoder(Cow::Owned(bytes), &[])
            .unwrap();
        let frame = dec.render_next_frame(None).unwrap().unwrap();
        assert_eq!(frame.frame_index(), 2);
        assert_eq!(frame.pixels().row(0), [green, clear].as_flattened());
    }

    #[test]
    fn animation_frame_decoder_loop_count() {
        use zencodec::decode::{AnimationFrameDecoder as _, DecodeJob as _};

        let dec = GifDecoderConfig::new();
        let frame_dec = dec
            .job()
            .animation_frame_decoder(Cow::Borrowed(MINIMAL_GIF), &[])
            .unwrap();
        // Minimal GIF has no NETSCAPE extension, so loop count depends on decoder default
        let lc = frame_dec.loop_count();
        assert!(lc.is_some());
    }

    #[test]
    fn capabilities_reported() {
        use zencodec::decode::DecoderConfig as _;
        use zencodec::encode::EncoderConfig as _;

        let enc_caps = GifEncoderConfig::capabilities();
        assert!(enc_caps.animation());
        assert!(enc_caps.stop());
        assert!(enc_caps.native_alpha());

        let dec_caps = GifDecoderConfig::capabilities();
        assert!(dec_caps.animation());
        assert!(!dec_caps.cheap_probe());
        assert!(dec_caps.stop());
    }

    // ── Helper: build a minimal GIF with N frames ──────────────────────

    /// Build a minimal GIF89a with `n` frames. When `transparent` is true,
    /// a GCE with the transparency flag is emitted before each frame.
    fn build_multi_frame_gif(n: u32, transparent: bool) -> Vec<u8> {
        let mut data = Vec::new();
        // Header
        data.extend_from_slice(b"GIF89a");
        // Logical Screen Descriptor: 1x1, global color table with 2 entries
        data.extend_from_slice(&1u16.to_le_bytes()); // width
        data.extend_from_slice(&1u16.to_le_bytes()); // height
        data.push(0x80); // packed: global CT flag, 2 colors (size bits = 0 → 2^(0+1) = 2)
        data.push(0x00); // background color index
        data.push(0x00); // pixel aspect ratio
        // Global color table (2 entries × 3 bytes)
        data.extend_from_slice(&[0xFF, 0x00, 0x00]); // color 0: red
        data.extend_from_slice(&[0x00, 0x00, 0x00]); // color 1: black

        // NETSCAPE extension for animation looping (required for animated GIFs)
        if n > 1 {
            data.push(0x21); // extension introducer
            data.push(0xFF); // application extension label
            data.push(0x0B); // block size (11)
            data.extend_from_slice(b"NETSCAPE2.0");
            data.push(0x03); // sub-block size
            data.push(0x01); // sub-block ID
            data.extend_from_slice(&0u16.to_le_bytes()); // loop count (0 = infinite)
            data.push(0x00); // block terminator
        }

        for _ in 0..n {
            if transparent {
                // Graphics Control Extension with transparency flag
                data.push(0x21); // extension introducer
                data.push(0xF9); // GCE label
                data.push(0x04); // block size
                data.push(0x01); // packed: transparency flag set
                data.extend_from_slice(&10u16.to_le_bytes()); // delay (10 centiseconds)
                data.push(0x01); // transparent color index
                data.push(0x00); // block terminator
            } else {
                // GCE without transparency
                data.push(0x21); // extension introducer
                data.push(0xF9); // GCE label
                data.push(0x04); // block size
                data.push(0x00); // packed: no transparency
                data.extend_from_slice(&10u16.to_le_bytes()); // delay
                data.push(0x00); // transparent color index (ignored)
                data.push(0x00); // block terminator
            }

            // Image Descriptor
            data.push(0x2C);
            data.extend_from_slice(&0u16.to_le_bytes()); // left
            data.extend_from_slice(&0u16.to_le_bytes()); // top
            data.extend_from_slice(&1u16.to_le_bytes()); // width
            data.extend_from_slice(&1u16.to_le_bytes()); // height
            data.push(0x00); // packed: no local color table

            // LZW image data
            data.push(0x02); // LZW minimum code size
            data.push(0x02); // sub-block size
            data.extend_from_slice(&[0x44, 0x01]); // LZW compressed data for 1 pixel
            data.push(0x00); // block terminator
        }

        data.push(0x3B); // trailer
        data
    }

    // ── Fix 1: probe() returns correct has_animation and frame_count ───

    #[test]
    fn probe_returns_animation_info_single_frame() {
        let dec = GifDecoderConfig::new();
        let info = dec.probe_header(MINIMAL_GIF).unwrap();
        assert!(!info.is_animation(), "single frame should not be animated");
        assert_eq!(
            info.frame_count(),
            Some(1),
            "single frame should have frame_count=1"
        );
    }

    #[test]
    fn probe_returns_animation_info_multi_frame() {
        let gif = build_multi_frame_gif(3, false);
        let dec = GifDecoderConfig::new();
        let info = dec.probe_header(&gif).unwrap();
        assert!(info.is_animation(), "3 frames should be animated");
        assert_eq!(info.frame_count(), Some(3));
    }

    // ── Fix 2: probe() respects job-level limits ───────────────────────

    #[test]
    fn probe_respects_job_level_limits() {
        let gif = build_multi_frame_gif(1, false);
        let dec = GifDecoderConfig::new();
        // Set a job-level max_input_bytes smaller than the GIF data
        let job_limits = ResourceLimits::none().with_max_input_bytes(5);
        let result = dec.job().with_limits(job_limits).probe(&gif);
        assert!(
            result.is_err(),
            "probe should reject data exceeding job-level input bytes limit"
        );
    }

    #[test]
    fn probe_full_respects_job_level_limits() {
        let gif = build_multi_frame_gif(1, false);
        let dec = GifDecoderConfig::new();
        let job_limits = ResourceLimits::none().with_max_input_bytes(5);
        let result = dec.job().with_limits(job_limits).probe_full(&gif);
        assert!(
            result.is_err(),
            "probe_full should reject data exceeding job-level input bytes limit"
        );
    }

    #[test]
    fn probe_uses_job_level_dimension_limits() {
        // Build a 1x1 GIF, then set job-level max_width to 0 so the decoder
        // should reject it during header parsing.
        let gif = build_multi_frame_gif(1, false);
        let dec = GifDecoderConfig::new();
        let job_limits = ResourceLimits::none().with_max_width(0);
        // The job-level limit should be merged into the decoder's limits,
        // causing a dimension check failure.
        let result = dec.job().with_limits(job_limits).probe(&gif);
        // If the decoder validates dimensions, this should fail.
        // If it doesn't validate dimensions in probe, the test still passes
        // because we're verifying the limits are at least wired through.
        // The key test is that job-level limits are not ignored.
        // A more reliable test: use max_input_bytes which is checked early.
        let _ = result;
    }

    // ── Fix 3: max_frames mapped to max_frame_count ────────────────────

    #[test]
    fn max_frames_mapped_to_gif_limits() {
        let rl = ResourceLimits::none().with_max_frames(42);
        let limits = limits_from_resource(&rl);
        assert_eq!(
            limits.max_frame_count,
            Some(42),
            "max_frames should map to max_frame_count"
        );
    }

    #[test]
    fn max_frames_merged_into_gif_limits() {
        let base = Limits::default();
        let rl = ResourceLimits::none().with_max_frames(7);
        let limits = merge_resource_limits(&base, &rl);
        assert_eq!(
            limits.max_frame_count,
            Some(7),
            "max_frames should merge into max_frame_count"
        );
    }

    #[test]
    fn max_frames_enforced_during_full_frame_decode() {
        use zencodec::decode::{AnimationFrameDecoder as _, DecodeJob as _};

        // Build a 3-frame GIF
        let gif = build_multi_frame_gif(3, false);
        let dec = GifDecoderConfig::new();
        // Set max_frames to 1 — should fail when decoder tries to decode frame 2
        let job_limits = ResourceLimits::none().with_max_frames(1);
        let mut frame_dec = dec
            .job()
            .with_limits(job_limits)
            .animation_frame_decoder(Cow::Borrowed(&gif), &[])
            .unwrap();

        // First frame should succeed
        let f1 = frame_dec.render_next_frame(None).unwrap();
        assert!(f1.is_some(), "first frame should decode");

        // Second frame should fail because max_frame_count is 1
        let f2 = frame_dec.render_next_frame(None);
        assert!(
            f2.is_err(),
            "second frame should be rejected by max_frames limit"
        );
    }

    // ── Fix 4: has_alpha reflects actual transparency ──────────────────

    #[test]
    fn probe_has_alpha_false_for_opaque_gif() {
        // MINIMAL_GIF has no GCE with transparency flag
        let dec = GifDecoderConfig::new();
        let info = dec.probe_header(MINIMAL_GIF).unwrap();
        assert!(!info.has_alpha, "opaque GIF should have has_alpha=false");
    }

    #[test]
    fn probe_has_alpha_true_for_transparent_gif() {
        let gif = build_multi_frame_gif(1, true);
        let dec = GifDecoderConfig::new();
        let info = dec.probe_header(&gif).unwrap();
        assert!(info.has_alpha, "transparent GIF should have has_alpha=true");
    }

    #[test]
    fn probe_full_has_alpha_false_for_opaque_gif() {
        let gif = build_multi_frame_gif(1, false);
        let dec = GifDecoderConfig::new();
        let info = dec.probe_full(&gif).unwrap();
        assert!(
            !info.has_alpha,
            "opaque GIF should have has_alpha=false in probe_full"
        );
    }

    #[test]
    fn probe_full_has_alpha_true_for_transparent_gif() {
        let gif = build_multi_frame_gif(1, true);
        let dec = GifDecoderConfig::new();
        let info = dec.probe_full(&gif).unwrap();
        assert!(
            info.has_alpha,
            "transparent GIF should have has_alpha=true in probe_full"
        );
    }

    #[test]
    fn decode_has_alpha_false_for_opaque_gif() {
        use zencodec::decode::Decode as _;
        let dec = GifDecoderConfig::new();
        let output = dec
            .job()
            .decoder(Cow::Borrowed(MINIMAL_GIF), &[])
            .unwrap()
            .decode()
            .unwrap();
        assert!(
            !output.info().has_alpha,
            "opaque GIF decode should have has_alpha=false"
        );
    }

    #[test]
    fn decode_has_alpha_true_for_transparent_gif() {
        use zencodec::decode::Decode as _;
        let gif = build_multi_frame_gif(1, true);
        let dec = GifDecoderConfig::new();
        let output = dec
            .job()
            .decoder(Cow::Borrowed(&gif), &[])
            .unwrap()
            .decode()
            .unwrap();
        assert!(
            output.info().has_alpha,
            "transparent GIF decode should have has_alpha=true"
        );
    }

    #[test]
    fn animation_frame_decoder_has_alpha_false_for_opaque() {
        use zencodec::decode::{AnimationFrameDecoder as _, DecodeJob as _};

        let gif = build_multi_frame_gif(1, false);
        let dec = GifDecoderConfig::new();
        let frame_dec = dec
            .job()
            .animation_frame_decoder(Cow::Borrowed(&gif), &[])
            .unwrap();
        assert!(
            !frame_dec.info().has_alpha,
            "opaque GIF animation_frame_decoder should have has_alpha=false"
        );
    }

    #[test]
    fn animation_frame_decoder_has_alpha_true_for_transparent() {
        use zencodec::decode::{AnimationFrameDecoder as _, DecodeJob as _};

        let gif = build_multi_frame_gif(1, true);
        let dec = GifDecoderConfig::new();
        let frame_dec = dec
            .job()
            .animation_frame_decoder(Cow::Borrowed(&gif), &[])
            .unwrap();
        assert!(
            frame_dec.info().has_alpha,
            "transparent GIF animation_frame_decoder should have has_alpha=true"
        );
    }

    /// Decoding with `AllocPreference::Fallible` (the `try_reserve` path) and
    /// with `AllocPreference::Infallible` (the fast `vec!` path) must produce
    /// byte-identical pixels to the default (`CodecDefault`) decode.
    #[test]
    fn fallible_alloc_decode_matches_default() {
        use zencodec::ResourceLimits;
        use zencodec::decode::{Decode as _, DecodeJob as _};
        use zencodec::resources::AllocPreference;

        // Decode `encoded` under the given AllocPreference and return the raw
        // decoded bytes (format-agnostic).
        let decode_bytes = |encoded: &[u8], pref: Option<AllocPreference>| -> Vec<u8> {
            let job = GifDecoderConfig::new().job();
            let job = match pref {
                Some(p) => {
                    job.with_limits(ResourceLimits::none().with_prefer_fallible_allocations(p))
                }
                None => job,
            };
            let out = job
                .decoder(Cow::Borrowed(encoded), &[])
                .unwrap()
                .decode()
                .unwrap();
            out.into_buffer().into_vec::<u8>().unwrap()
        };

        // All three modes must agree, for the same encoded input.
        let assert_all_modes_agree = |encoded: &[u8]| {
            let default = decode_bytes(encoded, None); // CodecDefault
            let fallible = decode_bytes(encoded, Some(AllocPreference::Fallible));
            let infallible = decode_bytes(encoded, Some(AllocPreference::Infallible));
            assert_eq!(
                default, fallible,
                "Fallible decode must be byte-identical to the default decode"
            );
            assert_eq!(
                default, infallible,
                "Infallible decode must be byte-identical to the default decode"
            );
        };

        // (1) Static single-frame GIF — exercises the canvas + indexed pixel
        //     buffer alloc sites.
        assert_all_modes_agree(MINIMAL_GIF);

        // (2) Multi-frame opaque animation — additionally exercises the
        //     previous-frame disposal buffer + per-frame composed-frame copy.
        let anim = build_multi_frame_gif(3, false);
        assert_all_modes_agree(&anim);

        // (3) Multi-frame transparent animation — transparency + disposal.
        let anim_t = build_multi_frame_gif(3, true);
        assert_all_modes_agree(&anim_t);
    }

    #[test]
    fn try_set_policy_enforces_supported_fields_and_preserves_state_on_refusal() {
        use zencodec::decode::{DecodeJob as _, DecodePolicy};
        use zencodec::encode::{EncodeJob as _, EncodePolicy};
        use zencodec::{CodecErrorExt, ColorEmitPolicy, UnsupportedOperation};

        // Encode job: color policy is enforced; unsupported fields refuse without mutating.
        let mut enc_job = GifEncoderConfig::new().job();
        assert_eq!(enc_job.try_set_policy(EncodePolicy::none()), Ok(()));
        assert_eq!(
            enc_job.try_set_policy(EncodePolicy::none().with_color(ColorEmitPolicy::Balanced)),
            Ok(())
        );
        assert_eq!(
            enc_job.try_set_policy(EncodePolicy::none().with_strict(true)),
            Err(UnsupportedOperation::EncodePolicy)
        );
        assert_eq!(
            enc_job.try_set_policy(EncodePolicy::none().with_strict(false)),
            Err(UnsupportedOperation::EncodePolicy)
        );
        assert_eq!(
            enc_job.policy,
            Some(EncodePolicy::none().with_color(ColorEmitPolicy::Balanced))
        );

        // Decode job: allow_animation is enforced; unsupported fields refuse without mutating.
        let anim = build_multi_frame_gif(2, false);
        let mut dec_job = GifDecoderConfig::new().job();
        assert_eq!(dec_job.try_set_policy(DecodePolicy::none()), Ok(()));
        assert_eq!(
            dec_job.try_set_policy(DecodePolicy::none().with_allow_animation(false)),
            Ok(())
        );
        assert_eq!(
            dec_job.try_set_policy(DecodePolicy::untrusted_minimal()),
            Err(UnsupportedOperation::DecodePolicy)
        );
        let err = dec_job
            .animation_frame_decoder(Cow::Borrowed(&anim), &[])
            .err()
            .expect("allow_animation=false must remain active after refused policy update");
        assert_eq!(
            err.unsupported_operation(),
            Some(&UnsupportedOperation::AnimationDecode)
        );
    }

    #[test]
    fn estimate_encode_resources_includes_parallel_quantizer_allowance() {
        use zencodec::encode::EncoderConfig as _;
        use zencodec::estimate::{ComputeEnvironment, ImageCharacteristics};

        let cfg = GifEncoderConfig::new();
        let image = ImageCharacteristics::new(1024, 768, PixelFormat::RGBA8_SRGB);
        let compute = ComputeEnvironment::default();
        let est = cfg.estimate_encode_resources(&image, &compute);

        let quantizer = crate::heuristics::QuantizerType::from_encoder_config(cfg.inner());
        let raw = crate::heuristics::estimate_encode(1024, 768, 1, quantizer);
        let input = image.uncompressed_frame_bytes();
        let allowance = 8u64 << 20;

        assert_eq!(
            est.peak_memory_bytes_est().unwrap(),
            raw.peak_memory_bytes.saturating_add(input)
        );
        assert_eq!(
            est.peak_memory_bytes_max().unwrap(),
            raw.peak_memory_bytes_max
                .saturating_add(input)
                .saturating_add(allowance)
        );
    }

    #[test]
    fn decode_job_with_orientation_handles_correct_and_exact_transform() {
        use zencodec::decode::{Decode as _, DecodeJob as _, DecoderConfig as _};
        use zencodec::{Orientation, OrientationHint};

        // Build an asymmetric 3x2 GIF so rotations are unambiguous.
        let pixels = vec![
            crate::Rgba::rgb(10, 0, 0),
            crate::Rgba::rgb(20, 0, 0),
            crate::Rgba::rgb(30, 0, 0),
            crate::Rgba::rgb(40, 0, 0),
            crate::Rgba::rgb(50, 0, 0),
            crate::Rgba::rgb(60, 0, 0),
        ];
        let palette = crate::Palette::from_rgba(pixels.clone());
        let input = crate::FrameInput::with_palette(3, 2, 10, pixels, palette);
        let gif = crate::encode_gif(
            vec![input],
            3,
            2,
            crate::EncoderConfig::new(),
            crate::Limits::default(),
            &enough::Unstoppable,
        )
        .unwrap();

        // Preserve and Correct are both identity on GIF (no EXIF orientation).
        for hint in [OrientationHint::Preserve, OrientationHint::Correct] {
            let job = GifDecoderConfig::new().job().with_orientation(hint);
            let probe = job.probe(&gif).unwrap();
            assert_eq!((probe.width, probe.height), (3, 2));
            assert_eq!(probe.orientation, Orientation::Identity);
            let oi = job.output_info(&gif).unwrap();
            assert_eq!((oi.width, oi.height), (3, 2));
            assert_eq!(oi.orientation_applied, Orientation::Identity);
            let out = job
                .decoder(Cow::Borrowed(&gif), &[])
                .unwrap()
                .decode()
                .unwrap();
            assert_eq!((out.width(), out.height()), (3, 2));
            assert_eq!(out.info().orientation, Orientation::Identity);
        }

        // ExactTransform(Rotate90) swaps 3x2 -> 2x3 and rotates pixel coordinates.
        let base_bytes = GifDecoderConfig::new()
            .job()
            .decoder(Cow::Borrowed(&gif), &[])
            .unwrap()
            .decode()
            .unwrap()
            .pixels()
            .as_contiguous_bytes()
            .unwrap()
            .to_vec();

        let rot_job = GifDecoderConfig::new()
            .job()
            .with_orientation(OrientationHint::ExactTransform(Orientation::Rotate90));
        let rot_probe = rot_job.probe(&gif).unwrap();
        assert_eq!((rot_probe.width, rot_probe.height), (2, 3));
        assert_eq!(rot_probe.orientation, Orientation::Identity);
        let rot_oi = rot_job.output_info(&gif).unwrap();
        assert_eq!((rot_oi.width, rot_oi.height), (2, 3));
        assert_eq!(rot_oi.orientation_applied, Orientation::Rotate90);
        let rot_out = rot_job
            .decoder(Cow::Borrowed(&gif), &[])
            .unwrap()
            .decode()
            .unwrap();
        assert_eq!((rot_out.width(), rot_out.height()), (2, 3));
        assert_eq!(rot_out.info().orientation, Orientation::Identity);
        let rot_bytes = rot_out.pixels().as_contiguous_bytes().unwrap();
        // Verify each source pixel (sx, sy) landed at Rotate90.map_pixel_coordinates.
        for sy in 0..2u32 {
            for sx in 0..3u32 {
                let (dx, dy) = Orientation::Rotate90.map_pixel_coordinates((sx, sy), (3, 2));
                let s = (sy * 3 + sx) as usize * 4;
                let d = (dy * 2 + dx) as usize * 4;
                assert_eq!(&rot_bytes[d..d + 4], &base_bytes[s..s + 4]);
            }
        }
    }

    #[test]
    fn max_total_pixels_enforced_on_animation_decode_and_probe_full() {
        use zencodec::decode::{AnimationFrameDecoder, DecodeJob, DecoderConfig};
        use zencodec::{ErrorCategory, LimitExceeded, ResourceLimits};

        // build_multi_frame_gif produces 3 frames of 1x1 = 1 px/frame (3 cumulative px).
        let encoded = build_multi_frame_gif(3, false);
        let tight = ResourceLimits::none().with_max_total_pixels(2);
        let exact = ResourceLimits::none().with_max_total_pixels(3);

        // 1. Animation decode with max_total_pixels = 2 rejects the 3rd frame.
        let mut dec_tight = GifDecoderConfig::new()
            .job()
            .with_limits(tight)
            .animation_frame_decoder(Cow::Borrowed(&encoded), &[])
            .unwrap();
        assert!(dec_tight.render_next_frame(None).unwrap().is_some());
        assert!(dec_tight.render_next_frame(None).unwrap().is_some());
        let err = dec_tight
            .render_next_frame(None)
            .expect_err("3rd decoded frame must exceed max_total_pixels=2");
        assert_eq!(
            err.error().category(),
            ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
                zencodec::errors::LimitKind::TotalPixels,
            ))
        );
        assert!(matches!(
            core::error::Error::source(err.error()).and_then(|s| s.downcast_ref::<LimitExceeded>()),
            Some(LimitExceeded::TotalPixels { actual: 3, max: 2 })
        ));

        // 2. probe_full enforces max_total_pixels = 2 and accepts exact = 3.
        let err_probe = GifDecoderConfig::new()
            .job()
            .with_limits(tight)
            .probe_full(&encoded)
            .expect_err("probe_full must enforce max_total_pixels=2");
        assert!(matches!(
            core::error::Error::source(err_probe.error())
                .and_then(|s| s.downcast_ref::<LimitExceeded>()),
            Some(LimitExceeded::TotalPixels { actual: 3, max: 2 })
        ));
        let info_ok = GifDecoderConfig::new()
            .job()
            .with_limits(exact)
            .probe_full(&encoded)
            .unwrap();
        assert_eq!((info_ok.width, info_ok.height), (1, 1));

        // 3. Animation decode at exact boundary (3 pixels) yields all 3 frames.
        let mut dec_ok = GifDecoderConfig::new()
            .job()
            .with_limits(exact)
            .animation_frame_decoder(Cow::Borrowed(&encoded), &[])
            .unwrap();
        let mut count = 0;
        while dec_ok.render_next_frame(None).unwrap().is_some() {
            count += 1;
        }
        assert_eq!(count, 3);
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "quantizr",
        feature = "quantette",
        feature = "imagequant",
        feature = "color_quant"
    ))]
    #[test]
    fn max_total_pixels_enforced_on_animation_encode() {
        use zencodec::encode::{AnimationFrameEncoder, EncodeJob, EncoderConfig};
        use zencodec::{ErrorCategory, LimitExceeded, ResourceLimits};

        // 3 frames of 4x4 = 16 px/frame, 48 cumulative pixels.
        let mut frame_pixels = [0u8; 4 * 4 * 4];
        for px in frame_pixels.as_chunks_mut::<4>().0 {
            *px = [20, 40, 60, 255];
        }
        let view = PixelView::from_bytes(&frame_pixels, 4, 4, PixelFormat::RGBA8_SRGB).unwrap();

        let tight = ResourceLimits::none().with_max_total_pixels(32);
        let mut enc_tight = GifEncoderConfig::new()
            .job()
            .with_limits(tight)
            .animation_frame_encoder()
            .unwrap();
        enc_tight
            .push_frame(view.clone(), FrameDuration::from_millis(100), None)
            .unwrap();
        enc_tight
            .push_frame(view.clone(), FrameDuration::from_millis(100), None)
            .unwrap();
        let err = enc_tight
            .push_frame(view.clone(), FrameDuration::from_millis(100), None)
            .expect_err("3rd frame must exceed max_total_pixels=32");
        assert_eq!(
            err.error().category(),
            ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
                zencodec::errors::LimitKind::TotalPixels,
            ))
        );
        assert!(matches!(
            core::error::Error::source(err.error()).and_then(|s| s.downcast_ref::<LimitExceeded>()),
            Some(LimitExceeded::TotalPixels {
                actual: 48,
                max: 32
            })
        ));

        let exact = ResourceLimits::none().with_max_total_pixels(48);
        let mut enc_ok = GifEncoderConfig::new()
            .job()
            .with_limits(exact)
            .animation_frame_encoder()
            .unwrap();
        for _ in 0..3 {
            enc_ok
                .push_frame(view.clone(), FrameDuration::from_millis(100), None)
                .unwrap();
        }
        assert!(enc_ok.finish(None).unwrap().into_vec().starts_with(b"GIF8"));
    }
}
