//! Unified GIF encoder configuration (`GifEncoderConfig`, aliased as `EncoderConfig`).

use alloc::string::String;
use alloc::vec::Vec;
use whereat::at;
use zencodec::ResourceLimits;
use zencodec::encode::{DecodeComplexity, Effort};

use crate::error::{GifError, Result};
use crate::limits::Limits;
use crate::quantize::QuantizerBackend;
use crate::types::{Metadata, Palette, PaletteRef, Repeat};

/// Compute default buffer frame count targeting ~2 megapixels of lookahead for shared palette building.
pub(crate) fn default_buffer_frames(width: u16, height: u16) -> usize {
    const TARGET_PIXELS: u64 = 2_000_000;
    const MIN_FRAMES: u64 = 4;
    const MAX_FRAMES: u64 = 32;

    let pixels_per_frame = u64::from(width) * u64::from(height);
    if pixels_per_frame == 0 {
        return MAX_FRAMES as usize;
    }
    (TARGET_PIXELS / pixels_per_frame).clamp(MIN_FRAMES, MAX_FRAMES) as usize
}

/// Unified GIF encoder configuration implementing [`zencodec::encode::EncoderConfig`] directly.
///
/// Also re-exported as `EncoderConfig`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct GifEncoderConfig {
    pub(crate) repeat: Repeat,
    pub(crate) global_palette: Option<Palette>,
    pub(crate) background_color_index: u8,
    pub(crate) pixel_aspect_ratio: u8,
    pub(crate) comments: Vec<String>,
    pub(crate) use_transparency: bool,
    pub(crate) quality: u8,
    pub(crate) dithering: f32,
    pub(crate) shared_palette: bool,
    pub(crate) max_buffer_frames: usize,
    pub(crate) max_buffer_bytes: usize,
    pub(crate) quantizer_backend: Option<QuantizerBackend>,
    pub(crate) quantizer_preference: Option<Vec<QuantizerBackend>>,
    pub(crate) palette_error_threshold: Option<f32>,
    pub(crate) lossy_tolerance: u8,
    pub(crate) limits: Limits,
    #[allow(dead_code)]
    pub(crate) zenquant_sample_cap: Option<usize>,
    #[allow(dead_code)]
    pub(crate) zenquant_max_colors: u16,
    // zencodec trait fields
    pub(crate) zencodec_limits: ResourceLimits,
    pub(crate) generic_quality: Option<f32>,
    pub(crate) generic_lossless: Option<bool>,
    pub(crate) effort: Option<Effort>,
    pub(crate) decode_complexity: Option<DecodeComplexity>,
}

/// Type alias for [`GifEncoderConfig`].
pub type EncoderConfig = GifEncoderConfig;

impl Default for GifEncoderConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl GifEncoderConfig {
    /// Create a new GIF encoder configuration with balanced defaults.
    #[must_use]
    pub fn new() -> Self {
        Self {
            repeat: Repeat::Infinite,
            global_palette: None,
            background_color_index: 0,
            pixel_aspect_ratio: 0,
            comments: Vec::new(),
            use_transparency: true,
            quality: 80,
            dithering: 0.5,
            shared_palette: true,
            max_buffer_frames: 0, // 0 = auto via default_buffer_frames(w, h)
            max_buffer_bytes: 64 * 1024 * 1024,
            quantizer_backend: None,
            quantizer_preference: None,
            palette_error_threshold: Some(5.0),
            lossy_tolerance: 0,
            limits: Limits::default(),
            zenquant_sample_cap: None,
            zenquant_max_colors: 256,
            zencodec_limits: ResourceLimits::default(),
            generic_quality: None,
            generic_lossless: None,
            effort: None,
            decode_complexity: None,
        }
    }

    /// Create a configuration initialized from decoded [`Metadata`], preserving
    /// repeat, global palette, background color index, pixel aspect ratio, and comments.
    #[must_use]
    pub fn from_metadata(metadata: &Metadata) -> Self {
        let mut cfg = Self::new()
            .for_round_trip()
            .with_shared_palette(false)
            .with_repeat(metadata.repeat())
            .with_pixel_aspect_ratio(metadata.pixel_aspect_ratio_raw())
            .with_comments(metadata.comments().to_vec());
        if let Some(pal) = metadata.global_palette() {
            cfg = cfg.with_global_palette(pal.to_owned());
            if let Some(bg) = metadata.background_color_index() {
                cfg = cfg.with_background_color_index(bg);
            }
        }
        cfg
    }

