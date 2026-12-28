//! Core types for GIF processing.

#[cfg(not(feature = "std"))]
use alloc::{string::String, vec::Vec};

use crate::error::{GifError, Result};
use crate::gif;

use bytemuck::{Pod, Zeroable};
use core::fmt;
use whereat::at;
use zenpixels::{PixelBuf, PixelFormat, PixelView};

/// GIF binary alpha threshold: pixels with `alpha < 128` are treated as transparent.
///
/// Used uniformly across grayscale fast-path, palette remapping, and quantizer backends.
#[inline]
pub(crate) const fn is_gif_transparent(alpha: u8) -> bool {
    alpha < 128
}

/// RGBA pixel (4 bytes).
///
/// Derives `Pod` and `Zeroable` for safe transmutes to/from byte slices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Pod, Zeroable)]
#[repr(C)]
pub struct Rgba {
    /// Red component.
    pub r: u8,
    /// Green component.
    pub g: u8,
    /// Blue component.
    pub b: u8,
    /// Alpha component (255 = opaque, 0 = transparent).
    pub a: u8,
}

impl Rgba {
    /// Fully transparent pixel.
    pub const TRANSPARENT: Self = Self {
        r: 0,
        g: 0,
        b: 0,
        a: 0,
    };

    /// Fully opaque black pixel.
    pub const BLACK: Self = Self {
        r: 0,
        g: 0,
        b: 0,
        a: 255,
    };

    /// Fully opaque white pixel.
    pub const WHITE: Self = Self {
        r: 255,
        g: 255,
        b: 255,
        a: 255,
    };

    /// Create a new RGBA pixel.
    #[inline]
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Create an opaque RGB pixel.
    #[inline]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    /// Check if pixel is fully transparent.
    #[inline]
    pub const fn is_transparent(self) -> bool {
        self.a == 0
    }

    /// Check if pixel is fully opaque.
    #[inline]
    pub const fn is_opaque(self) -> bool {
        self.a == 255
    }

    /// Convert from byte array.
    #[inline]
    pub const fn from_bytes(bytes: [u8; 4]) -> Self {
        Self {
            r: bytes[0],
            g: bytes[1],
            b: bytes[2],
            a: bytes[3],
        }
    }

    /// Convert to byte array.
    #[inline]
    pub const fn to_bytes(self) -> [u8; 4] {
        [self.r, self.g, self.b, self.a]
    }
}

#[cfg(feature = "rgb-interop")]
impl From<rgb::RGBA8> for Rgba {
    #[inline]
    fn from(c: rgb::RGBA8) -> Self {
        Self {
            r: c.r,
            g: c.g,
            b: c.b,
            a: c.a,
        }
    }
}

#[cfg(feature = "rgb-interop")]
impl From<Rgba> for rgb::RGBA8 {
    #[inline]
    fn from(c: Rgba) -> Self {
        rgb::RGBA8 {
            r: c.r,
            g: c.g,
            b: c.b,
            a: c.a,
        }
    }
}

#[cfg(feature = "rgb-interop")]
impl From<rgb::RGB8> for Rgba {
    #[inline]
    fn from(c: rgb::RGB8) -> Self {
        Self {
            r: c.r,
            g: c.g,
            b: c.b,
            a: 255,
        }
    }
}

/// GIF disposal method (closed 4-value spec enum).
///
/// Determines what happens to the canvas area after displaying a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum DisposalMethod {
    /// No disposal specified (value 0; treated as Keep by decoders).
    #[default]
    Unspecified = 0,
    /// Keep the frame on the canvas (value 1; do not dispose).
    Keep = 1,
    /// Restore the canvas area to the background / transparent (value 2).
    Background = 2,
    /// Restore the canvas area to the previous frame's content (value 3).
    Previous = 3,
}

impl DisposalMethod {
    /// Parse from raw GIF disposal value (0-7).
    ///
    /// Values 4-7 are reserved by the GIF spec and treated as [`Self::Keep`].
    #[must_use]
    pub const fn from_raw(value: u8) -> Self {
        match value {
            0 => Self::Unspecified,
            1 => Self::Keep,
            2 => Self::Background,
            3 => Self::Previous,
            _ => Self::Keep,
        }
    }

    /// Convert to raw GIF disposal value (0..=3).
    #[must_use]
    pub const fn to_raw(self) -> u8 {
        self as u8
    }

    pub(crate) const fn from_gif(d: gif::DisposalMethod) -> Self {
        match d {
            gif::DisposalMethod::Any => Self::Unspecified,
            gif::DisposalMethod::Keep => Self::Keep,
            gif::DisposalMethod::Background => Self::Background,
            gif::DisposalMethod::Previous => Self::Previous,
        }
    }

    pub(crate) const fn to_gif(self) -> gif::DisposalMethod {
        match self {
            Self::Unspecified => gif::DisposalMethod::Any,
            Self::Keep => gif::DisposalMethod::Keep,
            Self::Background => gif::DisposalMethod::Background,
            Self::Previous => gif::DisposalMethod::Previous,
        }
    }
}

/// Loop/repeat behavior for GIF animations (closed spec enum).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Repeat {
    /// Play once, do not loop (no NETSCAPE2.0 extension written).
    Once,
    /// Loop forever (NETSCAPE2.0 loop count = 0).
    #[default]
    Infinite,
    /// Repeat `n` additional times after the first play (NETSCAPE2.0 wire count).
    ///
    /// `Count(0)` behaves like [`Self::Once`]; use [`Self::Infinite`] for unbounded playback.
    Count(u16),
}

impl Repeat {
    pub(crate) const fn from_gif(r: gif::Repeat) -> Self {
        match r {
            gif::Repeat::Finite(0) => Self::Once,
            gif::Repeat::Finite(n) => Self::Count(n),
            gif::Repeat::Infinite => Self::Infinite,
        }
    }

    pub(crate) const fn to_gif(self) -> gif::Repeat {
        match self {
            Self::Once | Self::Count(0) => gif::Repeat::Finite(0),
            Self::Infinite => gif::Repeat::Infinite,
            Self::Count(n) => gif::Repeat::Finite(n),
        }
    }
}

