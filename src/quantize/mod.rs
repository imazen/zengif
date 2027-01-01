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

/// Copy and convert a U8 [`PixelView`] (`RGB8`, `RGBA8`, `BGRA8`, `RGBX8`,
/// `BGRX8`, or `GRAY8`) into tightly packed `RGBA8` bytes via `garb` SIMD,
/// polling `stop` between 64-row strips.
pub(crate) fn copy_u8_view_to_rgba_bytes(
    view: &PixelView<'_>,
    dst: &mut [u8],
    stop: &dyn enough::Stop,
) -> Result<()> {
    use zenpixels::{ChannelOrder, SampleType};

    let desc = view.format();
    if desc.layout().sample() != SampleType::U8 {
        return Err(at!(GifError::UnsupportedOperation(
            zencodec::UnsupportedOperation::PixelFormat,
        )));
    }
    let order = desc.layout().order();
    if !matches!(
        order,
        ChannelOrder::Rgb
            | ChannelOrder::Rgba
            | ChannelOrder::Bgra
            | ChannelOrder::Rgbx
            | ChannelOrder::Bgrx
            | ChannelOrder::Gray
    ) {
        return Err(at!(GifError::UnsupportedOperation(
            zencodec::UnsupportedOperation::PixelFormat,
        )));
    }

    let w = usize::try_from(view.width()).unwrap_or(0);
    let h = usize::try_from(view.height()).unwrap_or(0);
    if w == 0 || h == 0 {
        return Ok(());
    }
    let dst_stride = w.checked_mul(4).ok_or_else(|| {
        at!(GifError::AllocationFailed {
            requested: u64::MAX
        })
    })?;
    let expected = dst_stride.checked_mul(h).ok_or_else(|| {
        at!(GifError::AllocationFailed {
            requested: u64::MAX
        })
    })?;
    if dst.len() < expected {
        return Err(at!(GifError::InvalidEncoderState {
            message: "destination RGBA buffer shorter than image dimensions",
        }));
    }
    let dst = &mut dst[..expected];
    let map_size_err = |_: garb::SizeError| {
        at!(GifError::InvalidEncoderState {
            message: "pixel layout conversion buffer size mismatch",
        })
    };

    const STRIP_ROWS: usize = 64;
    if let Some((src, src_stride)) = view.as_strided() {
        let mut y0 = 0usize;
        while y0 < h {
            stop.check()
                .map_err(|reason| at!(GifError::Cancelled(reason)))?;
            let rows = (h - y0).min(STRIP_ROWS);
            let src_strip = &src[y0 * src_stride..];
            let dst_strip = &mut dst[y0 * dst_stride..(y0 + rows) * dst_stride];
            match order {
                ChannelOrder::Rgb => garb::bytes::rgb_to_rgba_strided(
                    src_strip, dst_strip, w, rows, src_stride, dst_stride,
                )
                .map_err(map_size_err)?,
                ChannelOrder::Gray => garb::bytes::gray_to_rgba_strided(
                    src_strip, dst_strip, w, rows, src_stride, dst_stride,
                )
                .map_err(map_size_err)?,
                ChannelOrder::Bgra => garb::bytes::bgra_to_rgba_strided(
                    src_strip, dst_strip, w, rows, src_stride, dst_stride,
                )
                .map_err(map_size_err)?,
                ChannelOrder::Bgrx => {
                    garb::bytes::bgra_to_rgba_strided(
                        src_strip, dst_strip, w, rows, src_stride, dst_stride,
                    )
                    .map_err(map_size_err)?;
                    garb::bytes::fill_alpha_rgba(dst_strip).map_err(map_size_err)?;
                }
                ChannelOrder::Rgba | ChannelOrder::Rgbx => {
                    if src_stride == dst_stride {
                        dst_strip.copy_from_slice(&src_strip[..rows * dst_stride]);
                    } else {
                        for r in 0..rows {
                            let sr = &src_strip[r * src_stride..r * src_stride + dst_stride];
                            let dr = &mut dst_strip[r * dst_stride..(r + 1) * dst_stride];
                            dr.copy_from_slice(sr);
                        }
                    }
                    if order == ChannelOrder::Rgbx {
                        garb::bytes::fill_alpha_rgba(dst_strip).map_err(map_size_err)?;
                    }
                }
                _ => unreachable!(),
            }
            y0 += rows;
        }
    } else {
        let src_row_bytes = w * desc.layout().bytes_per_pixel();
        for y in 0..h {
            if y.is_multiple_of(STRIP_ROWS) {
                stop.check()
                    .map_err(|reason| at!(GifError::Cancelled(reason)))?;
            }
            let sr = &view.row(y as u32)[..src_row_bytes];
            let dr = &mut dst[y * dst_stride..(y + 1) * dst_stride];
            match order {
                ChannelOrder::Rgb => garb::bytes::rgb_to_rgba(sr, dr).map_err(map_size_err)?,
                ChannelOrder::Gray => garb::bytes::gray_to_rgba(sr, dr).map_err(map_size_err)?,
                ChannelOrder::Bgra => garb::bytes::bgra_to_rgba(sr, dr).map_err(map_size_err)?,
                ChannelOrder::Bgrx => {
                    garb::bytes::bgra_to_rgba(sr, dr).map_err(map_size_err)?;
                    garb::bytes::fill_alpha_rgba(dr).map_err(map_size_err)?;
                }
                ChannelOrder::Rgba => dr.copy_from_slice(sr),
                ChannelOrder::Rgbx => {
                    dr.copy_from_slice(sr);
                    garb::bytes::fill_alpha_rgba(dr).map_err(map_size_err)?;
                }
                _ => unreachable!(),
            }
        }
    }
    Ok(())
}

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
    let fmt = view.format();
    if *fmt == PixelFormat::RGBA8_SRGB
        && let Ok(slice) = view.as_contiguous_transmute::<Rgba>()
    {
        return Ok(Cow::Borrowed(slice));
    }
    if *fmt != PixelFormat::RGBA8_SRGB
        && *fmt != PixelFormat::RGB8_SRGB
        && *fmt != PixelFormat::BGRA8_SRGB
        && *fmt != PixelFormat::RGBX8_SRGB
        && *fmt != PixelFormat::BGRX8_SRGB
        && *fmt != PixelFormat::GRAY8_SRGB
    {
        return Err(at!(GifError::UnsupportedOperation(
            zencodec::UnsupportedOperation::PixelFormat,
        )));
    }
    let mut out = bytemuck::allocation::try_zeroed_vec::<Rgba>(total).map_err(|()| {
        at!(GifError::AllocationFailed {
            requested: (total as u64).saturating_mul(4),
        })
    })?;
    copy_u8_view_to_rgba_bytes(view, bytemuck::cast_slice_mut(&mut out), pulse)?;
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

    #[test]
    fn view_to_rgba_strided_dirty_padding_and_multi_strip() {
        use how_far::NoPulse;

        for &(w, h) in &[(1u32, 1u32), (3, 2), (17, 5), (33, 70)] {
            let wu = w as usize;
            let hu = h as usize;
            let stride1 = wu + 5;
            let stride3 = wu * 3 + 7;
            let stride4 = (wu + 3) * 4 + 3;

            let mut expected_rgb_opaque = Vec::with_capacity(wu * hu);
            let mut expected_rgba = Vec::with_capacity(wu * hu);
            let mut expected_gray = Vec::with_capacity(wu * hu);

            let mut rgb = vec![0xA1u8; stride3 * hu];
            let mut rgba = vec![0xB2u8; stride4 * hu];
            let mut rgbx = vec![0xC3u8; stride4 * hu];
            let mut bgra = vec![0xD4u8; stride4 * hu];
            let mut bgrx = vec![0xE5u8; stride4 * hu];
            let mut gray = vec![0xF6u8; stride1 * hu];

            for y in 0..hu {
                for x in 0..wu {
                    let r = ((x * 19 + y * 13 + 7) & 0xFF) as u8;
                    let g = ((x * 11 + y * 29 + 5) & 0xFF) as u8;
                    let b = ((x * 37 + y * 7 + 3) & 0xFF) as u8;
                    let a = ((x * 23 + y * 17 + 1) & 0xFF) as u8;
                    let dirty_x = ((x ^ y).wrapping_mul(43) & 0xFE) as u8;

                    expected_rgb_opaque.push(Rgba::rgb(r, g, b));
                    expected_rgba.push(Rgba::new(r, g, b, a));
                    expected_gray.push(Rgba::rgb(r, r, r));

                    let o3 = y * stride3 + x * 3;
                    rgb[o3..o3 + 3].copy_from_slice(&[r, g, b]);

                    let o4 = y * stride4 + x * 4;
                    rgba[o4..o4 + 4].copy_from_slice(&[r, g, b, a]);
                    rgbx[o4..o4 + 4].copy_from_slice(&[r, g, b, dirty_x]);
                    bgra[o4..o4 + 4].copy_from_slice(&[b, g, r, a]);
                    bgrx[o4..o4 + 4].copy_from_slice(&[b, g, r, dirty_x ^ 0x5A]);

                    gray[y * stride1 + x] = r;
                }
            }

            let check = |buf: &[u8], stride: usize, fmt: PixelFormat, expected: &[Rgba]| {
                let view = PixelView::new(buf, w, h, stride, fmt).unwrap();
                let got = view_to_rgba(&view, &NoPulse).unwrap();
                assert_eq!(&*got, expected, "view_to_rgba mismatch ({w}x{h})");
            };

            check(&rgb, stride3, PixelFormat::RGB8_SRGB, &expected_rgb_opaque);
            check(
                &rgbx,
                stride4,
                PixelFormat::RGBX8_SRGB,
                &expected_rgb_opaque,
            );
            check(
                &bgrx,
                stride4,
                PixelFormat::BGRX8_SRGB,
                &expected_rgb_opaque,
            );
            check(&rgba, stride4, PixelFormat::RGBA8_SRGB, &expected_rgba);
            check(&bgra, stride4, PixelFormat::BGRA8_SRGB, &expected_rgba);
            check(&gray, stride1, PixelFormat::GRAY8_SRGB, &expected_gray);

            // Also verify GifEncoder::encode matches byte-for-byte on strided 4bpp layouts.
            #[cfg(feature = "zenquant")]
            if w <= 17 {
                use zencodec::encode::{EncodeJob as _, Encoder as _, EncoderConfig as _};
                let encode_one = |buf: &[u8], stride: usize, fmt: PixelFormat| {
                    let view = PixelView::new(buf, w, h, stride, fmt).unwrap();
                    crate::GifEncoderConfig::new()
                        .job()
                        .encoder()
                        .unwrap()
                        .encode(view)
                        .unwrap()
                        .into_vec()
                };
                let out_rgb = encode_one(&rgb, stride3, PixelFormat::RGB8_SRGB);
                assert_eq!(encode_one(&rgbx, stride4, PixelFormat::RGBX8_SRGB), out_rgb);
                assert_eq!(encode_one(&bgrx, stride4, PixelFormat::BGRX8_SRGB), out_rgb);
                let out_rgba = encode_one(&rgba, stride4, PixelFormat::RGBA8_SRGB);
                assert_eq!(
                    encode_one(&bgra, stride4, PixelFormat::BGRA8_SRGB),
                    out_rgba
                );
            }
        }
    }
}