    /// Configure settings suited for round-trip re-encoding (no dithering, shared palette, lossless diffing).
    #[must_use]
    pub fn for_round_trip(mut self) -> Self {
        self.quality = 100;
        self.dithering = 0.0;
        self.shared_palette = true;
        self.palette_error_threshold = None;
        self.lossy_tolerance = 0;
        self
    }

    /// Start a one-shot [`super::EncodeRequest`] bound to this configuration.
    #[must_use]
    pub const fn encode_request(&self) -> super::EncodeRequest<'_> {
        super::EncodeRequest::new(self)
    }

    // === Builders ===

    /// Set animation repeat / loop behavior.
    #[must_use]
    pub const fn with_repeat(mut self, repeat: Repeat) -> Self {
        self.repeat = repeat;
        self
    }

    /// Set an explicit Global Color Table.
    #[must_use]
    pub fn with_global_palette(mut self, palette: Palette) -> Self {
        self.global_palette = Some(palette);
        self
    }

    /// Set the Logical Screen Descriptor background color index (validated when encoding).
    #[must_use]
    pub const fn with_background_color_index(mut self, index: u8) -> Self {
        self.background_color_index = index;
        self
    }

    /// Set the raw Logical Screen Descriptor pixel aspect ratio byte (`0` = square/unspecified).
    #[must_use]
    pub const fn with_pixel_aspect_ratio(mut self, raw: u8) -> Self {
        self.pixel_aspect_ratio = raw;
        self
    }

    /// Append a GIF89a Comment Extension payload.
    #[must_use]
    pub fn with_comment(mut self, comment: impl Into<String>) -> Self {
        self.comments.push(comment.into());
        self
    }

    /// Replace all GIF89a Comment Extension payloads.
    #[must_use]
    pub fn with_comments(mut self, comments: Vec<String>) -> Self {
        self.comments = comments;
        self
    }

    /// Enable or disable transparency optimization for unchanged pixels between frames.
    #[must_use]
    pub const fn with_transparency(mut self, enabled: bool) -> Self {
        self.use_transparency = enabled;
        self
    }

    /// Set quantizer quality (`1..=100`).
    #[must_use]
    pub fn with_quality(mut self, quality: u8) -> Self {
        self.quality = quality.clamp(1, 100);
        self
    }

    /// Set dithering strength (`0.0..=1.0`).
    #[must_use]
    pub fn with_dithering(mut self, dithering: f32) -> Self {
        self.dithering = dithering.clamp(0.0, 1.0);
        self
    }

    /// Enable or disable shared global palette building across buffered frames.
    #[must_use]
    pub const fn with_shared_palette(mut self, shared: bool) -> Self {
        self.shared_palette = shared;
        self
    }

    /// Set the maximum number of frames buffered for shared palette construction (`0` = auto).
    #[must_use]
    pub const fn with_max_buffer_frames(mut self, frames: usize) -> Self {
        self.max_buffer_frames = frames;
        self
    }

    /// Set the maximum byte budget buffered for shared palette construction.
    #[must_use]
    pub const fn with_max_buffer_bytes(mut self, bytes: usize) -> Self {
        self.max_buffer_bytes = bytes;
        self
    }

    /// Require a specific quantizer backend (errors loudly if not compiled in).
    #[must_use]
    pub const fn with_quantizer(mut self, backend: QuantizerBackend) -> Self {
        self.quantizer_backend = Some(backend);
        self
    }

    /// Provide a fallback preference list of quantizer backends (first compiled-in wins; errors if none available).
    #[must_use]
    pub fn with_quantizer_preference(mut self, series: impl Into<Vec<QuantizerBackend>>) -> Self {
        self.quantizer_preference = Some(series.into());
        self
    }

    /// Set the per-frame RMSE error threshold (0–255 RGB scale) for hybrid local-palette fallback.
    #[must_use]
    pub const fn with_palette_error_threshold(mut self, threshold: Option<f32>) -> Self {
        self.palette_error_threshold = threshold;
        self
    }

    /// Set lossy frame-differencing per-channel tolerance (`0` = lossless).
    #[must_use]
    pub const fn with_lossy_tolerance(mut self, tolerance: u8) -> Self {
        self.lossy_tolerance = tolerance;
        self
    }

    /// Set resource limits enforced during encoding.
    #[must_use]
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    // === Getters ===

    /// Configured repeat / loop behavior.
    #[inline]
    #[must_use]
    pub const fn repeat(&self) -> Repeat {
        self.repeat
    }

    /// Configured global palette, if any.
    #[inline]
    #[must_use]
    pub fn global_palette(&self) -> Option<PaletteRef<'_>> {
        self.global_palette.as_ref().map(Palette::as_ref)
    }

    /// Configured background color index.
    #[inline]
    #[must_use]
    pub const fn background_color_index(&self) -> u8 {
        self.background_color_index
    }

    /// Configured raw pixel aspect ratio byte.
    #[inline]
    #[must_use]
    pub const fn pixel_aspect_ratio(&self) -> u8 {
        self.pixel_aspect_ratio
    }

    /// Configured Comment Extension payloads.
    #[inline]
    #[must_use]
    pub fn comments(&self) -> &[String] {
        &self.comments
    }

    /// Whether transparency optimization is enabled.
    #[inline]
    #[must_use]
    pub const fn use_transparency(&self) -> bool {
        self.use_transparency
    }

    /// Configured quality (`1..=100`).
    #[inline]
    #[must_use]
    pub const fn quality(&self) -> u8 {
        self.quality
    }

    /// Configured dithering (`0.0..=1.0`).
    #[inline]
    #[must_use]
    pub const fn dithering(&self) -> f32 {
        self.dithering
    }

    /// Whether shared palette mode is enabled.
    #[inline]
    #[must_use]
    pub const fn shared_palette(&self) -> bool {
        self.shared_palette
    }

    /// Configured maximum buffered frames (`0` = auto).
    #[inline]
    #[must_use]
    pub const fn max_buffer_frames(&self) -> usize {
        self.max_buffer_frames
    }

    /// Configured maximum buffered bytes.
    #[inline]
    #[must_use]
    pub const fn max_buffer_bytes(&self) -> usize {
        self.max_buffer_bytes
    }

    /// Explicitly required quantizer backend, if any.
    #[inline]
    #[must_use]
    pub const fn quantizer(&self) -> Option<QuantizerBackend> {
        self.quantizer_backend
    }

    /// Configured quantizer preference series, if any.
    #[inline]
    #[must_use]
    pub fn quantizer_preference(&self) -> Option<&[QuantizerBackend]> {
        self.quantizer_preference.as_deref()
    }

    /// Configured hybrid palette RMSE threshold, if any.
    #[inline]
    #[must_use]
    pub const fn palette_error_threshold(&self) -> Option<f32> {
        self.palette_error_threshold
    }

    /// Configured lossy frame-differencing tolerance.
    #[inline]
    #[must_use]
    pub const fn lossy_tolerance(&self) -> u8 {
        self.lossy_tolerance
    }

    /// Configured limits.
    #[inline]
    #[must_use]
    pub const fn limits(&self) -> &Limits {
        &self.limits
    }

    // === Internal helpers ===

    pub(crate) fn resolved_buffer_frames(&self, width: u16, height: u16) -> usize {
        if self.max_buffer_frames == 0 {
            default_buffer_frames(width, height)
        } else {
            self.max_buffer_frames
        }
    }

    #[allow(dead_code)]
    pub(crate) fn allows_exact_gray(&self) -> bool {
        self.quality >= 100 && self.zenquant_max_colors == 256
    }

    /// Resolve which compiled quantizer backend to instantiate, or `None` if no quantizer feature is compiled.
    pub(crate) fn resolve_quantizer_backend(&self) -> Result<Option<QuantizerBackend>> {
        if let Some(required) = self.quantizer_backend {
            if required.is_available() {
                return Ok(Some(required));
            }
            return Err(at!(GifError::QuantizationFailed {
                message: "requested quantizer backend is not compiled into this build",
            }));
        }
        if let Some(series) = &self.quantizer_preference {
            if let Some(found) = QuantizerBackend::first_available(series) {
                return Ok(Some(found));
            }
            return Err(at!(GifError::QuantizationFailed {
                message: "no backend in quantizer_preference is compiled into this build",
            }));
        }
        let default = QuantizerBackend::default();
        if default.is_available() {
            Ok(Some(default))
        } else {
            Ok(None)
        }
    }
}
