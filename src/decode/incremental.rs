//! Shared byte-fed incremental GIF decoder (`'static`, no stored `Pulse`).

use alloc::vec::Vec;
use core::{mem, ops::Range};
use how_far::Pulse;
use whereat::at;
use zenpixels::PixelView;

#[cfg(feature = "std")]
use crate::RawFrame;
use crate::screen::frame_overhangs;
use crate::stats::Stats;
use crate::{
    ComposedFrame, DisposalMethod, FrameBounds, GifError, Limits, Metadata, Palette, RawFrameRef,
    Result, Screen, gif,
};

const HEADER_LEN: usize = 13;
const POLL_BYTES: usize = 8192;

/// Boundary reached while advancing a byte-fed GIF decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DecodeEvent {
    /// All offered bytes have been consumed. Offer more bytes or call `finish`.
    NeedInput,
    /// Canvas dimensions and initial metadata are available.
    Header,
    /// A frame is ready to borrow (`frame()` in composited mode, `raw_frame()` in either mode).
    Frame {
        /// Zero-based frame number.
        index: usize,
        /// Delay in GIF centiseconds.
        delay: u16,
    },
    /// The GIF trailer was reached and metadata is complete.
    Done,
}

/// Result of advancing [`IncrementalDecoder::push`] (replaces raw `(usize, DecodeEvent)` tuple).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PushOutcome {
    consumed: usize,
    event: DecodeEvent,
}

impl PushOutcome {
    pub(crate) const fn new(consumed: usize, event: DecodeEvent) -> Self {
        Self { consumed, event }
    }

    /// Number of input bytes consumed from the offered slice.
    #[inline]
    #[must_use]
    pub const fn consumed(&self) -> usize {
        self.consumed
    }

    /// Boundary event reached by this push.
    #[inline]
    #[must_use]
    pub const fn event(&self) -> DecodeEvent {
        self.event
    }
}

struct FramePixels {
    info: gif::Frame<'static>,
    output: Range<usize>,
    rows: Option<gif::InterlaceIterator>,
}

impl FramePixels {
    fn new(info: gif::Frame<'static>, size: usize) -> Self {
        let mut rows = info
            .interlaced
            .then(|| gif::InterlaceIterator::new(info.height));
        let end = if let Some(rows) = &mut rows {
            rows.next();
            usize::from(info.width)
        } else {
            size
        };
        Self {
            info,
            output: 0..end,
            rows,
        }
    }

    fn filled(&mut self, len: usize) -> bool {
        self.output.start += len;
        if !self.output.is_empty() {
            return false;
        }
        if let Some((row, _)) = self.rows.as_mut().and_then(Iterator::next) {
            let width = usize::from(self.info.width);
            let start = row * width;
            self.output = start..start + width;
            return false;
        }
        true
    }
}

/// Metadata retained for the latest decoded raw frame so `raw_frame()` can borrow zero-copy.
struct LastRawFrame {
    index: usize,
    left: u16,
    top: u16,
    width: u16,
    height: u16,
    delay: u16,
    disposal: DisposalMethod,
    transparent_index: Option<u8>,
    needs_user_input: bool,
    interlaced: bool,
    local_palette: Option<Palette>,
    len: usize,
}

/// Incremental GIF decoder (`'static`, no stored `Pulse`).
///
/// Supply file bytes in order using [`Self::push`]. Every work call accepts an
/// optional [`Pulse`] for cooperative cancellation without tying the decoder's
/// lifetime to a request token.
///
/// Construct with [`Self::new`] for composited RGBA frames (`frame()` + `raw_frame()`)
/// or [`Self::new_raw`] for raw wire-level indexed frames only (`raw_frame()`, skipping
/// RGBA `Screen` allocation).
pub struct IncrementalDecoder {
    parser: gif::Parser,
    header: [u8; HEADER_LEN],
    bytes_read: u64,
    bytes_decompressed: u64,
    composite: bool,
    screen: Option<Screen>,
    metadata: Option<Metadata>,
    frame: Option<FramePixels>,
    last_raw: Option<LastRawFrame>,
    pixel_buffer: Vec<u8>,
    limits: Limits,
    stats: Stats,
    duration_ms: u64,
    frame_count: usize,
    frame_ready: bool,
    finished: bool,
    failed: bool,
}

