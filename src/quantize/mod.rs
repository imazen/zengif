//! Stateless `Send + Sync` color quantization abstractions aligned with `zenpng::Quantizer`.

use alloc::borrow::Cow;
#[cfg(not(feature = "std"))]
use alloc::{boxed::Box, vec::Vec};

use crate::error::{GifError, Result};
use crate::types::{Palette, PaletteRef, Rgba};
use how_far::Pulse;
use whereat::at;
use zenpixels::{PixelFormat, PixelView};

#[cfg(any(
    feature = "zenquant",
    feature = "__quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
pub(crate) mod grayscale;

#[cfg(feature = "color_quant")]
mod color_quant_impl;
#[cfg(feature = "imagequant")]
mod imagequant_impl;
#[cfg(feature = "__quantette")]
mod quantette_impl;
#[cfg(feature = "quantizr")]
mod quantizr_impl;
#[cfg(feature = "zenquant")]
mod zenquant_impl;

#[cfg(feature = "color_quant")]
pub use color_quant_impl::ColorQuantQuantizer;
#[cfg(feature = "imagequant")]
pub use imagequant_impl::ImagequantQuantizer;
#[cfg(feature = "__quantette")]
#[doc(hidden)]
pub use quantette_impl::QuantetteQuantizer;
#[cfg(feature = "quantizr")]
pub use quantizr_impl::QuantizrQuantizer;
#[cfg(feature = "zenquant")]
pub use zenquant_impl::ZenquantQuantizer;

#[cfg(feature = "color_quant")]
pub(crate) use color_quant_impl::color_quant_sample_factor;
#[cfg(feature = "zenquant")]
pub(crate) use zenquant_impl::zenquant_quality;

pub(crate) const ZENQUANT_DEFAULT_SAMPLE_CAP: usize = 131_072;

/// Borrow or pack a [`PixelView`] into contiguous `RGBA8` [`Rgba`] pixels.
pub(crate) fn view_to_rgba<'a>(view: &PixelView<'a>, pulse: &dyn Pulse) -> Result<Cow<'a, [Rgba]>> {
    pulse
        .check()
        .map_err(|reason| at!(GifError::Cancelled(reason)))?;
    let width = usize::try_from(view.width()).unwrap_or(0);
    let height = usize::try_from(view.height()).unwrap_or(0);
    let total = width.checked_mul(height).ok_or_else(|| {
        at!(GifError::AllocationFailed {
            requested: u64::MAX
        })
    })?;
    if *view.format() == PixelFormat::RGBA8_SRGB
        && let Ok(slice) = view.as_contiguous_transmute::<Rgba>()
    {
        return Ok(Cow::Borrowed(slice));
    }
    let mut out = Vec::new();
    out.try_reserve_exact(total).map_err(|_| {
        at!(GifError::AllocationFailed {
            requested: (total as u64).saturating_mul(4),
        })
    })?;
    let fmt = view.format();
    if *fmt == PixelFormat::RGBA8_SRGB {
        for (y, row) in view.rows().enumerate() {
            if y.is_multiple_of(64) {
                pulse
                    .check()
                    .map_err(|reason| at!(GifError::Cancelled(reason)))?;
            }
            for px in row.as_chunks::<4>().0 {
                out.push(Rgba::new(px[0], px[1], px[2], px[3]));
            }
        }
    } else if *fmt == PixelFormat::RGB8_SRGB {
        for (y, row) in view.rows().enumerate() {
            if y.is_multiple_of(64) {
                pulse
                    .check()
                    .map_err(|reason| at!(GifError::Cancelled(reason)))?;
            }
            for px in row.as_chunks::<3>().0 {
                out.push(Rgba::rgb(px[0], px[1], px[2]));
            }
        }
    } else if *fmt == PixelFormat::BGRA8_SRGB {
        for (y, row) in view.rows().enumerate() {
            if y.is_multiple_of(64) {
                pulse
                    .check()
                    .map_err(|reason| at!(GifError::Cancelled(reason)))?;
            }
            for px in row.as_chunks::<4>().0 {
                out.push(Rgba::new(px[2], px[1], px[0], px[3]));
            }
        }
    } else if *fmt == PixelFormat::RGBX8_SRGB {
        for (y, row) in view.rows().enumerate() {
            if y.is_multiple_of(64) {
                pulse
                    .check()
                    .map_err(|reason| at!(GifError::Cancelled(reason)))?;
            }
            for px in row.as_chunks::<4>().0 {
                out.push(Rgba::rgb(px[0], px[1], px[2]));
            }
        }
    } else if *fmt == PixelFormat::BGRX8_SRGB {
        for (y, row) in view.rows().enumerate() {
            if y.is_multiple_of(64) {
                pulse
                    .check()
                    .map_err(|reason| at!(GifError::Cancelled(reason)))?;
            }
            for px in row.as_chunks::<4>().0 {
                out.push(Rgba::rgb(px[2], px[1], px[0]));
            }
        }
    } else if *fmt == PixelFormat::GRAY8_SRGB {
        for (y, row) in view.rows().enumerate() {
            if y.is_multiple_of(64) {
                pulse
                    .check()
                    .map_err(|reason| at!(GifError::Cancelled(reason)))?;
            }
            for &g in row {
                out.push(Rgba::rgb(g, g, g));
            }
        }
    } else {
        return Err(at!(GifError::UnsupportedOperation(
            zencodec::UnsupportedOperation::PixelFormat,
        )));
    }
    Ok(Cow::Owned(out))
}

