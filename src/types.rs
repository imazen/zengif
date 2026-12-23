//! Core types for GIF processing.

#[cfg(not(feature = "std"))]
use alloc::{string::String, vec::Vec};

use crate::gif;

use bytemuck::{Pod, Zeroable};
use core::fmt;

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

    /// Convert from byte slice (must be exactly 4 bytes).
    #[inline]
    pub fn from_bytes(bytes: [u8; 4]) -> Self {
        Self {
            r: bytes[0],
            g: bytes[1],
            b: bytes[2],
            a: bytes[3],
        }
    }

    /// Convert to byte array.
    #[inline]
    pub fn to_bytes(self) -> [u8; 4] {
        [self.r, self.g, self.b, self.a]
    }
}

// RGB crate interop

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

#[cfg(feature = "rgb-interop")]
impl From<Rgba> for rgb::RGB8 {
    /// Note: Alpha channel is discarded.
    #[inline]
    fn from(c: Rgba) -> Self {
        rgb::RGB8 {
            r: c.r,
            g: c.g,
            b: c.b,
        }
    }
}

/// GIF disposal method.
///
/// Determines what happens to the canvas area after displaying a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
#[repr(u8)]
pub enum DisposalMethod {
    /// No disposal specified (treat as Keep).
    #[default]
    Unspecified = 0,

    /// Keep the frame on the canvas (do not dispose).
    Keep = 1,

    /// Restore the canvas area to the background color.
    Background = 2,

    /// Restore the canvas area to the previous frame's content.
    Previous = 3,
}

impl DisposalMethod {
    /// Parse from raw GIF disposal value (0-7).
    pub fn from_raw(value: u8) -> Self {
        match value {
            0 => Self::Unspecified,
            1 => Self::Keep,
            2 => Self::Background,
            3 => Self::Previous,
            // Values 4-7 are reserved; treat as Keep per spec
            _ => Self::Keep,
        }
    }

    /// Convert to raw GIF value.
    pub fn to_raw(self) -> u8 {
        self as u8
    }
}

impl DisposalMethod {
    pub(crate) fn from_gif(d: gif::DisposalMethod) -> Self {
        match d {
            gif::DisposalMethod::Any => Self::Unspecified,
            gif::DisposalMethod::Keep => Self::Keep,
            gif::DisposalMethod::Background => Self::Background,
            gif::DisposalMethod::Previous => Self::Previous,
        }
    }
}

// Note: We intentionally do NOT implement From<DisposalMethod> for gif::DisposalMethod
// to avoid leaking the gif crate dependency in our public API.

/// Loop/repeat behavior for animations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Repeat {
    /// Play once, do not loop.
    Once,

    /// Loop forever.
    #[default]
    Infinite,

    /// Repeat this many times after the first play (the native GIF wire count).
    /// `Count(0)` behaves like `Once`; use `Infinite` for unbounded playback.
    /// The zencodec adapter instead accepts total plays, including the first.
    Count(u16),
}

impl Repeat {
    pub(crate) fn from_gif(r: gif::Repeat) -> Self {
        match r {
            gif::Repeat::Finite(0) => Self::Once,
            gif::Repeat::Finite(n) => Self::Count(n),
            gif::Repeat::Infinite => Self::Infinite,
        }
    }
}

// Note: We intentionally do NOT implement From<Repeat> for gif::Repeat
// to avoid leaking the gif crate dependency in our public API.

/// A color palette (up to 256 colors).
#[derive(Clone)]
pub struct Palette {
    /// Colors in RGB format (3 bytes each).
    colors: Vec<Rgba>,
}

impl Palette {
    /// Create a new palette from RGB byte slice.
    ///
    /// The slice must have a length divisible by 3.
    pub fn from_rgb_bytes(bytes: &[u8]) -> Self {
        let colors = bytes
            .as_chunks::<3>()
            .0
            .iter()
            .map(|c| Rgba::rgb(c[0], c[1], c[2]))
            .collect();
        Self { colors }
    }

    /// Create a new palette from RGBA colors.
    pub fn from_rgba(colors: Vec<Rgba>) -> Self {
        Self { colors }
    }

