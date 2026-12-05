//! Negotiation for the GIF encoder's native configuration.

use core::hash::{Hash, Hasher};
use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;

use zencodec::encode::{
    ConflictPolicy, ConflictResolution, CustomCodecParams, CustomParamsError, DecodeComplexity,
    DecodeComplexityError, DecodeComplexityOption, Effort, EffortError, EffortStep, EffortSupport,
    EncodeParams, EncodeParamsError, EncoderConfig as _, Fidelity, OperatingPoint,
    ResolutionAdjustment, ResolutionAxis, custom_params_eq,
};
use zencodec::estimate::ImageCharacteristics;

use super::GifEncoderConfig;
use crate::{EncoderConfig, QuantizerBackend, Repeat};
use zencodec::{ImageFormat, UnsupportedOperation};

pub(super) const SAMPLE_RANGE: [i32; 2] = [1024, 131_072];
const EFFORT_STEPS: [EffortStep; 3] = [
    EffortStep::new(Effort::FASTEST, "Small sample").with_native_effort(SAMPLE_RANGE[0]),
    EffortStep::new(Effort::BALANCED, "Medium sample").with_native_effort(66_048),
    EffortStep::new(Effort::MAX_PRACTICAL, "Full sample cap").with_native_effort(SAMPLE_RANGE[1]),
];

// A coarse reference score for one LZW expansion and one indexed-to-RGBA pass.
// Palette refinement is encoder-only and does not select a different decoder.
const DECODE_OPTIONS: [DecodeComplexityOption; 1] =
    [
        DecodeComplexityOption::new(DecodeComplexity::Normal, "GIF LZW")
            .with_alias(DecodeComplexity::Unconstrained)
            .with_decode_cost(1.0),
    ];

/// Optional native settings for a GIF encode request.
///
/// Unset fields inherit the template's settings. Submit this patch through
/// [`zencodec::encode::EncodeParams::with_custom`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct GifCustomParams {
    quantizer: Option<QuantizerBackend>,
    max_colors: Option<u16>,
    kmeans_sample_cap: Option<i32>,
    dithering: Option<u32>,
    shared_palette: Option<bool>,
    use_transparency: Option<bool>,
    lossy_tolerance: Option<u8>,
}

impl GifCustomParams {
    /// Create an empty patch.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Select a compiled quantizer backend.
    #[must_use]
    pub fn with_quantizer(mut self, backend: QuantizerBackend) -> Self {
        self.quantizer = Some(backend);
        self
    }

    /// Cap zenquant's generated palette at 3–256 entries, including any
    /// reserved shared-palette transparency entry. GIF color tables are
    /// padded to the next power of two when written.
    #[must_use]
    pub fn with_max_colors(mut self, max_colors: u16) -> Self {
        self.max_colors = Some(max_colors);
        self
    }

    /// Cap samples per zenquant pixel k-means iteration (1,024–131,072).
    /// This is the native value of the standard GIF effort control.
    #[must_use]
    pub fn with_kmeans_sample_cap(mut self, cap: i32) -> Self {
        self.kmeans_sample_cap = Some(cap);
        self
    }

    /// Set the dithering strength in 0.0–1.0 on a backend with dithering.
    #[must_use]
    pub fn with_dithering(mut self, strength: f32) -> Self {
        self.dithering = Some(float_bits(strength));
        self
    }

    /// Build a global palette from buffered frames when enabled.
    #[must_use]
    pub fn with_shared_palette(mut self, shared: bool) -> Self {
        self.shared_palette = Some(shared);
        self
    }

    /// Use transparency to omit unchanged pixels between frames when enabled.
    #[must_use]
    pub fn with_transparency(mut self, enabled: bool) -> Self {
        self.use_transparency = Some(enabled);
        self
    }

    /// Treat channel differences up to this value as unchanged between frames.
    #[must_use]
    pub fn with_lossy_tolerance(mut self, tolerance: u8) -> Self {
        self.lossy_tolerance = Some(tolerance);
        self
    }

    /// Requested quantizer backend, if set.
    pub fn quantizer(&self) -> Option<QuantizerBackend> {
        self.quantizer
    }

    /// Requested generated palette cap, if set.
    pub fn max_colors(&self) -> Option<u16> {
        self.max_colors
    }

    /// Requested pixel k-means sample cap, if set.
    pub fn kmeans_sample_cap(&self) -> Option<i32> {
        self.kmeans_sample_cap
    }