/// Result of quantizing a single GIF frame.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct QuantizedFrame {
    pub(crate) palette: Palette,
    pub(crate) indices: Vec<u8>,
    pub(crate) transparent_index: Option<u8>,
}

impl QuantizedFrame {
    /// Construct a validated quantized frame.
    pub fn new(palette: Palette, indices: Vec<u8>, transparent_index: Option<u8>) -> Result<Self> {
        if let Some(ti) = transparent_index
            && usize::from(ti) >= palette.len()
        {
            return Err(at!(GifError::PaletteIndexOutOfBounds {
                index: ti,
                palette_len: palette.len(),
            }));
        }
        Ok(Self {
            palette,
            indices,
            transparent_index,
        })
    }

    /// Quantized RGB palette (`1..=256` entries).
    #[inline]
    #[must_use]
    pub fn palette(&self) -> PaletteRef<'_> {
        self.palette.as_ref()
    }

    /// Row-major palette indices.
    #[inline]
    #[must_use]
    pub fn indices(&self) -> &[u8] {
        &self.indices
    }

    /// Optional transparent index into `palette`.
    #[inline]
    #[must_use]
    pub const fn transparent_index(&self) -> Option<u8> {
        self.transparent_index
    }

    /// Consume and return the owned palette.
    #[inline]
    #[must_use]
    pub fn into_palette(self) -> Palette {
        self.palette
    }
}

/// Configuration for color quantization.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct QuantizeConfig {
    pub(crate) quality: u8,
    pub(crate) dithering: f32,
    pub(crate) use_background: bool,
    pub(crate) max_palette_frames: Option<usize>,
    #[allow(dead_code)]
    pub(crate) lossy_tolerance: u8,
    #[allow(dead_code)]
    pub(crate) force_transparent: bool,
}