// =============================================================================
// Shared Palette & PaletteRef<'a> (API-identical to zenpng)
// =============================================================================

#[inline]
const fn min_bit_depth_for_len(len: usize) -> u8 {
    if len <= 2 {
        1
    } else if len <= 4 {
        2
    } else if len <= 16 {
        4
    } else {
        8
    }
}

/// Validated owned RGB color palette containing `1..=256` entries.
///
/// Preserves exact entry order and duplicate RGB entries verbatim.
/// Transparency is never stored in `Palette` — it is carried separately as
/// `transparent_index: Option<u8>` on GIF frames.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Palette {
    colors: Vec<[u8; 3]>,
}

/// Validated borrowed RGB color palette containing `1..=256` entries.
///
/// Preserves exact entry order and duplicate RGB entries verbatim.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PaletteRef<'a>(&'a [[u8; 3]]);

impl Palette {
    /// Construct a validated palette from an owned vector of RGB triples (`1..=256` entries).
    pub fn new(colors: Vec<[u8; 3]>) -> Result<Self> {
        if colors.is_empty() {
            return Err(at!(GifError::InvalidPalette {
                message: "palette must contain at least 1 color",
            }));
        }
        if colors.len() > 256 {
            return Err(at!(GifError::InvalidPalette {
                message: "palette cannot exceed 256 colors",
            }));
        }
        Ok(Self { colors })
    }

    /// Construct a validated palette by copying a slice of RGB triples (`1..=256` entries).
    pub fn from_rgb(colors: &[[u8; 3]]) -> Result<Self> {
        PaletteRef::new(colors).map(PaletteRef::to_owned)
    }

    /// Construct a validated palette from packed RGB bytes (`3..=768` bytes, multiple of 3).
    pub fn from_rgb_bytes(bytes: &[u8]) -> Result<Self> {
        PaletteRef::from_rgb_bytes(bytes).map(PaletteRef::to_owned)
    }

    /// Borrow this palette as a [`PaletteRef`].
    #[inline]
    #[must_use]
    pub fn as_ref(&self) -> PaletteRef<'_> {
        PaletteRef(&self.colors)
    }

    /// All RGB entries in exact caller order.
    #[inline]
    #[must_use]
    pub fn entries(&self) -> &[[u8; 3]] {
        &self.colors
    }

    /// Packed RGB bytes (`len() * 3` bytes).
    #[inline]
    #[must_use]
    pub fn as_rgb_bytes(&self) -> &[u8] {
        bytemuck::cast_slice(&self.colors)
    }

    /// Number of color entries (`1..=256`).
    #[allow(clippy::len_without_is_empty)]
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.colors.len()
    }

    /// Look up an RGB entry by palette index.
    #[inline]
    #[must_use]
    pub fn get(&self, index: u8) -> Option<[u8; 3]> {
        self.colors.get(usize::from(index)).copied()
    }

    /// Minimum indexed bit depth (`1`, `2`, `4`, or `8`) that fits all entries.
    #[inline]
    #[must_use]
    pub fn min_bit_depth(&self) -> u8 {
        min_bit_depth_for_len(self.colors.len())
    }

    /// Internal 256-entry RGBA lookup table for branch-free compositing.
    #[allow(dead_code)]
    #[inline]
    pub(crate) fn lookup_table(&self) -> [Rgba; 256] {
        self.as_ref().lookup_table()
    }
}

impl<'a> PaletteRef<'a> {
    /// Borrow a validated slice of RGB triples (`1..=256` entries).
    pub fn new(colors: &'a [[u8; 3]]) -> Result<Self> {
        if colors.is_empty() {
            return Err(at!(GifError::InvalidPalette {
                message: "palette must contain at least 1 color",
            }));
        }
        if colors.len() > 256 {
            return Err(at!(GifError::InvalidPalette {
                message: "palette cannot exceed 256 colors",
            }));
        }
        Ok(Self(colors))
    }

    /// Borrow a validated palette from packed RGB bytes (`3..=768` bytes, multiple of 3).
    pub fn from_rgb_bytes(bytes: &'a [u8]) -> Result<Self> {
        if bytes.is_empty() {
            return Err(at!(GifError::InvalidPalette {
                message: "palette must contain at least 1 color",
            }));
        }
        if !bytes.len().is_multiple_of(3) {
            return Err(at!(GifError::InvalidPalette {
                message: "palette RGB byte length must be a multiple of 3",
            }));
        }
        let entries: &'a [[u8; 3]] = bytemuck::cast_slice(bytes);
        Self::new(entries)
    }

    /// Clone into an owned [`Palette`].
    #[inline]
    #[must_use]
    pub fn to_owned(self) -> Palette {
        Palette {
            colors: self.0.to_vec(),
        }
    }