    /// Requested dithering strength, if set.
    pub fn dithering(&self) -> Option<f32> {
        self.dithering.map(f32::from_bits)
    }

    /// Requested shared-palette setting, if set.
    pub fn shared_palette(&self) -> Option<bool> {
        self.shared_palette
    }

    /// Requested transparency optimization, if set.
    pub fn use_transparency(&self) -> Option<bool> {
        self.use_transparency
    }

    /// Requested frame differencing tolerance, if set.
    pub fn lossy_tolerance(&self) -> Option<u8> {
        self.lossy_tolerance
    }
}

impl CustomCodecParams for GifCustomParams {
    fn format(&self) -> ImageFormat {
        ImageFormat::Gif
    }

    fn dyn_eq(&self, other: &dyn CustomCodecParams) -> bool {
        custom_params_eq(self, other)
    }
}

fn float_bits(value: f32) -> u32 {
    if value == 0.0 { 0 } else { value.to_bits() }
}

fn sample_cap(effort: Effort, image: Option<&ImageCharacteristics>) -> Option<i32> {
    match effort {
        Effort::Fixed(level) => Some(Effort::map_level_to_range(level, SAMPLE_RANGE)),
        Effort::Adaptive(base) => image
            .map(|image| Effort::adaptive_level_for_image(base, image))
            .map(|level| Effort::map_level_to_range(level, SAMPLE_RANGE)),
        Effort::CodecSpecific(cap) => Some(cap),
        _ => None,
    }
}

fn clamp_effort(effort: Effort) -> Result<Effort, EffortError> {
    effort.validate()?;
    match effort {
        Effort::Fixed(level) => Ok(Effort::Fixed(level.min(1.0))),
        Effort::Adaptive(base) => Ok(Effort::Adaptive(base.min(1.0))),
        Effort::CodecSpecific(cap) => Ok(Effort::CodecSpecific(
            cap.clamp(SAMPLE_RANGE[0], SAMPLE_RANGE[1]),
        )),
        _ => Err(EffortError::Unsupported),
    }
}

pub(super) fn decode_options() -> Cow<'static, [DecodeComplexityOption]> {
    Cow::Borrowed(&DECODE_OPTIONS)
}

pub(super) fn check_decode_complexity(tier: DecodeComplexity) -> Result<(), DecodeComplexityError> {
    if DECODE_OPTIONS[0].matches(tier) {
        Ok(())
    } else {
        Err(DecodeComplexityError::Unsupported)
    }
}

fn unsupported_custom(detail: &'static str) -> EncodeParamsError {
    EncodeParamsError::UnsupportedKnob {
        axis: ResolutionAxis::Custom,
        detail,
    }
}

fn invalid_custom(detail: &'static str) -> EncodeParamsError {
    EncodeParamsError::InvalidValue {
        axis: ResolutionAxis::Custom,
        detail,
    }
}

impl GifEncoderConfig {
    fn effort_is_active(&self) -> bool {
        #[cfg(feature = "zenquant")]
        {
            self.inner.quality >= 40
                && self.inner.global_palette.is_none()
                && matches!(
                    self.inner.resolve_quantizer_backend(),
                    Ok(Some(QuantizerBackend::Zenquant))
                )
        }
        #[cfg(not(feature = "zenquant"))]
        false
    }

    pub(super) fn effort_support(&self) -> EffortSupport {
        if self.effort_is_active() {
            EffortSupport::from_static(&EFFORT_STEPS)
                .with_max_fixed(Some(1.0))
                .with_adaptive(true)
                .with_native_range(SAMPLE_RANGE)
        } else {
            EffortSupport::unsupported()
        }
    }

    pub(super) fn set_effort(mut self, effort: Effort) -> Result<Self, EffortError> {
        if clamp_effort(effort)? != effort || !self.effort_is_active() {
            return Err(EffortError::Unsupported);
        }
        self.effort = Some(effort);
        Ok(self)
    }

    pub(super) fn native_effort(&self) -> Option<i32> {
        self.effort
            .filter(|_| self.effort_is_active())
            .and_then(|effort| sample_cap(effort, None))
    }