    /// Create an empty palette.
    pub fn empty() -> Self {
        Self { colors: Vec::new() }
    }

    /// Get the number of colors.
    pub fn len(&self) -> usize {
        self.colors.len()
    }

    /// Check if the palette is empty.
    pub fn is_empty(&self) -> bool {
        self.colors.is_empty()
    }

    /// Get a color by index.
    pub fn get(&self, index: u8) -> Option<Rgba> {
        self.colors.get(index as usize).copied()
    }

    /// Get a color by index, with transparent fallback.
    pub fn get_or_transparent(&self, index: u8) -> Rgba {
        self.get(index).unwrap_or(Rgba::TRANSPARENT)
    }

    /// Get all colors as a slice.
    pub fn colors(&self) -> &[Rgba] {
        &self.colors
    }

    /// Get a 256-entry lookup table for unchecked indexing.
    ///
    /// All 256 indices are valid - unused slots are `Rgba::TRANSPARENT`.
    /// This eliminates bounds checks in hot palette lookup loops.
    #[inline]
    pub fn lookup_table(&self) -> [Rgba; 256] {
        let mut table = [Rgba::TRANSPARENT; 256];
        let len = self.colors.len().min(256);
        table[..len].copy_from_slice(&self.colors[..len]);
        table
    }

    /// Convert to RGB bytes (for gif crate).
    pub fn to_rgb_bytes(&self) -> Vec<u8> {
        self.colors.iter().flat_map(|c| [c.r, c.g, c.b]).collect()
    }

    /// Find the nearest palette color index for an RGBA color.
    ///
    /// Uses squared Euclidean distance in RGB space. For transparent pixels,
    /// returns the transparent index if one exists in the palette.
    pub fn find_nearest(&self, color: Rgba) -> u8 {
        self.nearest_with_transparency(color, self.find_transparent_index())
    }

    fn nearest_with_transparency(&self, color: Rgba, transparent: Option<u8>) -> u8 {
        if color.a < 128
            && let Some(index) = transparent
        {
            return index;
        }

        self.nearest_opaque(color, transparent.is_some())
    }

    fn nearest_opaque(&self, color: Rgba, skip_clear: bool) -> u8 {
        let mut best_idx = 0u8;
        let mut best_dist = u32::MAX;

        for (idx, pc) in self.colors.iter().enumerate() {
            if skip_clear && pc.a < 128 {
                continue;
            }
            let dr = (color.r as i32 - pc.r as i32).unsigned_abs();
            let dg = (color.g as i32 - pc.g as i32).unsigned_abs();
            let db = (color.b as i32 - pc.b as i32).unsigned_abs();
            let dist = dr * dr + dg * dg + db * db;

            if dist < best_dist {
                best_dist = dist;
                best_idx = idx as u8;
                if dist == 0 {
                    break; // Exact match
                }
            }
        }

        best_idx
    }

    /// Find the index of the most transparent color in the palette.
    ///
    /// Returns None if no color has alpha < 128.
    pub fn find_transparent_index(&self) -> Option<u8> {
        self.colors
            .iter()
            .enumerate()
            .filter(|(_, c)| c.a < 128)
            .max_by_key(|(_, c)| 255 - c.a)
            .map(|(i, _)| i as u8)
    }

    /// Map encoder pixels while refusing an alpha class the palette lacks.
    pub(crate) fn map_gif_pixels(
        &self,
        pixels: &[Rgba],
        transparent: Option<u8>,
        stop: &dyn enough::Stop,
    ) -> crate::Result<Option<Vec<u8>>> {
        let has_opaque = self.colors.iter().any(|color| color.a >= 128);
        let mut indexed = Vec::new();
        indexed.try_reserve_exact(pixels.len()).map_err(|_| {
            whereat::at!(crate::GifError::AllocationFailed {
                requested: pixels.len() as u64
            })
        })?;
        for chunk in pixels.chunks(8192) {
            stop.check()
                .map_err(|reason| whereat::at!(crate::GifError::Cancelled(reason)))?;
            for &pixel in chunk {
                let index = if pixel.a < 128 {
                    let Some(index) = transparent else {
                        return Ok(None);
                    };
                    index
                } else if has_opaque {
                    self.nearest_opaque(pixel, transparent.is_some())
                } else {
                    return Ok(None);
                };
                indexed.push(index);
            }
        }
        Ok(Some(indexed))
    }

