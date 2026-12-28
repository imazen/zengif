//! Screen compositing for GIF animation.
//!
//! The screen maintains the canvas state and applies disposal methods
//! to produce correctly composited frames.

#[cfg(not(feature = "std"))]
use alloc::vec::Vec;

use whereat::at;

use crate::disposal::Disposal;
use crate::error::{GifError, Result};
use crate::limits::Limits;
use crate::stats::Stats;
use crate::types::{ComposedFrame, FrameStep, Palette, PaletteRef, RawFrameRef, Rgba};

pub(crate) fn frame_overhangs(
    (screen_width, screen_height): (u16, u16),
    (left, top): (u16, u16),
    (width, height): (u16, u16),
) -> bool {
    u32::from(left) + u32::from(width) > u32::from(screen_width)
        || u32::from(top) + u32::from(height) > u32::from(screen_height)
}

/// Dev-only access to the palette-expansion kernels, for
/// `benches/expand_palette.rs`.
///
/// NOT public API. These are the hot loops of frame compositing (one call per
/// row per frame) and were never measured; they are a 256-entry LUT gather,
/// which AArch64 cannot vectorize (it has no gather instruction), so the
/// "lets LLVM unroll or vectorize the inner loop" claim on `expand_palette_row`
/// needed checking rather than trusting.
#[doc(hidden)]
pub mod __bench_expand {
    use crate::types::Rgba;

    pub fn opaque(canvas: &mut [Rgba], indices: &[u8], lut: &[Rgba; 256]) {
        super::expand_palette_row(canvas, indices, lut);
    }

    pub fn transparent(canvas: &mut [Rgba], indices: &[u8], lut: &[Rgba; 256], t: u8) {
        super::expand_palette_row_transparent(canvas, indices, lut, t);
    }
}

/// Expand palette indices to RGBA pixels (no transparency).
///
/// Uses fixed-size 16-pixel chunks so LLVM can prove all LUT indices
/// are in-bounds (u8 → `[Rgba; 256]`) and all array accesses are safe.
/// This eliminates per-pixel bounds checks and lets LLVM unroll the
/// inner loop.
///
/// It does NOT vectorize, and cannot: the body is a 256-entry LUT gather,
/// and AArch64 has no gather instruction (x86 has one, but it is slower than
/// scalar loads for 8-bit indices). Measured on aarch64 at 8.6-11.5 GB/s of
/// output — about one pixel per cycle, i.e. already at the scalar load/store
/// limit. See `benchmarks/palette_expand_2026-07-28.md`; do not "optimize"
/// this by restructuring the scalar loop, there is nothing left there.
///
/// A NEON table-lookup path was prototyped and MEASURED AND REJECTED. It wins
/// only on tiny palettes and is catastrophic on the common case:
/// 16 colors 3.59x faster (`vqtbl1q_u8`), 64 colors only 1.32x
/// (`vqtbl4q_u8`), and **256 colors 0.21x — five times SLOWER** than this
/// scalar loop. Above 64 entries the lookup needs four `vqtbl4q_u8` plus ORs
/// per channel, and 16 table registers per channel across 4 channels exceeds
/// the 32-register NEON file, so the tables reload every iteration. Most
/// real-world GIFs use more than 64 colors, so this loop is the right
/// implementation. Do not re-attempt it; see
/// `benchmarks/palette_expand_2026-07-28.md` for the numbers.
#[inline(never)]
fn expand_palette_row(canvas: &mut [Rgba], indices: &[u8], lut: &[Rgba; 256]) {
    let len = canvas.len().min(indices.len());
    let (canvas_main, canvas_tail) = canvas[..len].split_at_mut(len / 16 * 16);
    let (idx_main, idx_tail) = indices[..len].split_at(len / 16 * 16);

    for (out, inp) in canvas_main
        .as_chunks_mut::<16>()
        .0
        .iter_mut()
        .zip(idx_main.as_chunks::<16>().0.iter())
    {
        for i in 0..16 {
            out[i] = lut[inp[i] as usize];
        }
    }
    for (o, &idx) in canvas_tail.iter_mut().zip(idx_tail.iter()) {
        *o = lut[idx as usize];
    }
}