impl Default for QuantizeConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl QuantizeConfig {
    /// Create a default quantization configuration (`quality = 80`, `dithering = 0.5`).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            quality: 80,
            dithering: 0.5,
            use_background: true,
            max_palette_frames: None,
            lossy_tolerance: 0,
            force_transparent: false,
        }
    }

    /// Configuration optimized for round-trip encoding (`quality = 100`, `dithering = 0.0`).
    #[must_use]
    pub const fn for_round_trip() -> Self {
        Self {
            quality: 100,
            dithering: 0.0,
            use_background: true,
            max_palette_frames: None,
            lossy_tolerance: 0,
            force_transparent: false,
        }
    }

    /// Set quality level (`1..=100`).
    #[must_use]
    pub const fn with_quality(mut self, quality: u8) -> Self {
        self.quality = quality;
        self
    }

    /// Set dithering strength (`0.0..=1.0`).
    #[must_use]
    pub fn with_dithering(mut self, dithering: f32) -> Self {
        self.dithering = dithering.clamp(0.0, 1.0);
        self
    }

    /// Enable or disable background-aware transparency optimization.
    #[must_use]
    pub const fn with_background(mut self, use_background: bool) -> Self {
        self.use_background = use_background;
        self
    }

    /// Set maximum frames to sample uniformly when building a shared palette.
    #[must_use]
    pub const fn with_max_palette_frames(mut self, max: Option<usize>) -> Self {
        self.max_palette_frames = max;
        self
    }

    /// Quality level (`1..=100`).
    #[inline]
    #[must_use]
    pub const fn quality(&self) -> u8 {
        self.quality
    }

    /// Dithering strength (`0.0..=1.0`).
    #[inline]
    #[must_use]
    pub const fn dithering(&self) -> f32 {
        self.dithering
    }

    /// Whether background-aware transparency is enabled.
    #[inline]
    #[must_use]
    pub const fn use_background(&self) -> bool {
        self.use_background
    }

    /// Maximum sampled frames for shared palette construction.
    #[inline]
    #[must_use]
    pub const fn max_palette_frames(&self) -> Option<usize> {
        self.max_palette_frames
    }
}

/// Per-animation stateful remapper created by [`Quantizer::build_shared_palette`].
///
/// Isolates mutable temporal-lock / cached-VP-tree state to one encode session so
/// [`Quantizer`] itself stays stateless and `Send + Sync`.
pub trait SharedPaletteRemapper: Send {
    /// Shared RGB palette built for this animation session.
    fn palette(&self) -> PaletteRef<'_>;

    /// Reserved transparent palette index, if any.
    fn transparent_index(&self) -> Option<u8>;

    /// Remap a frame onto the shared palette.
    fn remap(
        &mut self,
        view: PixelView<'_>,
        background: Option<PixelView<'_>>,
        config: &QuantizeConfig,
        pulse: Option<&dyn Pulse>,
    ) -> Result<QuantizedFrame>;

    /// Reset any temporal history (e.g. after a local-palette outlier frame).
    fn reset_temporal(&mut self) {}
}

/// Stateless, thread-safe color quantizer trait (aligned with `zenpng::Quantizer`).
pub trait Quantizer: Send + Sync {
    /// Human-readable backend name.
    fn name(&self) -> &str;

    /// Quantize a single frame into a palette + index buffer.
    fn quantize(
        &self,
        view: PixelView<'_>,
        config: &QuantizeConfig,
        pulse: Option<&dyn Pulse>,
    ) -> Result<QuantizedFrame>;

    /// Quantize a frame with an optional previous-canvas background for transparency optimization.
    fn quantize_with_background(
        &self,
        view: PixelView<'_>,
        background: Option<PixelView<'_>>,
        config: &QuantizeConfig,
        pulse: Option<&dyn Pulse>,
    ) -> Result<QuantizedFrame> {
        let _ = background;
        self.quantize(view, config, pulse)
    }

    /// Build a shared palette from sampled animation frames and return a stateful remapper.
    fn build_shared_palette(
        &self,
        frames: &[PixelView<'_>],
        config: &QuantizeConfig,
        pulse: Option<&dyn Pulse>,
    ) -> Result<Box<dyn SharedPaletteRemapper>> {
        let _ = (frames, config, pulse);
        Err(at!(GifError::QuantizationFailed {
            message: "shared palettes not supported by this quantizer",
        }))
    }
}

/// Available quantizer backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum QuantizerBackend {
    /// zenquant (best perceptual quality, AGPL-3.0-or-later).
    Zenquant = 0,
    /// imagequant (best compression, GPL-3.0-or-later).
    Imagequant = 1,
    /// quantizr (fast, MIT).
    Quantizr = 2,
    /// color_quant (NeuQuant, MIT).
    ColorQuant = 3,
    /// quantette (internal/experimental `__quantette` feature).
    #[cfg(feature = "__quantette")]
    #[doc(hidden)]
    Quantette = 4,
}