impl IncrementalDecoder {
    /// Create a composited incremental decoder (provides both [`Self::frame`] and [`Self::raw_frame`]).
    #[must_use]
    pub fn new(limits: Limits) -> Self {
        Self::with_mode(limits, true)
    }

    /// Create a raw-only incremental decoder (provides [`Self::raw_frame`] and skips RGBA canvas allocation).
    #[must_use]
    pub fn new_raw(limits: Limits) -> Self {
        Self::with_mode(limits, false)
    }

    fn with_mode(limits: Limits, composite: bool) -> Self {
        let mut options = gif::DecodeOptions::new();
        options.allow_unknown_blocks(true);
        options.set_comment_limit(limits.max_memory);
        if let Some(limit) = limits.max_total_pixels.and_then(core::num::NonZeroU64::new) {
            options.set_memory_limit(gif::MemoryLimit::Bytes(limit));
        }
        Self {
            parser: gif::Parser::new(options),
            header: [0; HEADER_LEN],
            bytes_read: 0,
            bytes_decompressed: 0,
            composite,
            screen: None,
            metadata: None,
            frame: None,
            last_raw: None,
            pixel_buffer: Vec::new(),
            limits,
            stats: Stats::new(),
            duration_ms: 0,
            frame_count: 0,
            frame_ready: false,
            finished: false,
            failed: false,
        }
    }

    /// Advance to the next event, returning consumed bytes and the event reached.
    ///
    /// On `Header` or `Frame`, call again with the unconsumed suffix after
    /// handling the event. On `NeedInput`, supply more bytes or call
    /// [`Self::finish`] at EOF. On `Done`, the consumed length ends at the
    /// GIF trailer. After an error the decoder is terminal.
    pub fn push(&mut self, bytes: &[u8], pulse: Option<&dyn Pulse>) -> Result<PushOutcome> {
        if self.failed {
            return Err(at!(GifError::InvalidDecoderState {
                message: "GIF decoder failed"
            }));
        }
        if self.finished {
            return Ok(PushOutcome::new(0, DecodeEvent::Done));
        }
        let active = pulse.unwrap_or(&how_far::NoPulse);
        let result = self.advance(bytes, active);
        self.failed = result.is_err();
        result
    }