/// Expand palette indices to RGBA pixels, skipping transparent index.
///
/// Same chunked approach as `expand_palette_row` but with a conditional
/// store — only non-transparent indices update the canvas. That conditional
/// costs a measured 4-11% over the opaque path (see the benchmark note); the
/// same non-vectorizability caveat applies.
#[inline(never)]
fn expand_palette_row_transparent(
    canvas: &mut [Rgba],
    indices: &[u8],
    lut: &[Rgba; 256],
    transparent_idx: u8,
) {
    let len = canvas.len().min(indices.len());
    let (canvas_main, canvas_tail) = canvas[..len].split_at_mut(len / 16 * 16);
    let (idx_main, idx_tail) = indices[..len].split_at(len / 16 * 16);

    for (out, inp) in canvas_main
        .as_chunks_mut::<16>()
        .0
        .iter_mut()
        .zip(idx_main.as_chunks::<16>().0.iter())
    {
        for i in 0..16 {
            if inp[i] != transparent_idx {
                out[i] = lut[inp[i] as usize];
            }
        }
    }
    for (o, &idx) in canvas_tail.iter_mut().zip(idx_tail.iter()) {
        if idx != transparent_idx {
            *o = lut[idx as usize];
        }
    }
}

/// GIF compositing screen.
///
/// Maintains the canvas state and applies frames with proper
/// disposal method handling to produce composited output.
#[non_exhaustive]
pub struct Screen {
    /// Canvas width.
    width: u16,

    /// Canvas height.
    height: u16,

    /// Current canvas pixels (RGBA).
    canvas: Option<zenpixels::PixelBuf>,

    /// Global palette (if any).
    global_palette: Option<Palette>,

    /// Background color.
    background: Rgba,

    /// Pending disposal from last frame.
    disposal: Disposal,

    /// Internal memory tracker for standalone `Screen` callers.
    owned_stats: Stats,

    /// Canvas allocation size in bytes.
    canvas_bytes: usize,
}

// The canvas is always created here with owned storage. Shared access only
// lends immutable pixels; mutation requires &mut Screen.
impl core::panic::UnwindSafe for Screen {}
impl core::panic::RefUnwindSafe for Screen {}

impl Screen {
    /// Bytes the RGBA canvas of a `width`×`height` screen charges against
    /// `Limits::max_memory` (the structural inventory reuses it).
    pub(crate) fn canvas_bytes_for(width: u16, height: u16) -> usize {
        width as usize * height as usize * core::mem::size_of::<Rgba>()
    }

    /// Create a new screen with the given dimensions.
    pub fn new(
        width: u16,
        height: u16,
        global_palette: Option<Palette>,
        background_index: Option<u8>,
        limits: &Limits,
    ) -> Result<Self> {
        let owned_stats = Stats::new();
        let mut screen = Self::new_with_stats(
            width,
            height,
            global_palette,
            background_index,
            &owned_stats,
            limits,
        )?;
        screen.owned_stats = owned_stats;
        Ok(screen)
    }

    pub(crate) fn new_with_stats(
        width: u16,
        height: u16,
        global_palette: Option<Palette>,
        background_index: Option<u8>,
        stats: &Stats,
        limits: &Limits,
    ) -> Result<Self> {
        // Validate dimensions first
        limits.check_dimensions(width, height)?;

        let pixel_count = width as usize * height as usize;
        let canvas_bytes = Self::canvas_bytes_for(width, height);

        let _ = background_index;
        let background = Rgba::TRANSPARENT;

        let pixels = crate::alloc_util::alloc_filled(
            limits.alloc_pref,
            true,
            pixel_count,
            background,
            stats,
            limits,
        )?;

        Ok(Self {
            width,
            height,
            canvas: Some(
                zenpixels::PixelBuf::from_pod_bytes(
                    pixels,
                    width.into(),
                    height.into(),
                    zenpixels::PixelFormat::RGBA8_SRGB,
                )
                .expect("validated dimensions match the packed RGBA allocation"),
            ),
            global_palette,
            background,
            disposal: Disposal::default(),
            owned_stats: Stats::new(),
            canvas_bytes,
        })
    }