    /// All RGB entries in exact caller order.
    #[inline]
    #[must_use]
    pub const fn entries(self) -> &'a [[u8; 3]] {
        self.0
    }

    /// Packed RGB bytes (`len() * 3` bytes).
    #[inline]
    #[must_use]
    pub fn as_rgb_bytes(self) -> &'a [u8] {
        bytemuck::cast_slice(self.0)
    }

    /// Number of color entries (`1..=256`).
    #[allow(clippy::len_without_is_empty)]
    #[inline]
    #[must_use]
    pub const fn len(self) -> usize {
        self.0.len()
    }

    /// Look up an RGB entry by palette index.
    #[inline]
    #[must_use]
    pub fn get(self, index: u8) -> Option<[u8; 3]> {
        self.0.get(usize::from(index)).copied()
    }

    /// Minimum indexed bit depth (`1`, `2`, `4`, or `8`) that fits all entries.
    #[inline]
    #[must_use]
    pub const fn min_bit_depth(self) -> u8 {
        min_bit_depth_for_len(self.0.len())
    }

    /// Internal 256-entry RGBA lookup table for branch-free compositing.
    #[inline]
    pub(crate) fn lookup_table(self) -> [Rgba; 256] {
        let mut table = [Rgba::TRANSPARENT; 256];
        for (dst, &[r, g, b]) in table.iter_mut().zip(self.0.iter()) {
            *dst = Rgba::rgb(r, g, b);
        }
        table
    }

    /// Find the nearest RGB entry index, optionally skipping `skip_index`.
    pub(crate) fn nearest_rgb(self, color: Rgba, skip_index: Option<u8>) -> u8 {
        let mut best_idx = 0u8;
        let mut best_dist = u32::MAX;
        for (idx, &[r, g, b]) in self.0.iter().enumerate() {
            if skip_index == Some(idx as u8) {
                continue;
            }
            let dr = (i32::from(color.r) - i32::from(r)).unsigned_abs();
            let dg = (i32::from(color.g) - i32::from(g)).unsigned_abs();
            let db = (i32::from(color.b) - i32::from(b)).unsigned_abs();
            let dist = dr * dr + dg * dg + db * db;
            if dist < best_dist {
                best_dist = dist;
                best_idx = idx as u8;
                if dist == 0 {
                    break;
                }
            }
        }
        best_idx
    }

    /// Map RGBA pixels onto this RGB palette using the unified binary alpha threshold.
    ///
    /// Returns `Ok(None)` if the frame contains transparent pixels but `transparent` is `None`,
    /// or if the frame contains opaque pixels but every entry is reserved as transparent.
    pub(crate) fn map_gif_pixels(
        self,
        pixels: &[Rgba],
        transparent: Option<u8>,
        pulse: &dyn how_far::Pulse,
    ) -> Result<Option<Vec<u8>>> {
        let has_opaque = self
            .0
            .iter()
            .enumerate()
            .any(|(i, _)| transparent != Some(i as u8));
        let mut indexed = Vec::new();
        indexed.try_reserve_exact(pixels.len()).map_err(|_| {
            at!(GifError::AllocationFailed {
                requested: pixels.len() as u64,
            })
        })?;
        for chunk in pixels.chunks(8192) {
            pulse
                .check()
                .map_err(|reason| at!(GifError::Cancelled(reason)))?;
            for &pixel in chunk {
                let index = if is_gif_transparent(pixel.a) {
                    let Some(ti) = transparent else {
                        return Ok(None);
                    };
                    ti
                } else if has_opaque {
                    self.nearest_rgb(pixel, transparent)
                } else {
                    return Ok(None);
                };
                indexed.push(index);
            }
        }
        Ok(Some(indexed))
    }
}

// =============================================================================
// Raw (Wire-Level Pre-Indexed) Frames
// =============================================================================

/// Borrowed wire-level GIF frame (pre-indexed pixels + exact GCE/descriptor fields).
///
/// Used both as input to [`crate::RawEncoder::add_frame`] and as zero-copy
/// output from [`crate::IncrementalDecoder::raw_frame`].
#[derive(Debug, Clone, Copy)]
pub struct RawFrameRef<'a> {
    pub(crate) index: usize,
    pub(crate) left: u16,
    pub(crate) top: u16,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) delay: u16,
    pub(crate) disposal: DisposalMethod,
    pub(crate) transparent_index: Option<u8>,
    pub(crate) needs_user_input: bool,
    pub(crate) interlaced: bool,
    pub(crate) local_palette: Option<PaletteRef<'a>>,
    pub(crate) indices: &'a [u8],
}

impl<'a> RawFrameRef<'a> {
    /// Construct a wire-level frame from row-major palette indices.
    ///
    /// Rejects zero dimensions and length mismatches (`indices.len() != width * height`).
    pub fn new(width: u16, height: u16, indices: &'a [u8]) -> Result<Self> {
        if width == 0 || height == 0 {
            return Err(at!(GifError::ZeroDimensionFrame {
                frame_index: 0,
                frame_width: width,
                frame_height: height,
            }));
        }
        let expected = usize::from(width) * usize::from(height);
        if indices.len() != expected {
            return Err(at!(GifError::FrameBufferLength {
                expected,
                actual: indices.len(),
            }));
        }
        Ok(Self {
            index: 0,
            left: 0,
            top: 0,
            width,
            height,
            delay: 0,
            disposal: DisposalMethod::Unspecified,
            transparent_index: None,
            needs_user_input: false,
            interlaced: false,
            local_palette: None,
            indices,
        })
    }

    /// Set the frame's `(left, top)` offset on the logical screen.
    #[must_use]
    pub const fn with_offset(mut self, left: u16, top: u16) -> Self {
        self.left = left;
        self.top = top;
        self
    }

    /// Set the frame delay in centiseconds (1/100th of a second).
    #[must_use]
    pub const fn with_delay(mut self, delay_cs: u16) -> Self {
        self.delay = delay_cs;
        self
    }

    /// Set the exact GIF [`DisposalMethod`] written to the Graphic Control Extension.
    #[must_use]
    pub const fn with_disposal(mut self, disposal: DisposalMethod) -> Self {
        self.disposal = disposal;
        self
    }

    /// Set the optional transparent palette index written to the Graphic Control Extension.
    #[must_use]
    pub const fn with_transparent_index(mut self, index: Option<u8>) -> Self {
        self.transparent_index = index;
        self
    }

    /// Set a local color table for this frame (overrides the global palette).
    #[must_use]
    pub const fn with_local_palette(mut self, palette: PaletteRef<'a>) -> Self {
        self.local_palette = Some(palette);
        self
    }

    /// Enable or disable 4-pass GIF interlacing for this frame.
    #[must_use]
    pub const fn with_interlaced(mut self, interlaced: bool) -> Self {
        self.interlaced = interlaced;
        self
    }

    /// Set the Graphic Control Extension user-input flag.
    #[must_use]
    pub const fn with_needs_user_input(mut self, needs_user_input: bool) -> Self {
        self.needs_user_input = needs_user_input;
        self
    }

    /// 0-based frame index (populated when decoded from a GIF stream; 0 when newly constructed).
    #[inline]
    #[must_use]
    pub const fn index(&self) -> usize {
        self.index
    }

    /// Left offset on the logical screen.
    #[inline]
    #[must_use]
    pub const fn left(&self) -> u16 {
        self.left
    }

