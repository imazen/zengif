//! Streaming GIF decoder over a `std::io::Read` reader (`'static`, no stored `Pulse`).

use how_far::Pulse;
use std::io::{BufRead, BufReader, Read};
use whereat::at;

use super::{DecodeEvent, IncrementalDecoder};
use crate::{
    ComposedFrame, ComposedFrameRef, GifError, Limits, Metadata, RawFrame, Repeat, Result, Rgba,
};

/// Streaming GIF decoder over a standard-library reader (`'static`, no stored `Pulse`).
///
/// Decodes and composites one frame at a time. Every work method accepts an
/// optional [`Pulse`] for cooperative cancellation without binding the decoder's
/// lifetime to a request token.
pub struct Decoder<R: Read> {
    reader: BufReader<R>,
    core: IncrementalDecoder,
}

impl<R: Read> Decoder<R> {
    /// Create a decoder and read its GIF header.
    pub fn new(reader: R, limits: Limits, pulse: Option<&dyn Pulse>) -> Result<Self> {
        let mut this = Self {
            reader: BufReader::new(reader),
            core: IncrementalDecoder::new(limits),
        };
        match this.pump(pulse)? {
            DecodeEvent::Header => Ok(this),
            _ => Err(at!(GifError::UnexpectedEof)),
        }
    }

    fn pump(&mut self, pulse: Option<&dyn Pulse>) -> Result<DecodeEvent> {
        if self.core.is_finished() {
            return Ok(DecodeEvent::Done);
        }
        loop {
            if self.reader.buffer().is_empty()
                && let Some(p) = pulse
            {
                p.check()
                    .map_err(|reason| at!(GifError::Cancelled(reason)))?;
            }
            let input = match self.reader.fill_buf() {
                Ok(input) => input,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => &[],
                Err(error) => {
                    return Err(at!(GifError::Io {
                        kind: error.kind(),
                        context: Some("during GIF decoding"),
                    }));
                }
            };
            if input.is_empty() {
                self.core.finish(pulse)?;
                return Ok(DecodeEvent::Done);
            }
            let outcome = self.core.push(input, pulse)?;
            self.reader.consume(outcome.consumed());
            if outcome.event() != DecodeEvent::NeedInput {
                return Ok(outcome.event());
            }
        }
    }

    /// Canvas width.
    #[inline]
    #[must_use]
    pub fn width(&self) -> u16 {
        self.metadata().width()
    }

    /// Canvas height.
    #[inline]
    #[must_use]
    pub fn height(&self) -> u16 {
        self.metadata().height()
    }

    /// Read the metadata collected so far.
    #[inline]
    #[must_use]
    pub fn metadata(&self) -> &Metadata {
        self.core.metadata().expect("constructor reads GIF header")
    }

    /// Animation repeat behavior.
    #[inline]
    #[must_use]
    pub fn repeat(&self) -> Repeat {
        self.metadata().repeat()
    }

    /// Whether decoding has reached the end of the stream.
    #[inline]
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.core.is_finished()
    }

    /// Number of frames decoded so far.
    #[inline]
    #[must_use]
    pub fn frame_index(&self) -> usize {
        self.core.frame_count()
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> &crate::stats::Stats {
        self.core.stats()
    }

    /// Read the next composed frame and copy its canvas for the caller.
    pub fn next_frame(&mut self, pulse: Option<&dyn Pulse>) -> Result<Option<ComposedFrame>> {
        self.read_composed(false, pulse)
    }

    /// Read the next composed frame, taking ownership of the canvas (zero-copy single-frame).
    pub fn next_frame_take(&mut self, pulse: Option<&dyn Pulse>) -> Result<Option<ComposedFrame>> {
        self.read_composed(true, pulse)
    }

    /// Read the next raw wire-level pre-indexed frame.
    pub fn next_raw_frame(&mut self, pulse: Option<&dyn Pulse>) -> Result<Option<RawFrame>> {
        if self.advance_composited_frame(pulse)?.is_none() {
            return Ok(None);
        }
        Ok(self.core.clone_raw_frame())
    }

    fn read_composed(
        &mut self,
        take: bool,
        pulse: Option<&dyn Pulse>,
    ) -> Result<Option<ComposedFrame>> {
        let Some((index, delay)) = self.advance_composited_frame(pulse)? else {
            return Ok(None);
        };
        self.core.composed_frame(index, delay, take).map(Some)
    }

    /// Borrow the next composed frame zero-copy through a callback.
    pub fn with_next_frame<F, T>(&mut self, pulse: Option<&dyn Pulse>, f: F) -> Result<Option<T>>
    where
        F: FnOnce(ComposedFrameRef<'_>) -> T,
    {
        let Some((index, delay)) = self.advance_composited_frame(pulse)? else {
            return Ok(None);
        };
        let width = self.width();
        let height = self.height();
        let pixels = self.core.frame().expect("composited frame canvas");
        Ok(Some(f(ComposedFrameRef {
            index,
            width,
            height,
            delay,
            pixels,
        })))
    }

    #[allow(dead_code)]
    pub(crate) fn canvas_pixels(&self) -> &[Rgba] {
        self.core.pixels()
    }

    pub(crate) fn advance_composited_frame(
        &mut self,
        pulse: Option<&dyn Pulse>,
    ) -> Result<Option<(usize, u16)>> {
        match self.pump(pulse)? {
            DecodeEvent::Frame { index, delay } => Ok(Some((index, delay))),
            DecodeEvent::Done => Ok(None),
            _ => unreachable!("header read by constructor"),
        }
    }

    /// Iterate over composed frames (without per-frame pulse; use [`Self::next_frame`] for cancellation).
    pub fn frames(self) -> FrameIterator<R> {
        FrameIterator { decoder: self }
    }

    /// Collect all remaining composed frames.
    pub fn decode_all(&mut self, pulse: Option<&dyn Pulse>) -> Result<Vec<ComposedFrame>> {
        let mut frames = Vec::new();
        while let Some(frame) = self.next_frame(pulse)? {
            if let Some(p) = pulse {
                p.check()
                    .map_err(|reason| at!(GifError::Cancelled(reason)))?;
            }
            super::push_frame(&mut frames, frame)?;
        }
        Ok(frames)
    }
}

/// Iterator over composed GIF frames.
pub struct FrameIterator<R: Read> {
    decoder: Decoder<R>,
}

impl<R: Read> Iterator for FrameIterator<R> {
    type Item = Result<ComposedFrame>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.decoder.core.has_failed() {
            None
        } else {
            self.decoder.next_frame(None).transpose()
        }
    }
}