    fn advance(&mut self, bytes: &[u8], pulse: &dyn Pulse) -> Result<PushOutcome> {
        pulse
            .check()
            .map_err(|reason| at!(GifError::Cancelled(reason)))?;
        self.frame_ready = false;
        let start = self.bytes_read;

        if self.bytes_read < HEADER_LEN as u64 {
            let offset = self.bytes_read as usize;
            let len = (HEADER_LEN - offset).min(bytes.len());
            self.limits.check_file_size(self.bytes_read + len as u64)?;
            self.header[offset..offset + len].copy_from_slice(&bytes[..len]);
            self.bytes_read += len as u64;
            if self.bytes_read < HEADER_LEN as u64 {
                return Ok(PushOutcome::new(len, DecodeEvent::NeedInput));
            }
            let (width, height) = header_dimensions(&self.header)?;
            self.limits.check_dimensions(width, height)?;
            self.parser
                .update(&self.header, &mut gif::OutputBuffer::None)
                .map_err(|error| at!(GifError::from_gif_decode(error)))?;
        }

        let mut poll_at = self.bytes_read + POLL_BYTES as u64;
        self.update_comment_limit();
        loop {
            let offset = (self.bytes_read - start) as usize;
            let rest = &bytes[offset..];
            if rest.is_empty() {
                return Ok(PushOutcome::new(offset, DecodeEvent::NeedInput));
            }
            if self.bytes_read == poll_at {
                pulse
                    .check()
                    .map_err(|reason| at!(GifError::Cancelled(reason)))?;
                poll_at = self.bytes_read + POLL_BYTES as u64;
            }
            let cap = self.limits.max_file_size.unwrap_or(u64::MAX);
            if self.bytes_read == cap {
                self.limits
                    .check_file_size(self.bytes_read.saturating_add(1))?;
            }
            let len = rest
                .len()
                .min((cap.min(poll_at) - self.bytes_read) as usize);
            let mut output = match &self.frame {
                Some(frame) => {
                    gif::OutputBuffer::Slice(&mut self.pixel_buffer[frame.output.clone()])
                }
                None => gif::OutputBuffer::None,
            };
            let (consumed, event) = self
                .parser
                .update(&rest[..len], &mut output)
                .map_err(|error| at!(GifError::from_gif_decode(error)))?;
            self.bytes_read += consumed as u64;
            let boundary = match event {
                gif::Decoded::HeaderEnd => {
                    self.open_canvas()?;
                    DecodeEvent::Header
                }
                gif::Decoded::FrameMetadata => {
                    self.begin_frame()?;
                    continue;
                }
                gif::Decoded::PixelBytes(len) => {
                    if !self
                        .frame
                        .as_mut()
                        .expect("frame metadata precedes pixels")
                        .filled(len.get())
                    {
                        continue;
                    }
                    self.finish_frame()?
                }
                gif::Decoded::DataEnd if self.frame.is_some() => {
                    return Err(at!(GifError::UnexpectedEof));
                }
                gif::Decoded::BlockStart(gif::Block::Trailer) => {
                    if self.metadata.is_none() {
                        return Err(at!(GifError::from_gif_decode(gif::DecodingError::format(
                            "file does not contain any image data",
                        ))));
                    }
                    self.complete()?;
                    DecodeEvent::Done
                }
                _ => continue,
            };
            return Ok(PushOutcome::new(
                (self.bytes_read - start) as usize,
                boundary,
            ));
        }
    }

    /// Mark EOF after the last offered bytes have been consumed.
    ///
    /// A missing trailer is accepted after a complete frame. A partial frame
    /// is reported as incomplete input.
    pub fn finish(&mut self, pulse: Option<&dyn Pulse>) -> Result<()> {
        if let Some(p) = pulse {
            p.check()
                .map_err(|reason| at!(GifError::Cancelled(reason)))?;
        }
        if self.finished {
            return Ok(());
        }
        if self.failed || self.frame.is_some() || self.frame_count() == 0 {
            self.failed = true;
            return Err(at!(GifError::UnexpectedEof));
        }
        self.complete()
    }

    fn complete(&mut self) -> Result<()> {
        self.collect_comments()?;
        self.metadata.as_mut().expect("GIF header").frame_count = self.frame_count;
        self.finished = true;
        Ok(())
    }

    /// Metadata collected so far, available after the header event.
    #[must_use]
    pub fn metadata(&self) -> Option<&Metadata> {
        self.metadata.as_ref()
    }