    /// Top offset on the logical screen.
    #[inline]
    #[must_use]
    pub const fn top(&self) -> u16 {
        self.top
    }

    /// Frame width in pixels.
    #[inline]
    #[must_use]
    pub const fn width(&self) -> u16 {
        self.width
    }

    /// Frame height in pixels.
    #[inline]
    #[must_use]
    pub const fn height(&self) -> u16 {
        self.height
    }

    /// Frame delay in centiseconds (1/100th of a second).
    #[inline]
    #[must_use]
    pub const fn delay(&self) -> u16 {
        self.delay
    }

    /// Disposal method.
    #[inline]
    #[must_use]
    pub const fn disposal(&self) -> DisposalMethod {
        self.disposal
    }

    /// Transparent palette index, if any.
    #[inline]
    #[must_use]
    pub const fn transparent_index(&self) -> Option<u8> {
        self.transparent_index
    }

    /// Whether the user-input flag is set.
    #[inline]
    #[must_use]
    pub const fn needs_user_input(&self) -> bool {
        self.needs_user_input
    }

    /// Whether the frame is interlaced.
    #[inline]
    #[must_use]
    pub const fn interlaced(&self) -> bool {
        self.interlaced
    }

    /// Local palette for this frame, if any.
    #[inline]
    #[must_use]
    pub const fn local_palette(&self) -> Option<PaletteRef<'a>> {
        self.local_palette
    }

    /// Row-major palette index buffer (`width * height` bytes).
    #[inline]
    #[must_use]
    pub const fn indices(&self) -> &'a [u8] {
        self.indices
    }

    /// Clone into an owned [`RawFrame`].
    #[must_use]
    pub fn to_owned(&self) -> RawFrame {
        RawFrame {
            index: self.index,
            left: self.left,
            top: self.top,
            width: self.width,
            height: self.height,
            delay: self.delay,
            disposal: self.disposal,
            transparent_index: self.transparent_index,
            needs_user_input: self.needs_user_input,
            interlaced: self.interlaced,
            local_palette: self.local_palette.map(PaletteRef::to_owned),
            indices: self.indices.to_vec(),
        }
    }
}

/// Owned wire-level GIF frame (pre-indexed pixels + exact GCE/descriptor fields).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RawFrame {
    pub(crate) index: usize,
    pub(crate) left: u16,
    pub(crate) top: u16,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) delay: u16,
    pub(crate) disposal: DisposalMethod,
    pub(crate) transparent_index: Option<u8>,
    pub(crate) needs_user_input: bool,
    pub(crate) interlaced: bool,
    pub(crate) local_palette: Option<Palette>,
    pub(crate) indices: Vec<u8>,
}

impl RawFrame {
    /// Borrow this owned frame as a [`RawFrameRef`].
    #[inline]
    #[must_use]
    pub fn as_ref(&self) -> RawFrameRef<'_> {
        RawFrameRef {
            index: self.index,
            left: self.left,
            top: self.top,
            width: self.width,
            height: self.height,
            delay: self.delay,
            disposal: self.disposal,
            transparent_index: self.transparent_index,
            needs_user_input: self.needs_user_input,
            interlaced: self.interlaced,
            local_palette: self.local_palette.as_ref().map(Palette::as_ref),
            indices: &self.indices,
        }
    }

    /// 0-based frame index.
    #[inline]
    #[must_use]
    pub const fn index(&self) -> usize {
        self.index
    }

    /// Left offset on the logical screen.
    #[inline]
    #[must_use]
    pub const fn left(&self) -> u16 {
        self.left
    }

    /// Top offset on the logical screen.
    #[inline]
    #[must_use]
    pub const fn top(&self) -> u16 {
        self.top
    }

    /// Frame width in pixels.
    #[inline]
    #[must_use]
    pub const fn width(&self) -> u16 {
        self.width
    }

    /// Frame height in pixels.
    #[inline]
    #[must_use]
    pub const fn height(&self) -> u16 {
        self.height
    }

    /// Frame delay in centiseconds (1/100th of a second).
    #[inline]
    #[must_use]
    pub const fn delay(&self) -> u16 {
        self.delay
    }

    /// Disposal method.
    #[inline]
    #[must_use]
    pub const fn disposal(&self) -> DisposalMethod {
        self.disposal
    }

    /// Transparent palette index, if any.
    #[inline]
    #[must_use]
    pub const fn transparent_index(&self) -> Option<u8> {
        self.transparent_index
    }

    /// Whether the user-input flag is set.
    #[inline]
    #[must_use]
    pub const fn needs_user_input(&self) -> bool {
        self.needs_user_input
    }

    /// Whether the frame is interlaced.
    #[inline]
    #[must_use]
    pub const fn interlaced(&self) -> bool {
        self.interlaced
    }

    /// Local palette for this frame, if any.
    #[inline]
    #[must_use]
    pub fn local_palette(&self) -> Option<PaletteRef<'_>> {
        self.local_palette.as_ref().map(Palette::as_ref)
    }

    /// Row-major palette index buffer (`width * height` bytes).
    #[inline]
    #[must_use]
    pub fn indices(&self) -> &[u8] {
        &self.indices
    }

    /// Consume this frame and return its owned index buffer.
    #[inline]
    #[must_use]
    pub fn into_indices(self) -> Vec<u8> {
        self.indices
    }
}

// =============================================================================
// Composited RGBA Frames
// =============================================================================

/// Composited animation frame backed by a packed `RGBA8_SRGB` [`PixelBuf`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ComposedFrame {
    pub(crate) index: usize,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) delay: u16,
    pub(crate) pixels: PixelBuf,
    pub(crate) palette: Option<Palette>,
}

impl ComposedFrame {
    pub(crate) fn from_pixel_buf(
        index: usize,
        width: u16,
        height: u16,
        delay: u16,
        pixels: PixelBuf,
        palette: Option<Palette>,
    ) -> Self {
        Self {
            index,
            width,
            height,
            delay,
            pixels,
            palette,
        }
    }

    /// 0-based frame index.
    #[inline]
    #[must_use]
    pub const fn index(&self) -> usize {
        self.index
    }