impl Default for QuantizerBackend {
    #[allow(unreachable_code, clippy::needless_return)]
    fn default() -> Self {
        #[cfg(feature = "zenquant")]
        {
            return Self::Zenquant;
        }
        #[cfg(feature = "imagequant")]
        {
            return Self::Imagequant;
        }
        #[cfg(feature = "quantizr")]
        {
            return Self::Quantizr;
        }
        #[cfg(feature = "color_quant")]
        {
            return Self::ColorQuant;
        }
        #[cfg(feature = "__quantette")]
        {
            return Self::Quantette;
        }
        Self::Zenquant
    }
}

impl QuantizerBackend {
    /// Create a boxed quantizer for this backend, or `None` if its feature is not enabled.
    #[must_use]
    pub fn create_quantizer(&self) -> Option<Box<dyn Quantizer>> {
        match self {
            #[cfg(feature = "zenquant")]
            QuantizerBackend::Zenquant => Some(Box::new(ZenquantQuantizer::new())),
            #[cfg(not(feature = "zenquant"))]
            QuantizerBackend::Zenquant => None,

            #[cfg(feature = "__quantette")]
            QuantizerBackend::Quantette => Some(Box::new(QuantetteQuantizer::new())),

            #[cfg(feature = "imagequant")]
            QuantizerBackend::Imagequant => Some(Box::new(ImagequantQuantizer::new())),
            #[cfg(not(feature = "imagequant"))]
            QuantizerBackend::Imagequant => None,

            #[cfg(feature = "quantizr")]
            QuantizerBackend::Quantizr => Some(Box::new(QuantizrQuantizer::new())),
            #[cfg(not(feature = "quantizr"))]
            QuantizerBackend::Quantizr => None,

            #[cfg(feature = "color_quant")]
            QuantizerBackend::ColorQuant => Some(Box::new(ColorQuantQuantizer::new())),
            #[cfg(not(feature = "color_quant"))]
            QuantizerBackend::ColorQuant => None,
        }
    }

    /// Check whether this backend's Cargo feature is compiled in.
    #[must_use]
    pub fn is_available(&self) -> bool {
        match self {
            QuantizerBackend::Zenquant => cfg!(feature = "zenquant"),
            #[cfg(feature = "__quantette")]
            QuantizerBackend::Quantette => true,
            QuantizerBackend::Imagequant => cfg!(feature = "imagequant"),
            QuantizerBackend::Quantizr => cfg!(feature = "quantizr"),
            QuantizerBackend::ColorQuant => cfg!(feature = "color_quant"),
        }
    }

    /// First backend in `series` compiled into this build.
    #[must_use]
    pub fn first_available(series: &[QuantizerBackend]) -> Option<QuantizerBackend> {
        series.iter().copied().find(QuantizerBackend::is_available)
    }
}

/// Uniformly sample up to `max_samples` frame indices (always including first and last).
#[cfg(any(
    feature = "zenquant",
    feature = "__quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
pub(crate) fn compute_sample_indices(
    total_frames: usize,
    max_samples: Option<usize>,
) -> Vec<usize> {
    let max = match max_samples {
        None => return (0..total_frames).collect(),
        Some(m) if m >= total_frames => return (0..total_frames).collect(),
        Some(0) => return vec![],
        Some(m) => m,
    };
    if max == 1 {
        return vec![0];
    }
    let mut indices = Vec::with_capacity(max);
    for i in 0..max {
        indices.push(i * (total_frames - 1) / (max - 1));
    }
    indices.dedup();
    indices
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use super::*;

    #[cfg(any(
        feature = "zenquant",
        feature = "__quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[test]
    fn compute_sample_indices_works() {
        assert_eq!(
            compute_sample_indices(10, None),
            (0..10).collect::<Vec<_>>()
        );
        assert_eq!(compute_sample_indices(5, Some(10)), vec![0, 1, 2, 3, 4]);
        let s = compute_sample_indices(10, Some(3));
        assert_eq!(s.len(), 3);
        assert_eq!((s[0], s[2]), (0, 9));
        assert_eq!(compute_sample_indices(10, Some(0)), Vec::<usize>::new());
        assert_eq!(compute_sample_indices(10, Some(1)), vec![0]);
    }
}