    /// Map RGBA pixels to palette indices.
    ///
    /// Returns (indexed_pixels, transparent_index).
    pub fn map_pixels(&self, pixels: &[Rgba]) -> (Vec<u8>, Option<u8>) {
        let transparent_index = self.find_transparent_index();
        let indexed = pixels
            .iter()
            .map(|&pixel| self.nearest_with_transparency(pixel, transparent_index))
            .collect();
        (indexed, transparent_index)
    }
}

impl fmt::Debug for Palette {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Palette")
            .field("len", &self.colors.len())
            .finish()
    }
}

impl Default for Palette {
    fn default() -> Self {
        Self::empty()
    }
}

/// Raw frame data as read from GIF (before compositing).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RawFrame {
    /// Frame index (0-based).
    pub index: usize,

    /// Left position on canvas.
    pub left: u16,

    /// Top position on canvas.
    pub top: u16,

    /// Frame width.
    pub width: u16,

    /// Frame height.
    pub height: u16,

    /// Delay in centiseconds (1/100th of a second).
    pub delay: u16,

    /// Disposal method for this frame.
    pub disposal: DisposalMethod,

    /// Transparent color index (if any).
    pub transparent: Option<u8>,

    /// Whether user input is required before continuing.
    pub needs_user_input: bool,

    /// Interlaced encoding.
    pub interlaced: bool,

    /// Local palette (if present, overrides global).
    pub palette: Option<Palette>,

    /// Indexed pixel data (one byte per pixel, referencing palette).
    pub pixels: Vec<u8>,
}

impl RawFrame {
    /// Get the pixel buffer size.
    pub fn buffer_size(&self) -> usize {
        self.width as usize * self.height as usize
    }
}

/// Composited frame with RGBA pixels.
///
/// This is the result of applying disposal methods and transparency
/// to produce the actual visible frame. Each frame is the full canvas
/// size with all previous frames' effects applied.
///
/// # Example
///
/// ```rust,ignore
/// while let Some(frame) = decoder.next_frame()? {
///     println!("Frame {}: {}x{}, {}ms delay",
///         frame.index,
///         frame.width,
///         frame.height,
///         frame.delay as u32 * 10);
///
///     // Access pixel at (x, y)
///     if let Some(pixel) = frame.get_pixel(0, 0) {
///         println!("Top-left: rgba({}, {}, {}, {})",
///             pixel.r, pixel.g, pixel.b, pixel.a);
///     }
///
///     // Get raw bytes for image libraries
///     let bytes: &[u8] = frame.as_bytes();
/// }
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ComposedFrame {
    /// Frame index (0-based).
    pub index: usize,

    /// Canvas width.
    pub width: u16,

    /// Canvas height.
    pub height: u16,

    /// Delay in centiseconds (1/100th of a second).
    pub delay: u16,

    /// RGBA pixel data (4 bytes per pixel).
    pub pixels: Vec<Rgba>,

    /// The effective palette used for this frame.
    ///
    /// This is either the frame's local palette (if present) or the global palette.
    /// Useful for pass-through encoding where you want to preserve the original
    /// palette after processing (e.g., resizing) the RGBA pixels.
    pub palette: Option<Palette>,
}

impl ComposedFrame {
    /// Create a new composed frame.
    pub fn new(index: usize, width: u16, height: u16, delay: u16, pixels: Vec<Rgba>) -> Self {
        Self {
            index,
            width,
            height,
            delay,
            pixels,
            palette: None,
        }
    }

    /// Create a new composed frame with an explicit palette.
    ///
    /// Use this when you want to preserve the original palette for pass-through encoding.
    pub fn with_palette(
        index: usize,
        width: u16,
        height: u16,
        delay: u16,
        pixels: Vec<Rgba>,
        palette: Palette,
    ) -> Self {
        Self {
            index,
            width,
            height,
            delay,
            pixels,
            palette: Some(palette),
        }
    }