    /// Canvas width in pixels.
    #[inline]
    #[must_use]
    pub const fn width(&self) -> u16 {
        self.width
    }

    /// Canvas height in pixels.
    #[inline]
    #[must_use]
    pub const fn height(&self) -> u16 {
        self.height
    }

    /// Frame delay in centiseconds (1/100th of a second).
    #[inline]
    #[must_use]
    pub const fn delay(&self) -> u16 {
        self.delay
    }

    /// Borrow the composited frame as a [`PixelView`].
    #[inline]
    #[must_use]
    pub fn pixels(&self) -> PixelView<'_> {
        self.pixels.as_view()
    }

    /// Consume the frame and return the underlying [`PixelBuf`].
    #[inline]
    #[must_use]
    pub fn into_pixels(self) -> PixelBuf {
        self.pixels
    }

    /// Zero-copy slice of packed [`Rgba`] pixels.
    #[inline]
    #[must_use]
    pub fn as_rgba(&self) -> &[Rgba] {
        self.pixels
            .as_view()
            .as_contiguous_transmute::<Rgba>()
            .expect("composed GIF frame is packed RGBA8_SRGB")
    }

    /// Zero-copy slice of packed RGBA bytes (`width * height * 4`).
    #[inline]
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.pixels
            .as_view()
            .as_contiguous_bytes()
            .expect("composed GIF frame is packed RGBA8_SRGB")
    }

    /// Total pixel count (`width * height`).
    #[inline]
    #[must_use]
    pub const fn pixel_count(&self) -> usize {
        self.width as usize * self.height as usize
    }

    /// Look up a single pixel at `(x, y)`.
    #[inline]
    #[must_use]
    pub fn get_pixel(&self, x: u16, y: u16) -> Option<Rgba> {
        if x < self.width && y < self.height {
            let idx = usize::from(y) * usize::from(self.width) + usize::from(x);
            self.as_rgba().get(idx).copied()
        } else {
            None
        }
    }

    /// Effective palette used to decode this frame (local palette if present, else global).
    #[inline]
    #[must_use]
    pub fn palette(&self) -> Option<PaletteRef<'_>> {
        self.palette.as_ref().map(Palette::as_ref)
    }

    /// Copy into an owned `imgref::ImgVec<rgb::RGBA8>`.
    #[cfg(feature = "imgref-interop")]
    #[must_use]
    pub fn to_imgvec(&self) -> imgref::ImgVec<rgb::RGBA8> {
        let rgba8_pixels: Vec<rgb::RGBA8> =
            self.as_rgba().iter().copied().map(Into::into).collect();
        imgref::ImgVec::new(
            rgba8_pixels,
            usize::from(self.width),
            usize::from(self.height),
        )
    }

    /// Convert into an owned `imgref::ImgVec<rgb::RGBA8>`.
    #[cfg(feature = "imgref-interop")]
    #[must_use]
    pub fn into_imgvec(self) -> imgref::ImgVec<rgb::RGBA8> {
        self.to_imgvec()
    }

    /// Construct a [`ComposedFrame`] from an `imgref::ImgVec<rgb::RGBA8>`, validating `u16` bounds.
    #[cfg(feature = "imgref-interop")]
    pub fn try_from_imgvec(
        index: usize,
        delay: u16,
        img: imgref::ImgVec<rgb::RGBA8>,
    ) -> Result<Self> {
        let width = u16::try_from(img.width()).map_err(|_| {
            at!(GifError::DimensionsTooLarge {
                width: u16::MAX,
                height: img.height().min(usize::from(u16::MAX)) as u16,
                max_width: u16::MAX,
                max_height: u16::MAX,
            })
        })?;
        let height = u16::try_from(img.height()).map_err(|_| {
            at!(GifError::DimensionsTooLarge {
                width,
                height: u16::MAX,
                max_width: u16::MAX,
                max_height: u16::MAX,
            })
        })?;
        let pixels: Vec<Rgba> = img.into_buf().into_iter().map(Rgba::from).collect();
        let buf = PixelBuf::from_pod_bytes(
            pixels,
            u32::from(width),
            u32::from(height),
            PixelFormat::RGBA8_SRGB,
        )
        .map_err(|_| {
            at!(GifError::FrameBufferLength {
                expected: usize::from(width) * usize::from(height),
                actual: 0,
            })
        })?;
        Ok(Self::from_pixel_buf(index, width, height, delay, buf, None))
    }
}

/// Zero-copy borrowed reference to a composited frame yielded by `Decoder::with_next_frame`.
#[derive(Debug, Clone)]
pub struct ComposedFrameRef<'a> {
    pub(crate) index: usize,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) delay: u16,
    pub(crate) pixels: PixelView<'a>,
}

impl<'a> ComposedFrameRef<'a> {
    /// 0-based frame index.
    #[inline]
    #[must_use]
    pub const fn index(&self) -> usize {
        self.index
    }

    /// Canvas width in pixels.
    #[inline]
    #[must_use]
    pub const fn width(&self) -> u16 {
        self.width
    }

    /// Canvas height in pixels.
    #[inline]
    #[must_use]
    pub const fn height(&self) -> u16 {
        self.height
    }

    /// Frame delay in centiseconds (1/100th of a second).
    #[inline]
    #[must_use]
    pub const fn delay(&self) -> u16 {
        self.delay
    }

    /// Borrow pixels as a [`PixelView`].
    #[inline]
    #[must_use]
    pub fn pixels(&self) -> PixelView<'a> {
        self.pixels.clone()
    }

    /// Zero-copy slice of packed [`Rgba`] pixels.
    #[inline]
    #[must_use]
    pub fn as_rgba(&self) -> &'a [Rgba] {
        self.pixels
            .as_contiguous_transmute::<Rgba>()
            .expect("composed GIF canvas is packed RGBA8_SRGB")
    }

    /// Zero-copy slice of packed RGBA bytes.
    #[inline]
    #[must_use]
    pub fn as_bytes(&self) -> &'a [u8] {
        self.pixels
            .as_contiguous_bytes()
            .expect("composed GIF canvas is packed RGBA8_SRGB")
    }
}