    fn resolved_sample_cap(
        &self,
        image: Option<&ImageCharacteristics>,
    ) -> Result<Option<i32>, EffortError> {
        match self.effort {
            None => Ok(self.effort_is_active().then_some(SAMPLE_RANGE[1])),
            Some(effort) if self.effort_is_active() => sample_cap(effort, image)
                .map(Some)
                .ok_or(EffortError::Unsupported),
            Some(_) => Err(EffortError::Unsupported),
        }
    }

    pub(super) fn encoder_settings(
        &self,
        image: Option<&ImageCharacteristics>,
    ) -> Result<Cow<'_, EncoderConfig>, UnsupportedOperation> {
        let cap = self
            .resolved_sample_cap(image)
            .map_err(|_| UnsupportedOperation::Effort)?;
        #[cfg(feature = "zenquant")]
        if let Some(cap) = cap.filter(|&cap| cap != SAMPLE_RANGE[1]) {
            let mut settings = self.inner.clone();
            settings.zenquant_sample_cap = Some(cap as usize);
            return Ok(Cow::Owned(settings));
        }
        let _ = cap;
        Ok(Cow::Borrowed(&self.inner))
    }

    pub(super) fn configure(
        mut self,
        params: &EncodeParams,
    ) -> Result<(Self, Vec<ResolutionAdjustment>), EncodeParamsError> {
        let policy = params.conflict_policy();
        let (custom, foreign) = policy.extract_custom::<GifCustomParams>(params)?;
        let custom = custom.cloned().unwrap_or_default();
        let mut adjustments: Vec<_> = foreign.into_iter().collect();
        if let Some(fidelity) = params.fidelity() {
            let tolerance = self.inner.lossy_tolerance;
            self = self.try_with_fidelity(fidelity)?;
            self.inner.lossy_tolerance = tolerance;
        }

        if let Some(backend) = custom.quantizer {
            if !backend.is_available() {
                return Err(unsupported_custom(
                    "requested GIF quantizer is not compiled in",
                ));
            }
            self.pin_quantizer(backend);
        }
        let mut backend = self.backend()?;
        let mut effort = self.choose_effort(params, &custom, &mut adjustments)?;
        if cfg!(feature = "zenquant")
            && effort.is_some()
            && requested_effort(params).is_some()
            && backend.is_some_and(|backend| backend != QuantizerBackend::Zenquant)
        {
            let (winner, adjustment) = policy.resolve_conflict(
                ResolutionAxis::Effort,
                "quantizer",
                "GIF effort requires the zenquant backend",
            )?;
            adjustments.push(adjustment);
            if winner == ConflictResolution::UseStandard {
                self.pin_quantizer(QuantizerBackend::Zenquant);
                backend = Some(QuantizerBackend::Zenquant);
            } else if custom.kmeans_sample_cap.is_none() {
                effort = None;
                self.effort = None;
            }
        }
        if params
            .fidelity()
            .is_some_and(|fidelity| !fidelity.is_lossless())
            && backend.is_none()
        {
            return Err(EncodeParamsError::UnsupportedKnob {
                axis: ResolutionAxis::Fidelity,
                detail: "GIF codec quality requires a quantizer backend",
            });
        }
        self.configure_custom(&custom, backend, policy, &mut adjustments)?;

        if let Some(effort) = effort {
            self = self.set_effort(effort)?;
        } else if self.effort.is_some() && !self.effort_is_active() {
            // A patch may replace the quantizer or fidelity of an effort-bearing template.
            return Err(EffortError::Unsupported.into());
        }
        if let Some(tier) = params.decode_complexity() {
            self.decode_complexity = Some(if check_decode_complexity(tier).is_ok() {
                tier
            } else if policy == ConflictPolicy::SnapToSupported {
                adjustments.push(ResolutionAdjustment::Snapped {
                    axis: ResolutionAxis::DecodeComplexity,
                    detail: "GIF has one LZW decode tier",
                });
                tier.snap_to_supported(&DECODE_OPTIONS)
                    .ok_or(DecodeComplexityError::Unsupported)?
                    .tier()
            } else {
                return Err(DecodeComplexityError::Unsupported.into());
            });
        }
        if let Some(quality) = params.alpha_quality() {
            if !quality.is_finite() || !(0.0..=100.0).contains(&quality) {
                return Err(EncodeParamsError::InvalidValue {
                    axis: ResolutionAxis::AlphaQuality,
                    detail: "alpha_quality must be finite and in 0.0..=100.0",
                });
            }
            let detail = "GIF has binary transparency and no independent alpha quality";
            if policy == ConflictPolicy::Strict {
                return Err(EncodeParamsError::UnsupportedKnob {
                    axis: ResolutionAxis::AlphaQuality,
                    detail,
                });
            }
            adjustments.push(ResolutionAdjustment::IgnoredUnsupported {
                axis: ResolutionAxis::AlphaQuality,
                detail,
            });
        }
        if params.prefer_streaming().is_some() {
            adjustments.push(ResolutionAdjustment::IgnoredUnsupported {
                axis: ResolutionAxis::Streaming,
                detail: "GIF has no configurable row streaming preference",
            });
        }
        Ok((self, adjustments))
    }

    fn choose_effort(
        &self,
        params: &EncodeParams,
        custom: &GifCustomParams,
        adjustments: &mut Vec<ResolutionAdjustment>,
    ) -> Result<Option<Effort>, EncodeParamsError> {
        let policy = params.conflict_policy();
        let request = requested_effort(params);
        if params.effort().is_some() && params.generic_effort().is_some() {
            let detail = "algebraic effort takes precedence over generic_effort";
            if policy == ConflictPolicy::Strict {
                return Err(CustomParamsError::Conflict {
                    axis: ResolutionAxis::Effort,
                    detail,
                }
                .into());
            }
            adjustments.push(ResolutionAdjustment::StandardOverridden {
                axis: ResolutionAxis::Effort,
                detail,
            });
        }
        let mut selected = if let Some(request) = request {
            let clamped = clamp_effort(request)?;
            if clamped != request {
                if policy != ConflictPolicy::SnapToSupported {
                    return Err(EffortError::Unsupported.into());
                }
                adjustments.push(ResolutionAdjustment::Clamped {
                    axis: ResolutionAxis::Effort,
                    detail: "effort clamped to the zenquant sample range",
                });
            }
            Some(clamped)
        } else {
            None
        };
        if let Some(cap) = custom.kmeans_sample_cap {
            if !(SAMPLE_RANGE[0]..=SAMPLE_RANGE[1]).contains(&cap) {
                return Err(invalid_custom(
                    "k-means sample cap must be in 1024..=131072",
                ));
            }
            if let Some(effort) = selected {
                if sample_cap(effort, None) != Some(cap) {
                    let (winner, adjustment) = policy.resolve_conflict(
                        ResolutionAxis::Effort,
                        "kmeans_sample_cap",
                        "both effort and kmeans_sample_cap set the zenquant sample cap",
                    )?;
                    adjustments.push(adjustment);
                    if winner == ConflictResolution::UseCustom {
                        selected = Some(Effort::CodecSpecific(cap));
                    }
                }
            } else {
                selected = Some(Effort::CodecSpecific(cap));
            }
        }
        Ok(selected)
    }

    fn backend(&self) -> Result<Option<QuantizerBackend>, EncodeParamsError> {
        self.inner
            .resolve_quantizer_backend()
            .map_err(|err| EncodeParamsError::Codec(Box::new(err)))
    }

    fn pin_quantizer(&mut self, backend: QuantizerBackend) {
        // A one-entry series makes this a required runtime choice.
        #[cfg(any(
            feature = "zenquant",
            feature = "quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        ))]
        {
            self.inner.quantizer = None;
        }
        self.inner.quantizer_preference = Some(vec![backend]);
    }

    fn configure_custom(
        &mut self,
        custom: &GifCustomParams,
        backend: Option<QuantizerBackend>,
        policy: ConflictPolicy,
        adjustments: &mut Vec<ResolutionAdjustment>,
    ) -> Result<(), EncodeParamsError> {
        if let Some(enabled) = custom.use_transparency {
            self.inner.use_transparency = enabled;
        }
        if let Some(tolerance) = custom.lossy_tolerance {
            self.inner.lossy_tolerance = tolerance;
        }
        if let Some(colors) = custom.max_colors {
            if !(3..=256).contains(&colors) {
                return Err(invalid_custom("max_colors must be in 3..=256"));
            }
            if backend != Some(QuantizerBackend::Zenquant) {
                return Err(unsupported_custom(
                    "max_colors requires the zenquant backend",
                ));
            }
        }
        #[cfg(feature = "zenquant")]
        let mut max_colors = custom.max_colors;
        if self.is_lossless() == Some(true) {
            if self.inner.use_transparency && self.inner.lossy_tolerance != 0 {
                let (winner, adjustment) = policy.resolve_conflict(
                    ResolutionAxis::Fidelity,
                    "lossy_tolerance",
                    "lossless fidelity requires exact frame differencing",
                )?;
                adjustments.push(adjustment);
                if winner == ConflictResolution::UseStandard {
                    self.inner.lossy_tolerance = 0;
                } else {
                    self.lossless = Some(false);
                }
            }
            #[cfg(feature = "zenquant")]
            if backend == Some(QuantizerBackend::Zenquant)
                && max_colors.unwrap_or(self.inner.zenquant_max_colors) < 256
                && self.is_lossless() == Some(true)
            {
                let (winner, adjustment) = policy.resolve_conflict(
                    ResolutionAxis::Fidelity,
                    "max_colors",
                    "lossless GIF intent requires the full available palette",
                )?;
                adjustments.push(adjustment);
                if winner == ConflictResolution::UseStandard {
                    max_colors = Some(256);
                } else {
                    self.lossless = Some(false);
                }
            }
        }
        #[cfg(feature = "zenquant")]
        if let Some(colors) = max_colors {
            self.inner.zenquant_max_colors = colors;
        }
        // This check runs in every feature build, even when no dithering
        // backend can be selected.
        if let Some(strength) = custom.dithering() {
            if !strength.is_finite() || !(0.0..=1.0).contains(&strength) {
                return Err(invalid_custom("dithering must be finite and in 0.0..=1.0"));
            }
            if !uses_dithering(backend) {
                return Err(unsupported_custom(
                    "GIF quantizer does not support dithering",
                ));
            }
        }
        if custom.shared_palette.is_some() && backend.is_none() {
            return Err(unsupported_custom(
                "a shared GIF palette requires a quantizer",
            ));
        }
        #[cfg(any(
            feature = "zenquant",
            feature = "quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        ))]
        {
            if let Some(strength) = custom.dithering() {
                self.inner.dithering = strength;
            }
            if let Some(shared) = custom.shared_palette {
                self.inner.shared_palette = shared;
            }
        }
        Ok(())
    }

    pub(super) fn resolve_point(
        &self,
        image: &ImageCharacteristics,
    ) -> Result<OperatingPoint, EncodeParamsError> {
        let backend = self.backend()?;
        let cap = self.resolved_sample_cap(Some(image))?;
        let custom = self.resolved_custom(backend, cap);
        let fingerprint = self.fingerprint(image, &custom);
        let option = DECODE_OPTIONS[0];
        let mut point = OperatingPoint::new(option.tier())
            .with_resolved_fingerprint(fingerprint)
            .with_decode_cost(option.decode_cost().expect("GIF LZW has a cost score"))
            // Relative to balanced effort with the same native settings.
            // Sampling changes palette training, with no modeled rate direction.
            .with_relative_file_size(1.0)
            .with_resolved_custom(custom);
        if let Some(request) = self.decode_complexity {
            point = point.with_requested_decode_complexity(request);
        }
        if let Some(fidelity) = self.resolved_target_fidelity() {
            point = point.with_requested_fidelity(fidelity);
        }
        if let Some(fidelity) = self.effective_fidelity(backend) {
            point = point.with_effective_fidelity(fidelity);
            if let Some(target) = self.resolved_target_fidelity()
                && target != fidelity
            {
                point = point.with_adjustment(ResolutionAdjustment::Snapped {
                    axis: ResolutionAxis::Fidelity,
                    detail: if target.is_lossless() {
                        "native GIF settings enable lossy palette or frame optimization"
                    } else {
                        "GIF quantizer quality is an integer"
                    },
                });
            }
        }
        if let Some(request) = self.effort {
            point = point.with_requested_effort(request);
        }
        if let Some(cap) = cap {
            let effective = if matches!(self.effort, Some(Effort::CodecSpecific(_))) {
                Effort::CodecSpecific(cap)
            } else {
                Effort::Fixed(Effort::normalize_from_range(cap, SAMPLE_RANGE))
            };
            point = point
                .with_effective_effort(effective)
                .with_effective_native_effort(cap);
            if self.effort.is_some_and(|requested| requested != effective) {
                point = point.with_adjustment(ResolutionAdjustment::Snapped {
                    axis: ResolutionAxis::Effort,
                    detail: "effort resolved to an integer k-means sample cap",
                });
            }
        }
        Ok(point)
    }

    fn effective_fidelity(&self, backend: Option<QuantizerBackend>) -> Option<Fidelity> {
        if self.is_lossless() == Some(true)
            && (!self.inner.use_transparency || self.inner.lossy_tolerance == 0)
            && self.palette_can_be_lossless(backend)
        {
            return Some(Fidelity::Lossless);
        }
        #[cfg(any(
            feature = "zenquant",
            feature = "quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        ))]
        if backend.is_some() {
            return Some(Fidelity::codec_quality(f32::from(self.inner.quality)));
        }
        let _ = backend;
        None
    }

    fn palette_can_be_lossless(&self, backend: Option<QuantizerBackend>) -> bool {
        #[cfg(feature = "zenquant")]
        if backend == Some(QuantizerBackend::Zenquant) {
            return self.inner.zenquant_max_colors == 256;
        }
        let _ = backend;
        true
    }

    fn resolved_custom(
        &self,
        backend: Option<QuantizerBackend>,
        cap: Option<i32>,
    ) -> GifCustomParams {
        #[allow(unused_mut)]
        let mut custom = GifCustomParams {
            quantizer: backend,
            kmeans_sample_cap: cap,
            use_transparency: Some(self.inner.use_transparency),
            lossy_tolerance: Some(self.inner.lossy_tolerance),
            ..GifCustomParams::default()
        };
        #[cfg(feature = "zenquant")]
        if backend == Some(QuantizerBackend::Zenquant) {
            custom.max_colors = Some(self.inner.zenquant_max_colors);
        }
        #[cfg(any(
            feature = "zenquant",
            feature = "quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        ))]
        if backend.is_some() {
            custom.shared_palette = Some(self.inner.shared_palette);
            if uses_dithering(backend) {
                custom.dithering = Some(float_bits(self.inner.dithering));
            }
        }
        custom
    }

    fn fingerprint(&self, image: &ImageCharacteristics, custom: &GifCustomParams) -> u64 {
        let mut hash = DefaultHasher::new();
        (image.width(), image.height(), image.frame_count()).hash(&mut hash);
        match self.inner.repeat {
            Repeat::Once | Repeat::Count(0) => Some(0u16),
            Repeat::Count(n) => Some(n),
            Repeat::Infinite => None,
        }
        .hash(&mut hash);
        self.inner
            .global_palette
            .as_ref()
            .map(Vec::len)
            .hash(&mut hash);
        if let Some(palette) = &self.inner.global_palette {
            for color in palette {
                [color.r, color.g, color.b].hash(&mut hash);
            }
        }
        custom.use_transparency.hash(&mut hash);
        if self.inner.use_transparency && image.frame_count() > 1 {
            self.inner.lossy_tolerance.hash(&mut hash);
        }
        custom
            .quantizer
            .map(|backend| backend as u8)
            .hash(&mut hash);
        custom.kmeans_sample_cap.hash(&mut hash);
        custom.max_colors.hash(&mut hash);
        custom.shared_palette.hash(&mut hash);
        custom.dithering.hash(&mut hash);
        #[cfg(any(
            feature = "zenquant",
            feature = "quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        ))]
        {
            let quality = self.inner.quality;
            self.inner.allows_exact_gray().hash(&mut hash);
            match custom.quantizer {
                Some(QuantizerBackend::Zenquant) => {
                    (quality >= 40, quality >= 75).hash(&mut hash);
                }
                Some(QuantizerBackend::Imagequant) => quality.hash(&mut hash),
                Some(QuantizerBackend::ColorQuant) => {
                    (u16::from(100 - quality.clamp(1, 100)) * 29 / 99 + 1).hash(&mut hash);
                }
                _ => {}
            }
            if self.inner.shared_palette {
                self.inner.max_buffer_frames.hash(&mut hash);
                self.inner.max_buffer_bytes.hash(&mut hash);
                self.inner
                    .palette_error_threshold
                    .map(float_bits)
                    .hash(&mut hash);
            }
        }
        hash.finish()
    }
}

fn uses_dithering(backend: Option<QuantizerBackend>) -> bool {
    backend.is_some_and(|backend| backend != QuantizerBackend::ColorQuant)
}

pub(super) fn requested_effort(params: &EncodeParams) -> Option<Effort> {
    params
        .effort()
        .or_else(|| params.generic_effort().map(Effort::CodecSpecific))
}