    /// Whether the compositing canvas has been moved out by
    /// [`Screen::process_frame_take`].
    ///
    /// A screen in this state can no longer composite: the buffer that held the
    /// previous frame's pixels — which disposal and transparency both read — now
    /// belongs to the caller.
    pub fn is_canvas_taken(&self) -> bool {
        self.canvas.is_none()
    }

    /// Get canvas width.
    pub fn width(&self) -> u16 {
        self.width
    }

    /// Get canvas height.
    pub fn height(&self) -> u16 {
        self.height
    }

    /// Get the current canvas pixels.
    pub fn pixels(&self) -> &[Rgba] {
        self.canvas.as_ref().map_or(&[], |canvas| {
            canvas
                .as_contiguous_transmute()
                .expect("packed RGBA canvas")
        })
    }

    pub(crate) fn canvas_view(&self) -> zenpixels::PixelView<'_> {
        self.canvas.as_ref().expect("canvas is present").as_view()
    }

    pub(crate) fn copy_canvas(&self) -> Result<zenpixels::PixelBuf> {
        self.canvas
            .as_ref()
            .expect("canvas is present")
            .try_clone()
            .map_err(|_| {
                at!(GifError::AllocationFailed {
                    requested: self.canvas_bytes as u64
                })
            })
    }

    pub(crate) fn take_canvas(&mut self, stats: &Stats) -> zenpixels::PixelBuf {
        let pixels = self.canvas.take().expect("canvas is present");
        stats.track_dealloc(self.canvas_bytes);
        pixels
    }

    /// Get the global palette.
    pub fn global_palette(&self) -> Option<PaletteRef<'_>> {
        self.global_palette.as_ref().map(Palette::as_ref)
    }

    /// Get the background color.
    pub fn background(&self) -> Rgba {
        self.background
    }

    /// Process a raw frame without returning composed pixels.
    ///
    /// Use `pixels()` to access the composed canvas after calling this.
    /// Returns [`FrameStep`] (index and delay) on success.
    pub fn process_frame_in_place(
        &mut self,
        frame: RawFrameRef<'_>,
        limits: &Limits,
    ) -> Result<FrameStep> {
        // Use a local reference split so we can borrow `self.owned_stats` cleanly.
        let owned = core::mem::take(&mut self.owned_stats);
        let res = self.process_frame_in_place_with_stats(frame, &owned, limits);
        self.owned_stats = owned;
        res
    }

    pub(crate) fn process_frame_in_place_with_stats(
        &mut self,
        frame: RawFrameRef<'_>,
        stats: &Stats,
        limits: &Limits,
    ) -> Result<FrameStep> {
        if self.is_canvas_taken() {
            return Err(at!(GifError::InvalidDecoderState {
                message: "the compositing canvas was moved out by \
                          process_frame_take / next_frame_take, which are \
                          single-frame zero-copy entry points; use next_frame \
                          or with_next_frame to iterate a multi-frame GIF",
            }));
        }

        let lut: [Rgba; 256] = frame
            .local_palette
            .or_else(|| self.global_palette.as_ref().map(Palette::as_ref))
            .map(PaletteRef::lookup_table)
            .unwrap_or([Rgba::TRANSPARENT; 256]);

        let (left, top, width, height) =
            self.clip_frame_bounds(frame.left, frame.top, frame.width, frame.height);

        let mut view = self
            .canvas
            .as_mut()
            .expect("canvas is present")
            .as_view_mut();
        let canvas = view
            .as_contiguous_transmute_mut::<Rgba>()
            .expect("packed RGBA canvas");
        self.disposal
            .apply(canvas, self.width, self.background, stats);

        self.disposal = Disposal::new(
            frame.disposal,
            left,
            top,
            width,
            height,
            canvas,
            self.width,
            stats,
            limits,
        )?;

        if width > 0 && height > 0 && !frame.indices.is_empty() {
            let frame_x_offset = (left - frame.left) as usize;
            let frame_y_offset = (top - frame.top) as usize;
            let canvas_stride = self.width as usize;
            let frame_stride = frame.width as usize;
            let row_width = width as usize;

            if let Some(transparent_idx) = frame.transparent_index {
                for y in 0..height as usize {
                    let canvas_row_start = (top as usize + y) * canvas_stride + left as usize;
                    let frame_row_start = (frame_y_offset + y) * frame_stride + frame_x_offset;

                    let frame_row_end = (frame_row_start + row_width).min(frame.indices.len());
                    if frame_row_start >= frame.indices.len() {
                        continue;
                    }
                    let frame_row = &frame.indices[frame_row_start..frame_row_end];
                    let canvas_row =
                        &mut canvas[canvas_row_start..canvas_row_start + frame_row.len()];

                    expand_palette_row_transparent(canvas_row, frame_row, &lut, transparent_idx);
                }
            } else {
                for y in 0..height as usize {
                    let canvas_row_start = (top as usize + y) * canvas_stride + left as usize;
                    let frame_row_start = (frame_y_offset + y) * frame_stride + frame_x_offset;

                    let frame_row_end = (frame_row_start + row_width).min(frame.indices.len());
                    if frame_row_start >= frame.indices.len() {
                        continue;
                    }
                    let frame_row = &frame.indices[frame_row_start..frame_row_end];
                    let canvas_row =
                        &mut canvas[canvas_row_start..canvas_row_start + frame_row.len()];

                    expand_palette_row(canvas_row, frame_row, &lut);
                }
            }
        }

        Ok(FrameStep {
            index: frame.index,
            delay: frame.delay,
        })
    }

    /// Process a raw frame and return a copied composited [`ComposedFrame`].
    pub fn process_frame(
        &mut self,
        frame: RawFrameRef<'_>,
        limits: &Limits,
    ) -> Result<ComposedFrame> {
        let owned = core::mem::take(&mut self.owned_stats);
        let res = (|| {
            let step = self.process_frame_in_place_with_stats(frame, &owned, limits)?;
            let pal = frame.local_palette.map(PaletteRef::to_owned);
            self.copy_composed(step.index(), step.delay(), pal.as_ref(), &owned, limits)
        })();
        self.owned_stats = owned;
        res
    }

    pub(crate) fn copy_composed(
        &self,
        index: usize,
        delay: u16,
        palette: Option<&Palette>,
        stats: &Stats,
        limits: &Limits,
    ) -> Result<ComposedFrame> {
        let composed_bytes = core::mem::size_of_val(self.pixels());
        stats.try_alloc(composed_bytes, limits)?;

        let mut composed_pixels = Vec::new();
        if crate::alloc_util::resolve_fallible(limits.alloc_pref, true) {
            if composed_pixels.try_reserve(self.pixels().len()).is_err() {
                stats.track_dealloc(composed_bytes);
                return Err(whereat::at!(crate::error::GifError::AllocationFailed {
                    requested: composed_bytes as u64
                }));
            }
        } else {
            composed_pixels.reserve(self.pixels().len());
        }
        composed_pixels.extend_from_slice(self.pixels());

        let effective_palette = palette.or(self.global_palette.as_ref()).cloned();
        let pixel_buf = zenpixels::PixelBuf::from_pod_bytes(
            composed_pixels,
            self.width.into(),
            self.height.into(),
            zenpixels::PixelFormat::RGBA8_SRGB,
        )
        .expect("validated dimensions match the packed RGBA allocation");

        let composed = ComposedFrame::from_pixel_buf(
            index,
            self.width,
            self.height,
            delay,
            pixel_buf,
            effective_palette,
        );

        stats.track_dealloc(composed_bytes);

        Ok(composed)
    }

    /// Process a raw frame and return the composited result by taking the canvas zero-copy.
    pub fn process_frame_take(
        &mut self,
        frame: RawFrameRef<'_>,
        limits: &Limits,
    ) -> Result<ComposedFrame> {
        let owned = core::mem::take(&mut self.owned_stats);
        let res = (|| {
            let step = self.process_frame_in_place_with_stats(frame, &owned, limits)?;
            let pal = frame.local_palette.map(PaletteRef::to_owned);
            Ok(self.take_composed(step.index(), step.delay(), pal.as_ref(), &owned))
        })();
        self.owned_stats = owned;
        res
    }

    pub(crate) fn take_composed(
        &mut self,
        index: usize,
        delay: u16,
        palette: Option<&Palette>,
        stats: &Stats,
    ) -> ComposedFrame {
        let pixel_buf = self.take_canvas(stats);
        let effective_palette = palette.or(self.global_palette.as_ref()).cloned();
        ComposedFrame::from_pixel_buf(
            index,
            self.width,
            self.height,
            delay,
            pixel_buf,
            effective_palette,
        )
    }

    /// Clip frame bounds to canvas.
    ///
    /// Returns (left, top, width, height) clipped to canvas bounds.
    fn clip_frame_bounds(
        &self,
        left: u16,
        top: u16,
        width: u16,
        height: u16,
    ) -> (u16, u16, u16, u16) {
        // Clip left edge
        let clipped_left = left.min(self.width);

        // Clip top edge
        let clipped_top = top.min(self.height);

        // Clip right edge (width)
        let max_width = self.width.saturating_sub(clipped_left);
        let clipped_width = width.min(max_width);

        // Clip bottom edge (height)
        let max_height = self.height.saturating_sub(clipped_top);
        let clipped_height = height.min(max_height);

        (clipped_left, clipped_top, clipped_width, clipped_height)
    }

    /// Reset the screen to initial state.
    pub fn reset(&mut self) {
        if let Some(canvas) = self.canvas.as_mut() {
            canvas
                .as_view_mut()
                .as_contiguous_transmute_mut::<Rgba>()
                .expect("packed RGBA canvas")
                .fill(self.background);
        }
        self.disposal = Disposal::default();
    }

    /// Get memory usage of the screen.
    pub fn memory_usage(&self) -> usize {
        self.canvas_bytes + self.disposal.memory_usage()
    }
}