    /// Borrow the latest composited frame as a native zenpixels view.
    ///
    /// Always returns `None` when constructed with [`Self::new_raw`].
    #[must_use]
    pub fn frame(&self) -> Option<PixelView<'_>> {
        if !self.frame_ready {
            return None;
        }
        self.screen.as_ref().map(Screen::canvas_view)
    }

    /// Borrow the latest wire-level pre-indexed frame zero-copy.
    #[must_use]
    pub fn raw_frame(&self) -> Option<RawFrameRef<'_>> {
        if !self.frame_ready {
            return None;
        }
        let raw = self.last_raw.as_ref()?;
        Some(RawFrameRef {
            index: raw.index,
            left: raw.left,
            top: raw.top,
            width: raw.width,
            height: raw.height,
            delay: raw.delay,
            disposal: raw.disposal,
            transparent_index: raw.transparent_index,
            needs_user_input: raw.needs_user_input,
            interlaced: raw.interlaced,
            local_palette: raw.local_palette.as_ref().map(Palette::as_ref),
            indices: &self.pixel_buffer[..raw.len],
        })
    }

    #[cfg(all(test, feature = "std"))]
    pub(crate) fn stats(&self) -> &Stats {
        &self.stats
    }

    pub(super) fn finish_output(self, frames: Vec<ComposedFrame>) -> crate::GifDecodeOutput {
        crate::GifDecodeOutput {
            metadata: self.metadata.expect("decoded GIF header"),
            frames,
        }
    }

    pub(super) fn frame_count(&self) -> usize {
        self.frame_count
    }

    #[cfg(feature = "std")]
    pub(super) fn is_finished(&self) -> bool {
        self.finished
    }

    #[cfg(feature = "std")]
    pub(super) fn has_failed(&self) -> bool {
        self.failed
    }

    pub(crate) fn pixels(&self) -> &[crate::Rgba] {
        self.screen.as_ref().map_or(&[], Screen::pixels)
    }

    pub(super) fn copy_canvas(&self) -> Result<zenpixels::PixelBuf> {
        self.screen.as_ref().expect("frame canvas").copy_canvas()
    }

    pub(crate) fn take_canvas(&mut self) -> zenpixels::PixelBuf {
        self.frame_ready = false;
        self.screen
            .as_mut()
            .expect("frame canvas")
            .take_canvas(&self.stats)
    }

    pub(super) fn composed_frame(
        &mut self,
        index: usize,
        delay: u16,
        take: bool,
    ) -> Result<ComposedFrame> {
        let last_palette = self
            .last_raw
            .as_ref()
            .and_then(|r| r.local_palette.as_ref());
        let screen = self.screen.as_mut().expect("frame canvas");
        if take {
            self.frame_ready = false;
            Ok(screen.take_composed(index, delay, last_palette, &self.stats))
        } else {
            screen.copy_composed(index, delay, last_palette, &self.stats, &self.limits)
        }
    }

    #[cfg(feature = "std")]
    pub(super) fn clone_raw_frame(&self) -> Option<RawFrame> {
        self.raw_frame().map(|r| r.to_owned())
    }

    fn update_comment_limit(&mut self) {
        self.parser.set_comment_limit(
            self.limits
                .max_memory
                .map(|max| max.saturating_sub(self.stats.current() as u64)),
        );
    }

    fn open_canvas(&mut self) -> Result<()> {
        let (width, height) = header_dimensions(&self.header)?;
        let global_palette = self
            .parser
            .global_palette()
            .filter(|b| b.len() >= 3)
            .map(Palette::from_rgb_bytes)
            .transpose()?;
        let background_color_index = self.parser.bg_color();
        let (comments, comment_bytes) = self.parser.take_comments();
        self.stats.try_alloc(comment_bytes as usize, &self.limits)?;
        if self.composite {
            self.screen = Some(Screen::new_with_stats(
                width,
                height,
                global_palette.clone(),
                background_color_index,
                &self.stats,
                &self.limits,
            )?);
        }
        let par = self.header[12];
        self.metadata = Some(Metadata {
            width,
            height,
            global_palette,
            background_color_index,
            repeat: crate::Repeat::from_gif(self.parser.repeat()),
            frame_count: 0,
            comments,
            pixel_aspect_ratio_raw: par,
        });
        self.pixel_buffer = crate::alloc_util::alloc_zeroed(
            self.limits.alloc_pref,
            true,
            usize::from(width) * usize::from(height),
            &self.stats,
            &self.limits,
        )?;
        Ok(())
    }

    fn collect_comments(&mut self) -> Result<()> {
        let (comments, bytes) = self.parser.take_comments();
        if !comments.is_empty() {
            let metadata = self.metadata.as_mut().expect("GIF header");
            metadata
                .comments
                .try_reserve_exact(comments.len())
                .map_err(|_| at!(GifError::AllocationFailed { requested: bytes }))?;
            self.stats.try_alloc(bytes as usize, &self.limits)?;
            metadata.comments.extend(comments);
        }
        Ok(())
    }

    fn ensure_pixel_buffer(&mut self, size: usize) -> Result<()> {
        if size > self.pixel_buffer.len() {
            let additional = size - self.pixel_buffer.len();
            self.stats.try_alloc(additional, &self.limits)?;
            if crate::alloc_util::resolve_fallible(self.limits.alloc_pref, true) {
                if self.pixel_buffer.try_reserve_exact(additional).is_err() {
                    self.stats.track_dealloc(additional);
                    return Err(at!(GifError::AllocationFailed {
                        requested: additional as u64
                    }));
                }
            } else {
                self.pixel_buffer.reserve_exact(additional);
            }
            self.pixel_buffer.resize(size, 0);
        }
        Ok(())
    }

    fn begin_frame(&mut self) -> Result<()> {
        self.collect_comments()?;
        let info = self
            .parser
            .take_frame()
            .map_err(|error| at!(GifError::from_gif_decode(error)))?;
        let frame_index = self.frame_count();
        self.limits.check_frame_count(frame_index as u64)?;
        if info.width == 0 || info.height == 0 {
            return Err(at!(GifError::ZeroDimensionFrame {
                frame_index,
                frame_width: info.width,
                frame_height: info.height,
            }));
        }
        if self.limits.frame_bounds == FrameBounds::Strict {
            let canvas = self.metadata.as_ref().expect("GIF header");
            if frame_overhangs(
                (canvas.width, canvas.height),
                (info.left, info.top),
                (info.width, info.height),
            ) {
                return Err(at!(GifError::InvalidFrameBounds {
                    frame_left: info.left,
                    frame_top: info.top,
                    frame_width: info.width,
                    frame_height: info.height,
                    canvas_width: canvas.width,
                    canvas_height: canvas.height,
                }));
            }
        }
        self.limits.check_dimensions(info.width, info.height)?;
        let size = usize::from(info.width) * usize::from(info.height);
        self.ensure_pixel_buffer(size)?;
        self.frame = Some(FramePixels::new(info, size));
        self.update_comment_limit();
        Ok(())
    }

    fn finish_frame(&mut self) -> Result<DecodeEvent> {
        let mut info = self
            .frame
            .take()
            .expect("frame metadata precedes pixels")
            .info;
        let pixel_count = usize::from(info.width) * usize::from(info.height);
        self.bytes_decompressed += pixel_count as u64;
        self.limits
            .check_decompression_ratio(self.bytes_read, self.bytes_decompressed)?;
        self.duration_ms += u64::from(info.delay) * 10;
        self.limits.check_animation_duration(self.duration_ms)?;

        let local_palette = info
            .palette
            .as_deref()
            .filter(|b| b.len() >= 3)
            .map(Palette::from_rgb_bytes)
            .transpose()?;
        let index = self.frame_count;
        let delay = info.delay;
        let disposal = DisposalMethod::from_gif(info.dispose);

        let raw_ref = RawFrameRef {
            index,
            left: info.left,
            top: info.top,
            width: info.width,
            height: info.height,
            delay,
            disposal,
            transparent_index: info.transparent,
            needs_user_input: info.needs_user_input,
            interlaced: info.interlaced,
            local_palette: local_palette.as_ref().map(Palette::as_ref),
            indices: &self.pixel_buffer[..pixel_count],
        };

        if let Some(screen) = self.screen.as_mut() {
            let _step =
                screen.process_frame_in_place_with_stats(raw_ref, &self.stats, &self.limits)?;
        }

        self.last_raw = Some(LastRawFrame {
            index,
            left: info.left,
            top: info.top,
            width: info.width,
            height: info.height,
            delay,
            disposal,
            transparent_index: info.transparent,
            needs_user_input: info.needs_user_input,
            interlaced: info.interlaced,
            local_palette,
            len: pixel_count,
        });
        let _ = mem::take(&mut info.palette);
        self.frame_count += 1;
        self.frame_ready = true;
        Ok(DecodeEvent::Frame { index, delay })
    }
}

fn header_dimensions(header: &[u8; HEADER_LEN]) -> Result<(u16, u16)> {
    if &header[..3] != b"GIF" {
        return Err(at!(GifError::InvalidHeader));
    }
    let version = [header[3], header[4], header[5]];
    if &version != b"87a" && &version != b"89a" {
        return Err(at!(GifError::UnsupportedVersion { version }));
    }
    Ok((
        u16::from_le_bytes([header[6], header[7]]),
        u16::from_le_bytes([header[8], header[9]]),
    ))
}
