//! Shared byte-fed decoder.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::{mem, ops::Range};
use enough::Stop;
use whereat::at;
use zenpixels::PixelView;

use crate::screen::frame_overhangs;
use crate::{
    ComposedFrame, DisposalMethod, FrameBounds, GifError, Limits, Metadata, Palette, RawFrame,
    Result, Screen, Stats, gif,
};

const HEADER_LEN: usize = 13;
const POLL_BYTES: usize = 8192;

pub(super) enum DecodeStop<'a> {
    Borrowed(&'a dyn Stop),
    Owned(Arc<dyn Stop>),
}

impl Stop for DecodeStop<'_> {
    fn check(&self) -> core::result::Result<(), enough::StopReason> {
        match self {
            Self::Borrowed(stop) => stop.check(),
            Self::Owned(stop) => stop.check(),
        }
    }
}

/// Boundary reached while advancing a byte-fed GIF decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DecodeEvent {
    /// All offered bytes have been consumed. Offer more bytes or call `finish`.
    NeedInput,
    /// Canvas dimensions and initial metadata are available.
    Header,
    /// A composed frame is ready to borrow.
    Frame {
        /// Zero-based frame number.
        index: usize,
        /// Delay in GIF centiseconds.
        delay: u16,
    },
    /// The GIF trailer was reached and metadata is complete.
    Done,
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

/// Incremental GIF decoder with a reusable native zenpixels canvas.
///
/// Supply file bytes in order using `push`. The decoder retains parser and
/// frame state, and callers can reuse input buffers once their bytes are
/// consumed. A composed frame can be borrowed until the next call to `push`.
/// Frames that extend past the logical screen are clipped during compositing
/// by default. Use [`Limits::with_frame_bounds`] to reject those frames.
/// Limits still apply to each frame's full declared dimensions.
pub struct IncrementalDecoder<'a> {
    parser: gif::Parser,
    header: [u8; HEADER_LEN],
    bytes_read: u64,
    bytes_decompressed: u64,
    screen: Option<Screen>,
    metadata: Option<Metadata>,
    frame: Option<FramePixels>,
    last_palette: Option<Palette>,
    pixel_buffer: Vec<u8>,
    limits: Limits,
    stats: Stats,
    stop: DecodeStop<'a>,
    duration_ms: u64,
    frame_count: usize,
    frame_ready: bool,
    finished: bool,
    failed: bool,
}

impl<'a> IncrementalDecoder<'a> {
    /// Create a decoder with bounds and a cooperative cancellation source.
    pub fn new(limits: Limits, stop: &'a dyn Stop) -> Self {
        Self::with_stop(limits, DecodeStop::Borrowed(stop))
    }