    /// Get the expected pixel count.
    pub fn pixel_count(&self) -> usize {
        self.width as usize * self.height as usize
    }

    /// Get a pixel at (x, y).
    pub fn get_pixel(&self, x: u16, y: u16) -> Option<Rgba> {
        if x < self.width && y < self.height {
            let idx = y as usize * self.width as usize + x as usize;
            self.pixels.get(idx).copied()
        } else {
            None
        }
    }

    /// Get the pixel data as raw RGBA bytes.
    pub fn as_bytes(&self) -> &[u8] {
        bytemuck::cast_slice(&self.pixels)
    }

    /// Convert to imgref `ImgVec<RGBA8>`.
    #[cfg(feature = "imgref-interop")]
    pub fn into_imgvec(self) -> imgref::ImgVec<rgb::RGBA8> {
        let rgba8_pixels: Vec<rgb::RGBA8> = self
            .pixels
            .into_iter()
            .map(|p| rgb::RGBA8::new(p.r, p.g, p.b, p.a))
            .collect();
        imgref::ImgVec::new(rgba8_pixels, self.width as usize, self.height as usize)
    }

    /// Get an imgref ImgRef view of the pixels.
    ///
    /// Note: This copies the pixel data to convert from Rgba to RGBA8.
    /// For zero-copy access, use `as_bytes()` instead.
    #[cfg(feature = "imgref-interop")]
    pub fn as_imgref(&self) -> imgref::ImgVec<rgb::RGBA8> {
        let rgba8_pixels: Vec<rgb::RGBA8> = self
            .pixels
            .iter()
            .map(|p| rgb::RGBA8::new(p.r, p.g, p.b, p.a))
            .collect();
        imgref::ImgVec::new(rgba8_pixels, self.width as usize, self.height as usize)
    }
}

/// Create a ComposedFrame from imgref ImgVec.
#[cfg(feature = "imgref-interop")]
impl From<(usize, u16, imgref::ImgVec<rgb::RGBA8>)> for ComposedFrame {
    fn from((index, delay, img): (usize, u16, imgref::ImgVec<rgb::RGBA8>)) -> Self {
        let width = img.width() as u16;
        let height = img.height() as u16;
        let pixels: Vec<Rgba> = img.pixels().map(Rgba::from).collect();
        Self {
            index,
            width,
            height,
            delay,
            pixels,
            palette: None,
        }
    }
}

/// Metadata about a GIF file.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Metadata {
    /// Canvas width.
    pub width: u16,

    /// Canvas height.
    pub height: u16,

    /// Global color palette (if present).
    pub global_palette: Option<Palette>,

    /// Background color index (if global palette exists).
    pub background_color_index: Option<u8>,

    /// Repeat/loop behavior.
    pub repeat: Repeat,

    /// Total number of frames.
    pub frame_count: usize,

    /// Complete comment extensions decoded as UTF-8 with replacement for invalid bytes.
    pub comments: Vec<String>,

    /// Pixel aspect ratio from the logical screen descriptor.
    ///
    /// If the raw byte in the header is non-zero, the aspect ratio is
    /// `(byte + 15) / 64`. A value of `None` means square pixels (raw byte was 0).
    ///
    /// In practice, nearly all GIF files use square pixels (byte = 0).
    pub pixel_aspect_ratio: Option<f32>,
}

impl Metadata {
    /// Get the background color.
    pub fn background_color(&self) -> Rgba {
        match (self.background_color_index, &self.global_palette) {
            (Some(idx), Some(palette)) => palette.get_or_transparent(idx),
            _ => Rgba::TRANSPARENT,
        }
    }

    /// Calculate total animation duration in centiseconds.
    pub fn total_duration_centiseconds(&self, frames: &[impl AsRef<RawFrame>]) -> u64 {
        frames.iter().map(|f| f.as_ref().delay as u64).sum()
    }
}

