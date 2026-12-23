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
use crate::types::{ComposedFrame, Palette, RawFrame, Rgba};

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

    /// Reference to stats for memory tracking.
    /// We store sizes but track via Stats passed to methods.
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
        stats: &Stats,
        limits: &Limits,
    ) -> Result<Self> {
        // Validate dimensions first
        limits.check_dimensions(width, height)?;

        let pixel_count = width as usize * height as usize;
        let canvas_bytes = Self::canvas_bytes_for(width, height);

        // Canvas is always initialized as transparent, matching browser behavior.
        // The GIF background color index is only used for "Restore to Background"
        // disposal, where we also use transparent (matching Chrome/Firefox).
        let _ = background_index; // Acknowledged but intentionally unused for init
        let background = Rgba::TRANSPARENT;

        // Initialize canvas with the background color. Sized from the
        // (untrusted) screen/frame dimensions → default fallible; honours an
        // explicit `Infallible` for trusted/benchmark paths. Memory tracking
        // (limit enforcement) is handled inside the helper.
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
    pub fn global_palette(&self) -> Option<&Palette> {
        self.global_palette.as_ref()
    }

    /// Get the background color.
    pub fn background(&self) -> Rgba {
        self.background
    }

    /// Process a raw frame without returning composed pixels.
    ///
    /// Use `pixels()` to access the composed canvas after calling this.
    /// This avoids the memcpy overhead of `process_frame` for streaming
    /// callers who don't need to keep frames in memory.
    ///
    /// Returns frame metadata (index, delay) on success.
    pub fn process_frame_in_place(
        &mut self,
        frame: &RawFrame,
        stats: &Stats,
        limits: &Limits,
    ) -> Result<(usize, u16)> {
        // 0. Refuse if the canvas was handed to a caller by
        //    `process_frame_take`. the canvas is absent in that state, so the
        //    blit below would slice an empty buffer and panic — and disposal
        //    would read a canvas that no longer holds the previous frame even if
        //    it did not. Every compositing entry point funnels through here, so
        //    this one guard covers `next_frame`, `next_frame_take` and
        //    `with_next_frame` alike.
        if self.is_canvas_taken() {
            return Err(at!(GifError::InvalidDecoderState {
                message: "the compositing canvas was moved out by \
                          process_frame_take / next_frame_take, which are \
                          single-frame zero-copy entry points; use next_frame \
                          or with_next_frame to iterate a multi-frame GIF",
            }));
        }

        // 2. Build a 256-entry palette lookup table for bounds-check-free indexing.
        // `Palette::lookup_table()` fills unused slots with TRANSPARENT so every
        // u8 index is valid — LLVM can prove `idx < 256` for a `[T; 256]` and
        // elide bounds checks entirely.
        let lut: [Rgba; 256] = frame
            .palette
            .as_ref()
            .or(self.global_palette.as_ref())
            .map(|p| p.lookup_table())
            .unwrap_or([Rgba::TRANSPARENT; 256]);

        // 3. Clip the frame to the canvas.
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

        // 4. Set up disposal for this frame (before blitting)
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

        // 5. Blit the frame onto the canvas
        if width > 0 && height > 0 && !frame.pixels.is_empty() {
            // Pre-compute offsets
            let frame_x_offset = (left - frame.left) as usize;
            let frame_y_offset = (top - frame.top) as usize;
            let canvas_stride = self.width as usize;
            let frame_stride = frame.width as usize;
            let row_width = width as usize;

            // Choose fast path based on transparency
            if let Some(transparent_idx) = frame.transparent {
                // Slow path: need to check transparency for each pixel
                for y in 0..height as usize {
                    let canvas_row_start = (top as usize + y) * canvas_stride + left as usize;
                    let frame_row_start = (frame_y_offset + y) * frame_stride + frame_x_offset;

                    // Get row slices (bounds-check once per row)
                    let frame_row_end = (frame_row_start + row_width).min(frame.pixels.len());
                    if frame_row_start >= frame.pixels.len() {
                        continue;
                    }
                    let frame_row = &frame.pixels[frame_row_start..frame_row_end];
                    let canvas_row =
                        &mut canvas[canvas_row_start..canvas_row_start + frame_row.len()];

                    expand_palette_row_transparent(canvas_row, frame_row, &lut, transparent_idx);
                }
            } else {
                // Fast path: no transparency check needed
                for y in 0..height as usize {
                    let canvas_row_start = (top as usize + y) * canvas_stride + left as usize;
                    let frame_row_start = (frame_y_offset + y) * frame_stride + frame_x_offset;

                    // Get row slices
                    let frame_row_end = (frame_row_start + row_width).min(frame.pixels.len());
                    if frame_row_start >= frame.pixels.len() {
                        continue;
                    }
                    let frame_row = &frame.pixels[frame_row_start..frame_row_end];
                    let canvas_row =
                        &mut canvas[canvas_row_start..canvas_row_start + frame_row.len()];

                    expand_palette_row(canvas_row, frame_row, &lut);
                }
            }
        }

        Ok((frame.index, frame.delay))
    }

    /// Process a raw frame and return the composited result.
    ///
    /// This applies the pending disposal from the previous frame,
    /// blits the new frame, and sets up disposal for the next frame.
    ///
    /// Note: This copies the entire canvas. For streaming use cases
    /// where frames don't need to be kept, use `process_frame_in_place`
    /// followed by `pixels()` to avoid the copy. For single-frame decode
    /// where the Screen will be dropped, use `process_frame_take` to move
    /// the canvas out without copying.
    pub fn process_frame(
        &mut self,
        frame: &RawFrame,
        stats: &Stats,
        limits: &Limits,
    ) -> Result<ComposedFrame> {
        // Process frame in place (does all the compositing work)
        let (index, delay) = self.process_frame_in_place(frame, stats, limits)?;
        self.copy_composed(index, delay, frame.palette.as_ref(), stats, limits)
    }

    pub(crate) fn copy_composed(
        &self,
        index: usize,
        delay: u16,
        palette: Option<&Palette>,
        stats: &Stats,
        limits: &Limits,
    ) -> Result<ComposedFrame> {
        // Create the composed frame (copy of current canvas). Sized from the
        // canvas (bounded by the validated screen dims, scales per frame) →
        // default fallible; an explicit `Infallible` reserves directly.
        let composed_bytes = core::mem::size_of_val(self.pixels());
        stats.try_alloc(composed_bytes, limits)?;

        let mut composed_pixels = Vec::new();
        if crate::alloc_util::resolve_fallible(limits.alloc_pref, true) {
            if composed_pixels.try_reserve(self.pixels().len()).is_err() {
                stats.track_dealloc(composed_bytes); // Undo tracking
                return Err(whereat::at!(crate::error::GifError::AllocationFailed {
                    requested: composed_bytes as u64
                }));
            }
        } else {
            composed_pixels.reserve(self.pixels().len());
        }
        composed_pixels.extend_from_slice(self.pixels());

        // Get effective palette (local if present, else global)
        let effective_palette = palette.or(self.global_palette.as_ref()).cloned();

        let composed = ComposedFrame {
            index,
            width: self.width,
            height: self.height,
            delay,
            pixels: composed_pixels,
            palette: effective_palette,
        };

        // Release the charge now that the frame belongs to the caller.
        //
        // `try_alloc` above is what enforces the cap: peak already records the
        // canvas plus this frame, so an individual frame too large for
        // `max_memory` is still refused. What must NOT happen is the charge
        // outliving the decoder's ownership — `ComposedFrame` is handed out by
        // value and has no `Drop` hook to release it, so leaving it charged made
        // tracked "current" memory climb by one canvas per frame and tripped
        // `max_memory` partway through a long animation (~frame 533 of an
        // 800×600 GIF) while real usage stayed at roughly 2× the canvas. It also
        // made `next_frame` and `with_next_frame` — which charges nothing —
        // enforce different effective caps on the same decoder.
        //
        // The decoder cannot know whether the caller retains the frame, so
        // `Stats` accounts for decoder-held memory; a caller that keeps frames
        // must budget for them itself.
        stats.track_dealloc(composed_bytes);

        Ok(composed)
    }

    /// Process a raw frame and return the composited result by taking
    /// the canvas pixels instead of cloning them.
    ///
    /// This is a zero-copy variant of `process_frame` that moves the
    /// internal pixel buffer out. After calling this, the screen's canvas
    /// is empty and the screen should not be used for further compositing.
    ///
    /// Use this for single-frame decode where the Screen will be dropped
    /// immediately after. For multi-frame animation, use `process_frame`
    /// which preserves the canvas for subsequent frames.
    pub fn process_frame_take(
        &mut self,
        frame: &RawFrame,
        stats: &Stats,
        limits: &Limits,
    ) -> Result<ComposedFrame> {
        // Process frame in place (does all the compositing work)
        let (index, delay) = self.process_frame_in_place(frame, stats, limits)?;
        Ok(self.take_composed(index, delay, frame.palette.as_ref(), stats))
    }

    pub(crate) fn take_composed(
        &mut self,
        index: usize,
        delay: u16,
        palette: Option<&Palette>,
        stats: &Stats,
    ) -> ComposedFrame {
        let composed_pixels = self
            .take_canvas(stats)
            .into_vec_zero_copy::<Rgba>()
            .unwrap_or_else(|_| unreachable!("canvas owns its original packed RGBA allocation"));

        // Get effective palette (local if present, else global)
        let effective_palette = palette.or(self.global_palette.as_ref()).cloned();

        ComposedFrame {
            index,
            width: self.width,
            height: self.height,
            delay,
            pixels: composed_pixels,
            palette: effective_palette,
        }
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
    pub fn reset(&mut self, _stats: &Stats) {
        // Fill with background (slice::fill is faster than per-pixel loop)
        if let Some(canvas) = self.canvas.as_mut() {
            canvas
                .as_view_mut()
                .as_contiguous_transmute_mut::<Rgba>()
                .expect("packed RGBA canvas")
                .fill(self.background);
        }

        // Clear pending disposal
        self.disposal = Disposal::default();
    }

    /// Get memory usage of the screen.
    pub fn memory_usage(&self) -> usize {
        self.canvas_bytes + self.disposal.memory_usage()
    }

    /// Track deallocation when screen is dropped.
    ///
    /// A screen whose canvas was moved out by [`Screen::process_frame_take`]
    /// released the charge at that point, so this is a no-op for it — calling
    /// both must not double-count the release.
    pub fn dealloc(&self, stats: &Stats) {
        if self.is_canvas_taken() {
            return;
        }
        stats.track_dealloc(self.canvas_bytes);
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
    pub fn global_palette(mut self, palette: Palette) -> Self {
        self.global_palette = Some(palette);
        self
    }

    /// Set the background color index.
    pub fn background_index(mut self, index: u8) -> Self {
        self.background_index = Some(index);
        self
    }

    /// Build the screen.
    pub fn build(self, stats: &Stats, limits: &Limits) -> Result<Screen> {
        Screen::new(
            self.width,
            self.height,
            self.global_palette,
            self.background_index,
            stats,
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
        Palette::from_rgba(vec![
            Rgba::rgb(255, 0, 0),   // 0: red
            Rgba::rgb(0, 255, 0),   // 1: green
            Rgba::rgb(0, 0, 255),   // 2: blue
            Rgba::rgb(255, 255, 0), // 3: yellow
        ])
    }

    #[allow(clippy::too_many_arguments)]
    fn make_raw_frame(
        index: usize,
        left: u16,
        top: u16,
        width: u16,
        height: u16,
        pixels: Vec<u8>,
        disposal: DisposalMethod,
        transparent: Option<u8>,
    ) -> RawFrame {
        RawFrame {
            index,
            left,
            top,
            width,
            height,
            delay: 10,
            disposal,
            transparent,
            needs_user_input: false,
            interlaced: false,
            palette: None,
            pixels,
        }
    }

    #[test]
    fn screen_creation() {
        let stats = Stats::new();
        let limits = Limits::none();

        let screen = Screen::new(4, 4, Some(make_palette()), Some(0), &stats, &limits).unwrap();

        assert_eq!(screen.width(), 4);
        assert_eq!(screen.height(), 4);

        // Canvas always starts transparent (matching browser behavior)
        assert_eq!(screen.pixels()[0], Rgba::TRANSPARENT);
    }

    #[test]
    fn process_simple_frame() {
        let stats = Stats::new();
        let limits = Limits::none();

        let mut screen = Screen::new(4, 4, Some(make_palette()), None, &stats, &limits).unwrap();

        // Frame that covers entire canvas
        let frame = make_raw_frame(
            0,
            0,
            0,
            4,
            4,
            vec![0; 16], // All red
            DisposalMethod::Keep,
            None,
        );

        let composed = screen.process_frame(&frame, &stats, &limits).unwrap();

        assert_eq!(composed.width, 4);
        assert_eq!(composed.height, 4);
        assert_eq!(composed.pixels.len(), 16);

        // All pixels should be red
        for pixel in &composed.pixels {
            assert_eq!(*pixel, Rgba::rgb(255, 0, 0));
        }
    }

    #[test]
    fn process_frame_with_transparency() {
        let stats = Stats::new();
        let limits = Limits::none();

        // Initialize with green background
        let mut screen = Screen::new(4, 4, Some(make_palette()), Some(1), &stats, &limits).unwrap();

        // Frame with some transparent pixels
        let frame = make_raw_frame(
            0,
            1,
            1,
            2,
            2,
            vec![0, 1, 1, 2], // red, transparent, transparent, blue
            DisposalMethod::Keep,
            Some(1), // green is transparent
        );

        let composed = screen.process_frame(&frame, &stats, &limits).unwrap();

        // Check specific pixels
        // (1,1) = red
        assert_eq!(composed.pixels[5], Rgba::rgb(255, 0, 0));
        // (2,1) = should be transparent because index 1 is transparent
        // and canvas starts transparent (matching browser behavior)
        assert_eq!(composed.pixels[6], Rgba::TRANSPARENT);
        // (1,2) = should be transparent
        assert_eq!(composed.pixels[9], Rgba::TRANSPARENT);
        // (2,2) = blue
        assert_eq!(composed.pixels[10], Rgba::rgb(0, 0, 255));
    }

    #[test]
    fn disposal_background_sequence() {
        let stats = Stats::new();
        let limits = Limits::none();

        let mut screen = Screen::new(4, 4, Some(make_palette()), Some(1), &stats, &limits).unwrap();

        // First frame: red square with Background disposal
        let frame1 = make_raw_frame(
            0,
            1,
            1,
            2,
            2,
            vec![0, 0, 0, 0], // All red
            DisposalMethod::Background,
            None,
        );

        let _ = screen.process_frame(&frame1, &stats, &limits).unwrap();

        // Second frame: different position
        let frame2 = make_raw_frame(
            1,
            0,
            0,
            2,
            2,
            vec![2, 2, 2, 2], // All blue
            DisposalMethod::Keep,
            None,
        );

        let composed = screen.process_frame(&frame2, &stats, &limits).unwrap();

        // Frame1 covered (1,1)-(2,2) = indices 5,6,9,10
        // Frame2 covered (0,0)-(1,1) = indices 0,1,4,5
        // Overlap is at index 5 (position 1,1)

        // Index 6 (2,1): was red from frame1, restored to transparent by disposal, not touched by frame2
        assert_eq!(composed.pixels[6], Rgba::TRANSPARENT);
        // Index 9 (1,2): was red from frame1, restored to transparent by disposal, not touched by frame2
        assert_eq!(composed.pixels[9], Rgba::TRANSPARENT);

        // Index 5 (1,1): was red, restored to transparent, then overwritten by frame2's blue
        assert_eq!(composed.pixels[5], Rgba::rgb(0, 0, 255));

        // The area from frame2 should be blue
        assert_eq!(composed.pixels[0], Rgba::rgb(0, 0, 255));
        assert_eq!(composed.pixels[1], Rgba::rgb(0, 0, 255));
    }

    #[test]
    fn disposal_previous_sequence() {
        let stats = Stats::new();
        let limits = Limits::none();

        let mut screen = Screen::new(4, 4, Some(make_palette()), Some(1), &stats, &limits).unwrap();

        // First frame: blue in corner, Keep disposal
        let frame1 = make_raw_frame(
            0,
            0,
            0,
            2,
            2,
            vec![2, 2, 2, 2], // All blue
            DisposalMethod::Keep,
            None,
        );

        let _ = screen.process_frame(&frame1, &stats, &limits).unwrap();

        // Second frame: red overlay with Previous disposal
        let frame2 = make_raw_frame(
            1,
            1,
            1,
            2,
            2,
            vec![0, 0, 0, 0], // All red
            DisposalMethod::Previous,
            None,
        );

        let _ = screen.process_frame(&frame2, &stats, &limits).unwrap();

        // Third frame: should see the state before frame2
        let frame3 = make_raw_frame(
            2,
            3,
            3,
            1,
            1,
            vec![3], // Yellow
            DisposalMethod::Keep,
            None,
        );

        let composed = screen.process_frame(&frame3, &stats, &limits).unwrap();

        // Position (1,1) should be back to blue (from frame1), not red
        assert_eq!(composed.pixels[5], Rgba::rgb(0, 0, 255));
    }

    #[test]
    fn clip_oversized_frame() {
        let stats = Stats::new();
        let limits = Limits::none();

        let mut screen = Screen::new(4, 4, Some(make_palette()), None, &stats, &limits).unwrap();

        // Frame that extends beyond canvas
        let frame = make_raw_frame(
            0,
            2,
            2,
            4, // Would extend to x=6
            4, // Would extend to y=6
            vec![0; 16],
            DisposalMethod::Keep,
            None,
        );

        // Should not panic, just clip
        let result = screen.process_frame(&frame, &stats, &limits);
        assert!(result.is_ok());
    }
}