/// Builder for creating a Screen.
#[non_exhaustive]
pub struct ScreenBuilder {
    width: u16,
    height: u16,
    global_palette: Option<Palette>,
    background_index: Option<u8>,
}

impl ScreenBuilder {
    /// Create a new screen builder with explicit dimensions.
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            global_palette: None,
            background_index: None,
        }
    }

    /// Set the global palette.
    #[must_use]
    pub fn with_global_palette(mut self, palette: Palette) -> Self {
        self.global_palette = Some(palette);
        self
    }

    /// Set the background color index.
    #[must_use]
    pub fn with_background_index(mut self, index: u8) -> Self {
        self.background_index = Some(index);
        self
    }

    /// Build the screen.
    pub fn build(self, limits: &Limits) -> Result<Screen> {
        Screen::new(
            self.width,
            self.height,
            self.global_palette,
            self.background_index,
            limits,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::DisposalMethod;
    #[cfg(not(feature = "std"))]
    use alloc::vec;

    fn make_palette() -> Palette {
        Palette::new(vec![
            [255, 0, 0],   // 0: red
            [0, 255, 0],   // 1: green
            [0, 0, 255],   // 2: blue
            [255, 255, 0], // 3: yellow
        ])
        .unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    fn make_raw_frame<'a>(
        index: usize,
        left: u16,
        top: u16,
        width: u16,
        height: u16,
        indices: &'a [u8],
        disposal: DisposalMethod,
        transparent_index: Option<u8>,
    ) -> RawFrameRef<'a> {
        RawFrameRef {
            index,
            left,
            top,
            width,
            height,
            delay: 10,
            disposal,
            transparent_index,
            needs_user_input: false,
            interlaced: false,
            local_palette: None,
            indices,
        }
    }

    #[test]
    fn screen_creation() {
        let limits = Limits::none();
        let screen = Screen::new(4, 4, Some(make_palette()), Some(0), &limits).unwrap();
        assert_eq!(screen.width(), 4);
        assert_eq!(screen.height(), 4);
        assert_eq!(screen.pixels()[0], Rgba::TRANSPARENT);
    }

    #[test]
    fn process_simple_frame() {
        let limits = Limits::none();
        let mut screen = Screen::new(4, 4, Some(make_palette()), None, &limits).unwrap();
        let buf = vec![0u8; 16];
        let frame = make_raw_frame(0, 0, 0, 4, 4, &buf, DisposalMethod::Keep, None);
        let composed = screen.process_frame(frame, &limits).unwrap();
        assert_eq!(composed.width(), 4);
        assert_eq!(composed.height(), 4);
        assert_eq!(composed.as_rgba().len(), 16);
        for pixel in composed.as_rgba() {
            assert_eq!(*pixel, Rgba::rgb(255, 0, 0));
        }
    }

    #[test]
    fn process_frame_with_transparency() {
        let limits = Limits::none();
        let mut screen = Screen::new(4, 4, Some(make_palette()), Some(1), &limits).unwrap();
        let buf = [0u8, 1, 1, 2];
        let frame = make_raw_frame(0, 1, 1, 2, 2, &buf, DisposalMethod::Keep, Some(1));
        let composed = screen.process_frame(frame, &limits).unwrap();
        assert_eq!(composed.as_rgba()[5], Rgba::rgb(255, 0, 0));
        assert_eq!(composed.as_rgba()[6], Rgba::TRANSPARENT);
        assert_eq!(composed.as_rgba()[9], Rgba::TRANSPARENT);
        assert_eq!(composed.as_rgba()[10], Rgba::rgb(0, 0, 255));
    }

    #[test]
    fn disposal_background_sequence() {
        let limits = Limits::none();
        let mut screen = Screen::new(4, 4, Some(make_palette()), Some(1), &limits).unwrap();
        let buf1 = [0u8; 4];
        let frame1 = make_raw_frame(0, 1, 1, 2, 2, &buf1, DisposalMethod::Background, None);
        let _ = screen.process_frame(frame1, &limits).unwrap();
        let buf2 = [2u8; 4];
        let frame2 = make_raw_frame(1, 0, 0, 2, 2, &buf2, DisposalMethod::Keep, None);
        let composed = screen.process_frame(frame2, &limits).unwrap();
        assert_eq!(composed.as_rgba()[6], Rgba::TRANSPARENT);
        assert_eq!(composed.as_rgba()[9], Rgba::TRANSPARENT);
        assert_eq!(composed.as_rgba()[5], Rgba::rgb(0, 0, 255));
        assert_eq!(composed.as_rgba()[0], Rgba::rgb(0, 0, 255));
        assert_eq!(composed.as_rgba()[1], Rgba::rgb(0, 0, 255));
    }

    #[test]
    fn disposal_previous_sequence() {
        let limits = Limits::none();
        let mut screen = Screen::new(4, 4, Some(make_palette()), Some(1), &limits).unwrap();
        let b1 = [2u8; 4];
        let _ = screen
            .process_frame(
                make_raw_frame(0, 0, 0, 2, 2, &b1, DisposalMethod::Keep, None),
                &limits,
            )
            .unwrap();
        let b2 = [0u8; 4];
        let _ = screen
            .process_frame(
                make_raw_frame(1, 1, 1, 2, 2, &b2, DisposalMethod::Previous, None),
                &limits,
            )
            .unwrap();
        let b3 = [3u8; 1];
        let composed = screen
            .process_frame(
                make_raw_frame(2, 3, 3, 1, 1, &b3, DisposalMethod::Keep, None),
                &limits,
            )
            .unwrap();
        assert_eq!(composed.as_rgba()[5], Rgba::rgb(0, 0, 255));
    }

    #[test]
    fn clip_oversized_frame() {
        let limits = Limits::none();
        let mut screen = Screen::new(4, 4, Some(make_palette()), None, &limits).unwrap();
        let buf = [0u8; 16];
        let frame = make_raw_frame(0, 2, 2, 4, 4, &buf, DisposalMethod::Keep, None);
        assert!(screen.process_frame(frame, &limits).is_ok());
    }
}