/// Frame input for encoding.
///
/// Pixels describe a complete displayed canvas. Transparent pixels clear prior
/// content; composite overlays onto a full canvas before submission. The encoder
/// retains one canvas of lookahead to choose disposal.
///
/// # Example
///
/// ```rust
/// use zengif::{FrameInput, Rgba};
///
/// let width: u16 = 100;
/// let height: u16 = 100;
///
/// // Create a red frame (500ms delay = 50 centiseconds)
/// let red_pixels: Vec<Rgba> = (0..width as usize * height as usize)
///     .map(|_| Rgba::rgb(255, 0, 0))
///     .collect();
///
/// let frame = FrameInput::new(width, height, 50, red_pixels);
///
/// // Or from raw bytes
/// let bytes = vec![255u8, 0, 0, 255].repeat(width as usize * height as usize);
/// let frame = FrameInput::from_bytes(width, height, 50, &bytes);
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FrameInput {
    /// Frame delay in centiseconds.
    pub delay: u16,

    /// RGBA pixel data.
    pub pixels: Vec<Rgba>,

    /// Frame width (must match encoder canvas).
    pub width: u16,

    /// Frame height (must match encoder canvas).
    pub height: u16,

    /// Optional palette for this frame.
    ///
    /// When provided, RGBA pixels are mapped to the nearest palette color
    /// instead of being quantized. This is useful for:
    /// - Pass-through resizing (preserving original palettes after resize)
    /// - Round-trip encoding with known palettes
    /// - Avoiding quantization overhead when palette is already known
    ///
    /// If None, the encoder will quantize the frame (or use global palette).
    pub palette: Option<Palette>,
}

impl FrameInput {
    /// Create a new frame input.
    pub fn new(width: u16, height: u16, delay: u16, pixels: Vec<Rgba>) -> Self {
        Self {
            delay,
            pixels,
            width,
            height,
            palette: None,
        }
    }

    /// Create a new frame input with a specific palette.
    ///
    /// When a palette is provided, RGBA pixels are mapped to the nearest
    /// palette color instead of being quantized. This is useful for
    /// pass-through encoding where you want to preserve the original palette.
    pub fn with_palette(
        width: u16,
        height: u16,
        delay: u16,
        pixels: Vec<Rgba>,
        palette: Palette,
    ) -> Self {
        Self {
            delay,
            pixels,
            width,
            height,
            palette: Some(palette),
        }
    }

