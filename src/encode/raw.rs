//! Wire-level pre-indexed GIF encoder (`RawEncoder` and `RawEncoderConfig`).
//!
//! Writes exact caller-supplied palettes (preserving order and duplicate entries),
//! exact palette indices, exact per-frame [`DisposalMethod`], sub-frame rectangles,
//! 4-pass interlacing, Comment Extensions, background color index, and pixel aspect
//! ratio without running any quantizer or pixel search.
//!
//! Works unconditionally with `--no-default-features` (`no_std + alloc`).

use alloc::borrow::Cow;
use alloc::string::String;
use alloc::vec::Vec;
use how_far::Pulse;
use whereat::at;

use crate::error::{GifError, Result};
use crate::gif::{self, ScreenDescriptorOptions};
use crate::limits::Limits;
use crate::types::{EncodedGif, EncodedGifInfo, Palette, PaletteRef, RawFrameRef, Repeat};

/// Configuration for the wire-level pre-indexed [`RawEncoder`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RawEncoderConfig {
    width: u16,
    height: u16,
    global_palette: Option<Palette>,
    background_color_index: u8,
    pixel_aspect_ratio: u8,
    repeat: Repeat,
    comments: Vec<String>,
    limits: Limits,
}

impl RawEncoderConfig {
    /// Create a raw encoder configuration for a `width × height` logical screen.
    pub fn new(width: u16, height: u16) -> Result<Self> {
        if width == 0 || height == 0 {
            return Err(at!(GifError::InvalidScreenDescriptor));
        }
        Ok(Self {
            width,
            height,
            global_palette: None,
            background_color_index: 0,
            pixel_aspect_ratio: 0,
            repeat: Repeat::Infinite,
            comments: Vec::new(),
            limits: Limits::default(),
        })
    }

    /// Set the Global Color Table written immediately after the Logical Screen Descriptor.
    #[must_use]
    pub fn with_global_palette(mut self, palette: Palette) -> Self {
        self.global_palette = Some(palette);
        self
    }

    /// Set the Logical Screen Descriptor background color index.
    ///
    /// Validated against `global_palette.len()` when [`RawEncoder::new`] is called
    /// (must be `0` if no global palette is set).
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

    /// Set animation repeat / loop behavior.
    #[must_use]
    pub const fn with_repeat(mut self, repeat: Repeat) -> Self {
        self.repeat = repeat;
        self
    }

    /// Append a Comment Extension payload to emit in the GIF header.
    #[must_use]
    pub fn with_comment(mut self, comment: impl Into<String>) -> Self {
        self.comments.push(comment.into());
        self
    }

    /// Replace all Comment Extension payloads to emit in the GIF header.
    #[must_use]
    pub fn with_comments(mut self, comments: Vec<String>) -> Self {
        self.comments = comments;
        self
    }

    /// Set resource limits enforced during encoding.
    #[must_use]
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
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

    /// Configured repeat / loop behavior.
    #[inline]
    #[must_use]
    pub const fn repeat(&self) -> Repeat {
        self.repeat
    }

    /// Configured Comment Extension payloads.
    #[inline]
    #[must_use]
    pub fn comments(&self) -> &[String] {
        &self.comments
    }

    /// Configured limits.
    #[inline]
    #[must_use]
    pub const fn limits(&self) -> &Limits {
        &self.limits
    }
}

/// Wire-level streaming pre-indexed GIF encoder (`'static`, no stored `Pulse`).
///
/// Every frame is written verbatim: exact palette order (including duplicates),
/// exact indices, exact [`crate::DisposalMethod`], exact transparent index,
/// exact sub-frame rectangle, and optional 4-pass interlacing.
pub struct RawEncoder {
    inner: gif::Encoder<Vec<u8>>,
    width: u16,
    height: u16,
    global_palette_len: usize,
    repeat: Repeat,
    limits: Limits,
    frame_count: usize,
    total_duration_cs: u64,
    cumulative_duration_ms: u64,
    cumulative_pixels: u64,
    handed_out: u64,
    repeat_written: bool,
    failed: bool,
}

impl core::fmt::Debug for RawEncoder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RawEncoder")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("frame_count", &self.frame_count)
            .field("failed", &self.failed)
            .finish()
    }
}