// =============================================================================
// Metadata
// =============================================================================

/// Metadata about a decoded GIF file.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Metadata {
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) global_palette: Option<Palette>,
    pub(crate) background_color_index: Option<u8>,
    pub(crate) repeat: Repeat,
    pub(crate) frame_count: usize,
    pub(crate) comments: Vec<String>,
    pub(crate) pixel_aspect_ratio_raw: u8,
}

impl Metadata {
    /// Logical screen width in pixels.
    #[inline]
    #[must_use]
    pub const fn width(&self) -> u16 {
        self.width
    }

    /// Logical screen height in pixels.
    #[inline]
    #[must_use]
    pub const fn height(&self) -> u16 {
        self.height
    }

    /// Global color palette, if present.
    #[inline]
    #[must_use]
    pub fn global_palette(&self) -> Option<PaletteRef<'_>> {
        self.global_palette.as_ref().map(Palette::as_ref)
    }

    /// Background color index in the global palette, if a global palette exists.
    #[inline]
    #[must_use]
    pub const fn background_color_index(&self) -> Option<u8> {
        self.background_color_index
    }

    /// Background RGB color from the global palette, if both index and entry exist.
    #[inline]
    #[must_use]
    pub fn background_color(&self) -> Option<[u8; 3]> {
        match (self.background_color_index, &self.global_palette) {
            (Some(idx), Some(palette)) => palette.get(idx),
            _ => None,
        }
    }

    /// Animation repeat / loop behavior.
    #[inline]
    #[must_use]
    pub const fn repeat(&self) -> Repeat {
        self.repeat
    }

    /// Number of frames decoded so far (or total frames after completion).
    #[inline]
    #[must_use]
    pub const fn frame_count(&self) -> usize {
        self.frame_count
    }

    /// Complete Comment Extension payloads decoded as UTF-8 (lossy for non-UTF-8 bytes).
    #[inline]
    #[must_use]
    pub fn comments(&self) -> &[String] {
        &self.comments
    }

    /// Raw pixel aspect ratio byte from the Logical Screen Descriptor (`0` = unspecified/square).
    #[inline]
    #[must_use]
    pub const fn pixel_aspect_ratio_raw(&self) -> u8 {
        self.pixel_aspect_ratio_raw
    }

    /// Decoded pixel aspect ratio `(raw + 15) / 64`, or `None` when raw byte is `0` (square).
    #[inline]
    #[must_use]
    pub fn pixel_aspect_ratio(&self) -> Option<f32> {
        if self.pixel_aspect_ratio_raw == 0 {
            None
        } else {
            Some((f32::from(self.pixel_aspect_ratio_raw) + 15.0) / 64.0)
        }
    }
}

// =============================================================================
// High-Level FrameInput<'a>
// =============================================================================

/// Borrowed pixel frame input for the high-level quantizing [`crate::Encoder`].
///
/// Zero-copy: borrows a [`PixelView`] (or plain `&[Rgba]` / `&[u8]` slices cast
/// at zero cost). Optionally carries an explicit per-frame [`DisposalMethod`]
/// and/or a [`PaletteRef`] to remap against instead of quantizing.
#[derive(Clone)]
pub struct FrameInput<'a> {
    pub(crate) pixels: PixelView<'a>,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) delay: u16,
    pub(crate) disposal: Option<DisposalMethod>,
    pub(crate) remap_palette: Option<PaletteRef<'a>>,
}

impl fmt::Debug for FrameInput<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameInput")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("delay", &self.delay)
            .field("format", self.pixels.format())
            .field("disposal", &self.disposal)
            .field("has_remap_palette", &self.remap_palette.is_some())
            .finish()
    }
}

impl<'a> FrameInput<'a> {
    /// Construct a frame input from a [`PixelView`].
    ///
    /// Supported formats: `RGBA8_SRGB`, `RGB8_SRGB`, `BGRA8_SRGB`, `RGBX8_SRGB`,
    /// `BGRX8_SRGB`, `GRAY8_SRGB`. Dimensions must fit in `1..=u16::MAX`.
    pub fn new(pixels: PixelView<'a>, delay: u16) -> Result<Self> {
        let w = pixels.width();
        let h = pixels.height();
        if w == 0 || h == 0 {
            return Err(at!(GifError::ZeroDimensionFrame {
                frame_index: 0,
                frame_width: w as u16,
                frame_height: h as u16,
            }));
        }
        let width = u16::try_from(w).map_err(|_| {
            at!(GifError::DimensionsTooLarge {
                width: u16::MAX,
                height: h.min(u32::from(u16::MAX)) as u16,
                max_width: u16::MAX,
                max_height: u16::MAX,
            })
        })?;
        let height = u16::try_from(h).map_err(|_| {
            at!(GifError::DimensionsTooLarge {
                width,
                height: u16::MAX,
                max_width: u16::MAX,
                max_height: u16::MAX,
            })
        })?;
        let fmt = pixels.format();
        let supported = *fmt == PixelFormat::RGBA8_SRGB
            || *fmt == PixelFormat::RGB8_SRGB
            || *fmt == PixelFormat::BGRA8_SRGB
            || *fmt == PixelFormat::RGBX8_SRGB
            || *fmt == PixelFormat::BGRX8_SRGB
            || *fmt == PixelFormat::GRAY8_SRGB;
        if !supported {
            return Err(at!(GifError::UnsupportedOperation(
                zencodec::UnsupportedOperation::PixelFormat,
            )));
        }
        Ok(Self {
            pixels,
            width,
            height,
            delay,
            disposal: None,
            remap_palette: None,
        })
    }