    pub(crate) fn with_owned_stop(
        limits: Limits,
        stop: Arc<dyn Stop>,
    ) -> IncrementalDecoder<'static> {
        IncrementalDecoder::with_stop(limits, DecodeStop::Owned(stop))
    }

    pub(super) fn with_stop(limits: Limits, stop: DecodeStop<'a>) -> Self {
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
            screen: None,
            metadata: None,
            frame: None,
            last_palette: None,
            pixel_buffer: Vec::new(),
            limits,
            stats: Stats::new(),
            stop,
            duration_ms: 0,
            frame_count: 0,
            frame_ready: false,
            finished: false,
            failed: false,
        }
    }

    /// Advance to the next event, returning how many input bytes were consumed.
    ///
    /// On `Header` or `Frame`, call again with the unconsumed suffix after
    /// handling the event. On `NeedInput`, supply more bytes or call
    /// [`Self::finish`] at EOF. On `Done`, the consumed length ends at the
    /// GIF trailer. After an error the decoder is terminal.
    pub fn push(&mut self, bytes: &[u8]) -> Result<(usize, DecodeEvent)> {
        self.push_with_stop(bytes, None)
    }

    pub(crate) fn push_with_stop(
        &mut self,
        bytes: &[u8],
        stop: Option<&dyn Stop>,
    ) -> Result<(usize, DecodeEvent)> {
        if self.failed {
            return Err(at!(GifError::InvalidDecoderState {
                message: "GIF decoder failed"
            }));
        }
        if self.finished {
            return Ok((0, DecodeEvent::Done));
        }
        let result = self.advance(bytes, stop);
        self.failed = result.is_err();
        result
    }

    #[cfg(feature = "std")]
    pub(super) fn check_stop(&self) -> Result<()> {
        self.stop
            .check()
            .map_err(|reason| at!(GifError::Cancelled(reason)))
    }

    fn advance(&mut self, bytes: &[u8], stop: Option<&dyn Stop>) -> Result<(usize, DecodeEvent)> {
        let check = |retained: &dyn Stop| {
            retained.check()?;
            if let Some(stop) = stop {
                stop.check()?;
            }
            Ok(())
        };
        check(&self.stop).map_err(|reason| at!(GifError::Cancelled(reason)))?;
        self.frame_ready = false;
        let start = self.bytes_read;

        if self.bytes_read < HEADER_LEN as u64 {
            let offset = self.bytes_read as usize;
            let len = (HEADER_LEN - offset).min(bytes.len());
            self.limits.check_file_size(self.bytes_read + len as u64)?;
            self.header[offset..offset + len].copy_from_slice(&bytes[..len]);
            self.bytes_read += len as u64;
            if self.bytes_read < HEADER_LEN as u64 {
                return Ok((len, DecodeEvent::NeedInput));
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
                return Ok((offset, DecodeEvent::NeedInput));
            }
            if self.bytes_read == poll_at {
                check(&self.stop).map_err(|reason| at!(GifError::Cancelled(reason)))?;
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
                    self.compose_frame()?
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
            return Ok(((self.bytes_read - start) as usize, boundary));
        }
    }

    /// Mark EOF after the last offered bytes have been consumed.
    ///
    /// A missing trailer is accepted after a complete frame. A partial frame
    /// is reported as incomplete input.
    pub fn finish(&mut self) -> Result<()> {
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
    pub fn metadata(&self) -> Option<&Metadata> {
        self.metadata.as_ref()
    }

    /// Borrow the latest frame as a native zenpixels view.
    pub fn frame(&self) -> Option<PixelView<'_>> {
        self.frame_ready
            .then(|| self.screen.as_ref().expect("frame canvas").canvas_view())
    }

    /// Memory statistics for the decoder.
    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    #[cfg(feature = "std")]
    pub(super) fn into_stats(self) -> Stats {
        self.stats
    }

    pub(super) fn finish_output(
        self,
        frames: Vec<ComposedFrame>,
    ) -> (Metadata, Vec<ComposedFrame>, Stats) {
        (
            self.metadata.expect("decoded GIF header"),
            frames,
            self.stats,
        )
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
        let screen = self.screen.as_mut().expect("frame canvas");
        if take {
            self.frame_ready = false;
            Ok(screen.take_composed(index, delay, self.last_palette.as_ref(), &self.stats))
        } else {
            screen.copy_composed(
                index,
                delay,
                self.last_palette.as_ref(),
                &self.stats,
                &self.limits,
            )
        }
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
        let global_palette = self.parser.global_palette().map(Palette::from_rgb_bytes);
        let background_color_index = self.parser.bg_color();
        let (comments, comment_bytes) = self.parser.take_comments();
        self.stats.try_alloc(comment_bytes as usize, &self.limits)?;
        self.screen = Some(Screen::new(
            width,
            height,
            global_palette.clone(),
            background_color_index,
            &self.stats,
            &self.limits,
        )?);
        let par = self.header[12];
        self.metadata = Some(Metadata {
            width,
            height,
            global_palette,
            background_color_index,
            repeat: crate::Repeat::from_gif(self.parser.repeat()),
            frame_count: 0,
            comments,
            pixel_aspect_ratio: (par != 0).then(|| (f32::from(par) + 15.0) / 64.0),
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
            // Geometric growth would request more memory than was budgeted.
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

    fn compose_frame(&mut self) -> Result<DecodeEvent> {
        let info = self
            .frame
            .take()
            .expect("frame metadata precedes pixels")
            .info;
        self.bytes_decompressed += u64::from(info.width) * u64::from(info.height);
        self.limits
            .check_decompression_ratio(self.bytes_read, self.bytes_decompressed)?;
        self.duration_ms += u64::from(info.delay) * 10;
        self.limits.check_animation_duration(self.duration_ms)?;
        let frame = RawFrame {
            index: self.frame_count,
            left: info.left,
            top: info.top,
            width: info.width,
            height: info.height,
            delay: info.delay,
            disposal: DisposalMethod::from_gif(info.dispose),
            transparent: info.transparent,
            needs_user_input: info.needs_user_input,
            interlaced: info.interlaced,
            palette: info.palette.as_deref().map(Palette::from_rgb_bytes),
            pixels: mem::take(&mut self.pixel_buffer),
        };
        let result = self
            .screen
            .as_mut()
            .expect("GIF canvas")
            .process_frame_in_place(&frame, &self.stats, &self.limits);
        self.pixel_buffer = frame.pixels;
        let (index, delay) = result?;
        self.last_palette = frame.palette;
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