impl RawEncoder {
    /// Create a new wire-level GIF encoder and emit the header, optional GCT, and comments.
    pub fn new(config: RawEncoderConfig) -> Result<Self> {
        config
            .limits
            .check_dimensions(config.width, config.height)?;

        let global_palette_len = config.global_palette.as_ref().map_or(0, Palette::len);
        if global_palette_len == 0 {
            if config.background_color_index != 0 {
                return Err(at!(GifError::InvalidBackgroundIndex {
                    index: config.background_color_index,
                    palette_len: 0,
                }));
            }
        } else if usize::from(config.background_color_index) >= global_palette_len {
            return Err(at!(GifError::InvalidBackgroundIndex {
                index: config.background_color_index,
                palette_len: global_palette_len,
            }));
        }

        let gct_bytes: &[u8] = config
            .global_palette
            .as_ref()
            .map_or(&[], Palette::as_rgb_bytes);
        let opts = ScreenDescriptorOptions {
            background_color_index: config.background_color_index,
            pixel_aspect_ratio: config.pixel_aspect_ratio,
        };
        let mut inner =
            gif::Encoder::with_options(Vec::new(), config.width, config.height, gct_bytes, opts)
                .map_err(|e| at!(GifError::from_gif_encode(e)))?;

        for comment in &config.comments {
            inner
                .write_comment(comment.as_bytes())
                .map_err(|e| at!(GifError::from_gif_encode(e)))?;
        }

        let initial_bytes = inner.get_ref().map_or(0, Vec::len) as u64;
        config.limits.check_output_bytes(initial_bytes)?;

        Ok(Self {
            inner,
            width: config.width,
            height: config.height,
            global_palette_len,
            repeat: config.repeat,
            limits: config.limits,
            frame_count: 0,
            total_duration_cs: 0,
            cumulative_duration_ms: 0,
            cumulative_pixels: 0,
            handed_out: 0,
            repeat_written: false,
            failed: false,
        })
    }

    /// Encode a single pre-indexed wire frame verbatim.
    pub fn add_frame(&mut self, frame: RawFrameRef<'_>, pulse: Option<&dyn Pulse>) -> Result<()> {
        if self.failed {
            return Err(at!(GifError::InvalidEncoderState {
                message: "GIF encoder failed during an earlier frame",
            }));
        }
        let active = pulse.unwrap_or(&how_far::NoPulse);
        active
            .check()
            .map_err(|reason| at!(GifError::Cancelled(reason)))?;

        self.add_frame_inner(frame, active)
    }

    fn add_frame_inner(&mut self, frame: RawFrameRef<'_>, pulse: &dyn Pulse) -> Result<()> {
        // 1. Validate frame rectangle within logical screen.
        if frame.width == 0 || frame.height == 0 {
            return Err(at!(GifError::ZeroDimensionFrame {
                frame_index: self.frame_count,
                frame_width: frame.width,
                frame_height: frame.height,
            }));
        }
        let right = u32::from(frame.left) + u32::from(frame.width);
        let bottom = u32::from(frame.top) + u32::from(frame.height);
        if right > u32::from(self.width) || bottom > u32::from(self.height) {
            return Err(at!(GifError::FrameOutOfBounds {
                frame_left: frame.left,
                frame_top: frame.top,
                frame_width: frame.width,
                frame_height: frame.height,
                canvas_width: self.width,
                canvas_height: self.height,
            }));
        }

        // 2. Validate exact index buffer length.
        let expected_len = usize::from(frame.width) * usize::from(frame.height);
        if frame.indices.len() != expected_len {
            return Err(at!(GifError::FrameBufferLength {
                expected: expected_len,
                actual: frame.indices.len(),
            }));
        }

        // 3. Validate limits (frame count, total pixels, cumulative duration).
        self.limits.check_frame_count(self.frame_count as u64)?;
        let next_pixels = self.cumulative_pixels.saturating_add(expected_len as u64);
        if let Some(max_px) = self.limits.max_total_pixels()
            && next_pixels > max_px
        {
            return Err(at!(GifError::TotalPixelsTooLarge {
                pixels: next_pixels,
                max_pixels: max_px,
            }));
        }
        let frame_ms = u64::from(frame.delay) * 10;
        let next_duration_ms = self
            .cumulative_duration_ms
            .checked_add(frame_ms)
            .ok_or_else(|| {
                at!(GifError::InvalidEncoderState {
                    message: "animation duration overflow",
                })
            })?;
        self.limits.check_animation_duration(next_duration_ms)?;

        // 4. Validate active palette, transparent index, and every pixel index.
        let active_palette_len = match frame.local_palette {
            Some(lp) => lp.len(),
            None if self.global_palette_len > 0 => self.global_palette_len,
            None => {
                return Err(at!(GifError::MissingPalette {
                    frame_index: self.frame_count,
                }));
            }
        };
        if let Some(ti) = frame.transparent_index
            && usize::from(ti) >= active_palette_len
        {
            return Err(at!(GifError::PaletteIndexOutOfBounds {
                index: ti,
                palette_len: active_palette_len,
            }));
        }
        if active_palette_len < 256 {
            let max_valid = (active_palette_len - 1) as u8;
            for chunk in frame.indices.chunks(16_384) {
                pulse
                    .check()
                    .map_err(|reason| at!(GifError::Cancelled(reason)))?;
                if let Some(&bad) = chunk.iter().find(|&&idx| idx > max_valid) {
                    return Err(at!(GifError::PaletteIndexOutOfBounds {
                        index: bad,
                        palette_len: active_palette_len,
                    }));
                }
            }
        }

        // 5. Emit NETSCAPE2.0 application extension before the first frame if repeating.
        // Errors from this point onward may leave partial bytes on the wire, so poison the encoder.
        let emit_result = self.emit_frame_wire(frame, pulse);
        if emit_result.is_err() {
            self.failed = true;
            return emit_result;
        }

        self.frame_count += 1;
        self.total_duration_cs = self
            .total_duration_cs
            .saturating_add(u64::from(frame.delay));
        self.cumulative_duration_ms = next_duration_ms;
        self.cumulative_pixels = next_pixels;
        Ok(())
    }

