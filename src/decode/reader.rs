use alloc::sync::Arc;
use enough::Stop;
use std::io::{BufRead, BufReader, Read};
use whereat::at;

use super::{DecodeEvent, IncrementalDecoder, incremental::DecodeStop};
use crate::{ComposedFrame, GifError, Limits, Metadata, Repeat, Result, Rgba, Stats};

/// Streaming GIF decoder over a standard-library reader.
///
/// Decodes and composites one frame at a time. The input reader is buffered.
pub struct Decoder<'a, R: Read> {
    reader: BufReader<R>,
    core: IncrementalDecoder<'a>,
}

impl<R: Read> Decoder<'static, R> {
    /// Create a decoder retaining an owned cancellation checker.
    pub fn with_owned_stop(reader: R, limits: Limits, stop: Arc<dyn Stop>) -> Result<Self> {
        Self::with_stop(reader, limits, DecodeStop::Owned(stop))
    }
}

impl<'a, R: Read> Decoder<'a, R> {
    /// Create a decoder and read its header.
    pub fn new(reader: R, limits: Limits, stop: &'a dyn Stop) -> Result<Self> {
        Self::with_stop(reader, limits, DecodeStop::Borrowed(stop))
    }

    fn with_stop(reader: R, limits: Limits, stop: DecodeStop<'a>) -> Result<Self> {
        let mut this = Self {
            reader: BufReader::new(reader),
            core: IncrementalDecoder::with_stop(limits, stop),
        };
        match this.pump()? {
            DecodeEvent::Header => Ok(this),
            _ => Err(at!(GifError::UnexpectedEof)),
        }
    }

    fn pump(&mut self) -> Result<DecodeEvent> {
        if self.core.is_finished() {
            return Ok(DecodeEvent::Done);
        }
        loop {
            if self.reader.buffer().is_empty() {
                self.core.check_stop()?;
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
                self.core.finish()?;
                return Ok(DecodeEvent::Done);
            }
            let (consumed, event) = self.core.push(input)?;
            self.reader.consume(consumed);
            if event != DecodeEvent::NeedInput {
                return Ok(event);
            }
        }
    }

    /// Canvas width.
    pub fn width(&self) -> u16 {
        self.metadata().width
    }

    /// Canvas height.
    pub fn height(&self) -> u16 {
        self.metadata().height
    }

    /// Read the metadata collected so far.
    pub fn metadata(&self) -> &Metadata {
        self.core.metadata().expect("constructor reads GIF header")
    }

    /// Animation repeat behavior.
    pub fn repeat(&self) -> Repeat {
        self.metadata().repeat
    }

    /// Memory statistics.
    pub fn stats(&self) -> &Stats {
        self.core.stats()
    }

    /// Consume the decoder and return its statistics.
    pub fn into_stats(self) -> Stats {
        self.core.into_stats()
    }

    /// Whether decoding has reached the end of the stream.
    pub fn is_finished(&self) -> bool {
        self.core.is_finished()
    }

    /// Number of frames decoded so far.
    pub fn frame_index(&self) -> usize {
        self.core.frame_count()
    }

    /// Read the next composed frame and copy its canvas for the caller.
    pub fn next_frame(&mut self) -> Result<Option<ComposedFrame>> {
        self.read_composed(false)
    }

    /// Read the next composed frame, taking ownership of the canvas.
    ///
    /// Use this when the decoder will be dropped after returning the frame.
    pub fn next_frame_take(&mut self) -> Result<Option<ComposedFrame>> {
        self.read_composed(true)
    }

    fn read_composed(&mut self, take: bool) -> Result<Option<ComposedFrame>> {
        let Some((index, delay)) = self.advance_composited_frame()? else {
            return Ok(None);
        };
        self.core.composed_frame(index, delay, take).map(Some)
    }

    /// Borrow the next composed frame through a callback.
    pub fn with_next_frame<F, T>(&mut self, f: F) -> Result<Option<T>>
    where
        F: FnOnce(usize, u16, &[Rgba]) -> T,
    {
        Ok(self
            .advance_composited_frame()?
            .map(|(index, delay)| f(index, delay, self.canvas_pixels())))
    }

    pub(crate) fn canvas_pixels(&self) -> &[Rgba] {
        self.core.pixels()
    }

    pub(crate) fn advance_composited_frame(&mut self) -> Result<Option<(usize, u16)>> {
        match self.pump()? {
            DecodeEvent::Frame { index, delay } => Ok(Some((index, delay))),
            DecodeEvent::Done => Ok(None),
            _ => unreachable!("header read by constructor"),
        }
    }

    /// Iterate over composed frames.
    pub fn frames(self) -> FrameIterator<'a, R> {
        FrameIterator { decoder: self }
    }

    /// Collect all remaining composed frames.
    pub fn decode_all(&mut self) -> Result<Vec<ComposedFrame>> {
        let mut frames = Vec::new();
        while let Some(frame) = self.next_frame()? {
            self.core.check_stop()?;
            super::push_frame(&mut frames, frame)?;
        }
        Ok(frames)
    }
}

/// Iterator over composed GIF frames.
pub struct FrameIterator<'a, R: Read> {
    decoder: Decoder<'a, R>,
}

impl<R: Read> Iterator for FrameIterator<'_, R> {
    type Item = Result<ComposedFrame>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.decoder.core.has_failed() {
            None
        } else {
            self.decoder.next_frame().transpose()
        }
    }
}