    /// Construct a frame input from a slice of [`Rgba`] pixels (zero-cost cast).
    pub fn from_rgba(width: u16, height: u16, delay: u16, pixels: &'a [Rgba]) -> Result<Self> {
        let expected = usize::from(width) * usize::from(height);
        if width == 0 || height == 0 {
            return Err(at!(GifError::ZeroDimensionFrame {
                frame_index: 0,
                frame_width: width,
                frame_height: height,
            }));
        }
        if pixels.len() != expected {
            return Err(at!(GifError::FrameBufferLength {
                expected,
                actual: pixels.len(),
            }));
        }
        let bytes: &'a [u8] = bytemuck::cast_slice(pixels);
        let view = PixelView::from_bytes(
            bytes,
            u32::from(width),
            u32::from(height),
            PixelFormat::RGBA8_SRGB,
        )
        .map_err(|_| {
            at!(GifError::FrameBufferLength {
                expected,
                actual: pixels.len(),
            })
        })?;
        Ok(Self {
            pixels: view,
            width,
            height,
            delay,
            disposal: None,
            remap_palette: None,
        })
    }

    /// Construct a frame input from packed RGBA8 bytes (`width * height * 4` bytes, exact).
    pub fn from_rgba_bytes(width: u16, height: u16, delay: u16, bytes: &'a [u8]) -> Result<Self> {
        if width == 0 || height == 0 {
            return Err(at!(GifError::ZeroDimensionFrame {
                frame_index: 0,
                frame_width: width,
                frame_height: height,
            }));
        }
        let expected_bytes = usize::from(width) * usize::from(height) * 4;
        if bytes.len() != expected_bytes {
            return Err(at!(GifError::FrameBufferLength {
                expected: expected_bytes,
                actual: bytes.len(),
            }));
        }
        let view = PixelView::from_bytes(
            bytes,
            u32::from(width),
            u32::from(height),
            PixelFormat::RGBA8_SRGB,
        )
        .map_err(|_| {
            at!(GifError::FrameBufferLength {
                expected: expected_bytes,
                actual: bytes.len(),
            })
        })?;
        Ok(Self {
            pixels: view,
            width,
            height,
            delay,
            disposal: None,
            remap_palette: None,
        })
    }

    /// Construct a frame input from packed RGB8 bytes (`width * height * 3` bytes, exact).
    pub fn from_rgb_bytes(width: u16, height: u16, delay: u16, bytes: &'a [u8]) -> Result<Self> {
        if width == 0 || height == 0 {
            return Err(at!(GifError::ZeroDimensionFrame {
                frame_index: 0,
                frame_width: width,
                frame_height: height,
            }));
        }
        let expected_bytes = usize::from(width) * usize::from(height) * 3;
        if bytes.len() != expected_bytes {
            return Err(at!(GifError::FrameBufferLength {
                expected: expected_bytes,
                actual: bytes.len(),
            }));
        }
        let view = PixelView::from_bytes(
            bytes,
            u32::from(width),
            u32::from(height),
            PixelFormat::RGB8_SRGB,
        )
        .map_err(|_| {
            at!(GifError::FrameBufferLength {
                expected: expected_bytes,
                actual: bytes.len(),
            })
        })?;
        Ok(Self {
            pixels: view,
            width,
            height,
            delay,
            disposal: None,
            remap_palette: None,
        })
    }

    /// Construct a frame input from an `imgref::ImgRef<'a, rgb::RGBA8>` (zero-cost when contiguous).
    #[cfg(feature = "imgref-interop")]
    pub fn from_imgref(delay: u16, img: imgref::ImgRef<'a, rgb::RGBA8>) -> Result<Self> {
        let width = u16::try_from(img.width()).map_err(|_| {
            at!(GifError::DimensionsTooLarge {
                width: u16::MAX,
                height: img.height().min(usize::from(u16::MAX)) as u16,
                max_width: u16::MAX,
                max_height: u16::MAX,
            })
        })?;
        let height = u16::try_from(img.height()).map_err(|_| {
            at!(GifError::DimensionsTooLarge {
                width,
                height: u16::MAX,
                max_width: u16::MAX,
                max_height: u16::MAX,
            })
        })?;
        let stride_bytes = img.stride() * 4;
        let bytes: &'a [u8] = bytemuck::cast_slice(img.buf());
        let view = PixelView::new(
            bytes,
            u32::from(width),
            u32::from(height),
            stride_bytes,
            PixelFormat::RGBA8_SRGB,
        )
        .map_err(|_| {
            at!(GifError::FrameBufferLength {
                expected: usize::from(width) * usize::from(height) * 4,
                actual: bytes.len(),
            })
        })?;
        Self::new(view, delay)
    }

    /// Override the GIF [`DisposalMethod`] written verbatim for this frame.
    ///
    /// When set, the encoder disables automatic canvas-differencing, bounding-box
    /// cropping, lookahead disposal override, and palette slot stealing for this
    /// frame so the exact disposal method is preserved in the Graphic Control Extension.
    #[must_use]
    pub const fn with_disposal(mut self, disposal: DisposalMethod) -> Self {
        self.disposal = Some(disposal);
        self
    }

    /// Remap this frame's pixels onto an explicit RGB palette instead of quantizing.
    ///
    /// For lossless pre-indexed encoding (exact indices + duplicate palette entries +
    /// exact transparent index without nearest-color remapping), use [`crate::RawEncoder`].
    #[must_use]
    pub const fn with_remap_palette(mut self, palette: PaletteRef<'a>) -> Self {
        self.remap_palette = Some(palette);
        self
    }

    /// Frame width in pixels.
    #[inline]
    #[must_use]
    pub const fn width(&self) -> u16 {
        self.width
    }

    /// Frame height in pixels.
    #[inline]
    #[must_use]
    pub const fn height(&self) -> u16 {
        self.height
    }

    /// Frame delay in centiseconds (1/100th of a second).
    #[inline]
    #[must_use]
    pub const fn delay(&self) -> u16 {
        self.delay
    }

    /// Borrowed pixel view.
    #[inline]
    #[must_use]
    pub fn pixels(&self) -> PixelView<'a> {
        self.pixels.clone()
    }

    /// Explicit disposal override, if set.
    #[inline]
    #[must_use]
    pub const fn disposal(&self) -> Option<DisposalMethod> {
        self.disposal
    }

    /// Explicit remap palette, if set.
    #[inline]
    #[must_use]
    pub const fn remap_palette(&self) -> Option<PaletteRef<'a>> {
        self.remap_palette
    }
}