    fn emit_frame_wire(&mut self, frame: RawFrameRef<'_>, pulse: &dyn Pulse) -> Result<()> {
        if !self.repeat_written {
            if !matches!(self.repeat, Repeat::Once | Repeat::Count(0)) {
                self.inner
                    .set_repeat(self.repeat.to_gif())
                    .map_err(|e| at!(GifError::from_gif_encode(e)))?;
            }
            self.repeat_written = true;
        }

        // 6. Emit the wire frame with cancellation and per-frame output size cap.
        let emitted_so_far = self
            .handed_out
            .saturating_add(self.pending_output().len() as u64);
        let wire_frame = gif::Frame {
            delay: frame.delay,
            dispose: frame.disposal.to_gif(),
            transparent: frame.transparent_index,
            needs_user_input: frame.needs_user_input,
            top: frame.top,
            left: frame.left,
            width: frame.width,
            height: frame.height,
            interlaced: frame.interlaced,
            palette: frame.local_palette.map(|p| p.as_rgb_bytes().to_vec()),
            buffer: Cow::Borrowed(frame.indices),
        };
        self.inner
            .write_frame_controlled(
                &wire_frame,
                pulse,
                emitted_so_far,
                self.limits.max_output_bytes(),
            )
            .map_err(|e| at!(GifError::from_gif_encode(e)))?;

        let total_out = self
            .handed_out
            .saturating_add(self.pending_output().len() as u64);
        self.limits.check_output_bytes(total_out)?;
        Ok(())
    }

    /// Bytes already encoded and waiting to be drained.
    #[inline]
    #[must_use]
    pub fn pending_output(&self) -> &[u8] {
        self.inner.get_ref().map_or(&[], Vec::as_slice)
    }

    /// Drop `n` bytes from the front of [`Self::pending_output`] after sending them downstream.
    pub fn consume_output(&mut self, n: usize) {
        if let Some(buf) = self.inner.get_mut() {
            let take = n.min(buf.len());
            if take == buf.len() {
                buf.clear();
            } else if take > 0 {
                buf.drain(..take);
            }
            self.handed_out = self.handed_out.saturating_add(take as u64);
        }
    }

    /// Move all currently pending output bytes into `out`.
    pub fn take_output(&mut self, out: &mut Vec<u8>) {
        if let Some(buf) = self.inner.get_mut()
            && !buf.is_empty()
        {
            let n = buf.len();
            out.extend_from_slice(buf);
            buf.clear();
            self.handed_out = self.handed_out.saturating_add(n as u64);
        }
    }

    /// Cumulative bytes already handed out via [`Self::consume_output`] or [`Self::take_output`].
    #[inline]
    #[must_use]
    pub const fn handed_out(&self) -> u64 {
        self.handed_out
    }

    /// Number of frames written so far.
    #[inline]
    #[must_use]
    pub const fn frame_count(&self) -> usize {
        self.frame_count
    }

    /// Finish writing the GIF trailer (`0x3B`) and return the remaining bytes + summary info.
    pub fn finish(self, pulse: Option<&dyn Pulse>) -> Result<EncodedGif> {
        if self.failed {
            return Err(at!(GifError::InvalidEncoderState {
                message: "GIF encoder failed during an earlier frame",
            }));
        }
        let active = pulse.unwrap_or(&how_far::NoPulse);
        active
            .check()
            .map_err(|reason| at!(GifError::Cancelled(reason)))?;

        let data = self
            .inner
            .into_inner()
            .map_err(|e| at!(GifError::from_gif_encode(e)))?;

        let total = self.handed_out.saturating_add(data.len() as u64);
        self.limits.check_output_bytes(total)?;

        Ok(EncodedGif {
            data,
            info: EncodedGifInfo {
                width: self.width,
                height: self.height,
                frame_count: self.frame_count,
                total_duration_cs: self.total_duration_cs,
                has_global_palette: self.global_palette_len > 0,
                repeat: self.repeat,
            },
        })
    }
}

/// Tier-1 one-shot pre-indexed GIF encode helper.
pub fn encode_raw_gif(
    config: &RawEncoderConfig,
    frames: &[RawFrameRef<'_>],
    pulse: Option<&dyn Pulse>,
) -> Result<EncodedGif> {
    let mut enc = RawEncoder::new(config.clone())?;
    for &frame in frames {
        enc.add_frame(frame, pulse)?;
    }
    enc.finish(pulse)
}