    /// Create from raw RGBA bytes.
    pub fn from_bytes(width: u16, height: u16, delay: u16, bytes: &[u8]) -> Self {
        let pixels = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| Rgba::new(c[0], c[1], c[2], c[3]))
            .collect();
        Self {
            delay,
            pixels,
            width,
            height,
            palette: None,
        }
    }

    /// Create from imgref `ImgVec<RGBA8>`.
    #[cfg(feature = "imgref-interop")]
    pub fn from_imgvec(delay: u16, img: imgref::ImgVec<rgb::RGBA8>) -> Self {
        let width = img.width() as u16;
        let height = img.height() as u16;
        let pixels: Vec<Rgba> = img.pixels().map(Rgba::from).collect();
        Self {
            delay,
            pixels,
            width,
            height,
            palette: None,
        }
    }

    /// Create from imgref `ImgRef<RGBA8>` (copies pixels).
    #[cfg(feature = "imgref-interop")]
    pub fn from_imgref(delay: u16, img: imgref::ImgRef<'_, rgb::RGBA8>) -> Self {
        let width = img.width() as u16;
        let height = img.height() as u16;
        let pixels: Vec<Rgba> = img.pixels().map(Rgba::from).collect();
        Self {
            delay,
            pixels,
            width,
            height,
            palette: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(feature = "std"))]
    use alloc::vec;

    #[cfg(feature = "rgb-interop")]
    #[test]
    fn rgb_interop_preserves_channels_and_discards_only_explicit_rgb_alpha() {
        let p = Rgba::new(9, 17, 41, 127);
        assert_eq!(rgb::RGBA8::from(p), rgb::RGBA8::new(9, 17, 41, 127));
        assert_eq!(Rgba::from(rgb::RGBA8::from(p)), p);
        assert_eq!(rgb::RGB8::from(p), rgb::RGB8::new(9, 17, 41));
        assert_eq!(Rgba::from(rgb::RGB8::from(p)), Rgba::rgb(9, 17, 41));
    }

    #[cfg(feature = "imgref-interop")]
    #[test]
    fn imgref_conversions_only_copy_visible_pixels() {
        let expected = vec![
            Rgba::BLACK,
            Rgba::TRANSPARENT,
            Rgba::new(1, 2, 3, 127),
            Rgba::WHITE,
        ];
        let mut storage: Vec<_> = expected.iter().copied().map(rgb::RGBA8::from).collect();
        storage.insert(2, rgb::RGBA8::new(0, 255, 0, 255));
        let img = imgref::ImgVec::new_stride(storage, 2, 2, 3);
        assert_eq!(FrameInput::from_imgref(8, img.as_ref()).pixels, expected);
        assert_eq!(FrameInput::from_imgvec(8, img.clone()).pixels, expected);
        let composed = ComposedFrame::from((1, 8, img));
        assert_eq!(composed.pixels, expected);
        assert_eq!(
            composed.as_imgref().buf(),
            composed.clone().into_imgvec().buf()
        );
        assert_eq!(
            FrameInput::from_imgvec(8, composed.into_imgvec()).pixels,
            expected
        );
    }

    #[test]
    fn rgba_basics() {
        let pixel = Rgba::rgb(255, 128, 64);
        assert!(pixel.is_opaque());
        assert!(!pixel.is_transparent());

        let transparent = Rgba::TRANSPARENT;
        assert!(transparent.is_transparent());
        assert!(!transparent.is_opaque());
    }

    #[test]
    fn disposal_from_raw() {
        assert_eq!(DisposalMethod::from_raw(0), DisposalMethod::Unspecified);
        assert_eq!(DisposalMethod::from_raw(1), DisposalMethod::Keep);
        assert_eq!(DisposalMethod::from_raw(2), DisposalMethod::Background);
        assert_eq!(DisposalMethod::from_raw(3), DisposalMethod::Previous);
        assert_eq!(DisposalMethod::from_raw(7), DisposalMethod::Keep);
    }

    #[test]
    fn palette_from_rgb() {
        let bytes = [255, 0, 0, 0, 255, 0, 0, 0, 255];
        let palette = Palette::from_rgb_bytes(&bytes);
        assert_eq!(palette.len(), 3);
        assert_eq!(palette.get(0), Some(Rgba::rgb(255, 0, 0)));
        assert_eq!(palette.get(1), Some(Rgba::rgb(0, 255, 0)));
        assert_eq!(palette.get(2), Some(Rgba::rgb(0, 0, 255)));
    }

    #[cfg(feature = "std")]
    #[test]
    fn repeat_conversion() {
        assert_eq!(Repeat::from_gif(gif::Repeat::Infinite), Repeat::Infinite);
        assert_eq!(Repeat::from_gif(gif::Repeat::Finite(0)), Repeat::Once);
        assert_eq!(Repeat::from_gif(gif::Repeat::Finite(5)), Repeat::Count(5));
    }

    #[test]
    fn composed_frame_get_pixel() {
        let pixels = vec![
            Rgba::rgb(255, 0, 0),
            Rgba::rgb(0, 255, 0),
            Rgba::rgb(0, 0, 255),
            Rgba::rgb(255, 255, 255),
        ];
        let frame = ComposedFrame::new(0, 2, 2, 10, pixels);

        assert_eq!(frame.get_pixel(0, 0), Some(Rgba::rgb(255, 0, 0)));
        assert_eq!(frame.get_pixel(1, 0), Some(Rgba::rgb(0, 255, 0)));
        assert_eq!(frame.get_pixel(0, 1), Some(Rgba::rgb(0, 0, 255)));
        assert_eq!(frame.get_pixel(1, 1), Some(Rgba::rgb(255, 255, 255)));
        assert_eq!(frame.get_pixel(2, 2), None);
    }
}