// =============================================================================
// Non-Tuple Output & Event Types
// =============================================================================

/// Summary metadata for an encoded GIF stream.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EncodedGifInfo {
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) frame_count: usize,
    pub(crate) total_duration_cs: u64,
    pub(crate) has_global_palette: bool,
    pub(crate) repeat: Repeat,
}

impl EncodedGifInfo {
    /// Canvas width in pixels.
    #[inline]
    #[must_use]
    pub const fn width(&self) -> u16 {
        self.width
    }

    /// Canvas height in pixels.
    #[inline]
    #[must_use]
    pub const fn height(&self) -> u16 {
        self.height
    }

    /// Number of frames written.
    #[inline]
    #[must_use]
    pub const fn frame_count(&self) -> usize {
        self.frame_count
    }

    /// Sum of all frame delays in centiseconds.
    #[inline]
    #[must_use]
    pub const fn total_duration_cs(&self) -> u64 {
        self.total_duration_cs
    }

    /// Whether a Global Color Table was written.
    #[inline]
    #[must_use]
    pub const fn has_global_palette(&self) -> bool {
        self.has_global_palette
    }

    /// Configured repeat / loop behavior.
    #[inline]
    #[must_use]
    pub const fn repeat(&self) -> Repeat {
        self.repeat
    }
}

/// Output of a completed GIF encode operation.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct EncodedGif {
    pub(crate) data: Vec<u8>,
    pub(crate) info: EncodedGifInfo,
}

impl EncodedGif {
    /// Encoded GIF bytes.
    #[inline]
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Consume this output and return the encoded byte buffer.
    #[inline]
    #[must_use]
    pub fn into_vec(self) -> Vec<u8> {
        self.data
    }

    /// Summary metadata about the encoded GIF.
    #[inline]
    #[must_use]
    pub const fn info(&self) -> &EncodedGifInfo {
        &self.info
    }
}

impl AsRef<[u8]> for EncodedGif {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

/// Output of a one-shot GIF decode operation.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct GifDecodeOutput {
    pub(crate) metadata: Metadata,
    pub(crate) frames: Vec<ComposedFrame>,
}

impl GifDecodeOutput {
    /// Decoded GIF metadata.
    #[inline]
    #[must_use]
    pub const fn metadata(&self) -> &Metadata {
        &self.metadata
    }

    /// All composited frames in playback order.
    #[inline]
    #[must_use]
    pub fn frames(&self) -> &[ComposedFrame] {
        &self.frames
    }

    /// Consume this output and return all composited frames.
    #[inline]
    #[must_use]
    pub fn into_frames(self) -> Vec<ComposedFrame> {
        self.frames
    }
}

/// Step result returned by [`crate::Screen::process_frame_in_place`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrameStep {
    pub(crate) index: usize,
    pub(crate) delay: u16,
}

impl FrameStep {
    /// 0-based frame index.
    #[inline]
    #[must_use]
    pub const fn index(&self) -> usize {
        self.index
    }

    /// Frame delay in centiseconds.
    #[inline]
    #[must_use]
    pub const fn delay(&self) -> u16 {
        self.delay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_validation_and_duplicates() {
        assert!(Palette::new(Vec::new()).is_err());
        assert!(Palette::new(vec![[0, 0, 0]; 257]).is_err());
        assert!(Palette::from_rgb_bytes(&[1, 2]).is_err());
        assert!(Palette::from_rgb_bytes(&[]).is_err());

        // Duplicates and order preserved verbatim
        let entries = vec![[10, 20, 30], [10, 20, 30], [255, 0, 128]];
        let pal = Palette::new(entries.clone()).unwrap();
        assert_eq!(pal.len(), 3);
        assert_eq!(pal.entries(), &entries[..]);
        assert_eq!(pal.as_rgb_bytes(), &[10, 20, 30, 10, 20, 30, 255, 0, 128]);
        assert_eq!(pal.min_bit_depth(), 2);
        assert_eq!(pal.get(2), Some([255, 0, 128]));
        assert_eq!(pal.get(3), None);

        let pref = PaletteRef::from_rgb_bytes(pal.as_rgb_bytes()).unwrap();
        assert_eq!(pref, pal.as_ref());
        assert_eq!(pref.to_owned(), pal);
    }

    #[test]
    fn palette_min_bit_depth_boundaries() {
        for (n, expected) in [
            (1, 1),
            (2, 1),
            (3, 2),
            (4, 2),
            (5, 4),
            (16, 4),
            (17, 8),
            (256, 8),
        ] {
            let p = Palette::new(vec![[0, 0, 0]; n]).unwrap();
            assert_eq!(p.min_bit_depth(), expected, "n={n}");
        }
    }

    #[test]
    fn frame_input_rejects_mismatched_lengths() {
        assert!(FrameInput::from_rgba_bytes(2, 2, 10, &[0u8; 15]).is_err());
        assert!(FrameInput::from_rgba_bytes(2, 2, 10, &[0u8; 17]).is_err());
        assert!(FrameInput::from_rgb_bytes(2, 2, 10, &[0u8; 11]).is_err());
        assert!(FrameInput::from_rgba(0, 2, 10, &[]).is_err());
        let ok = FrameInput::from_rgba_bytes(2, 2, 10, &[0u8; 16]).unwrap();
        assert_eq!((ok.width(), ok.height(), ok.delay()), (2, 2, 10));
    }

    #[test]
    fn disposal_method_closed_roundtrip() {
        assert_eq!(DisposalMethod::from_raw(0), DisposalMethod::Unspecified);
        assert_eq!(DisposalMethod::from_raw(1), DisposalMethod::Keep);
        assert_eq!(DisposalMethod::from_raw(2), DisposalMethod::Background);
        assert_eq!(DisposalMethod::from_raw(3), DisposalMethod::Previous);
        assert_eq!(DisposalMethod::from_raw(4), DisposalMethod::Keep);
        assert_eq!(DisposalMethod::from_raw(7), DisposalMethod::Keep);
        assert_eq!(DisposalMethod::Previous.to_raw(), 3);
    }
}
