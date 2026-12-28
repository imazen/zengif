//! Pulling frames from a resident slice uses the byte-fed decoder directly (`'static`).

use how_far::Pulse;
use whereat::at;
use zenpixels::{PixelBuf, PixelView};

use super::{DecodeEvent, IncrementalDecoder};
use crate::{GifError, Limits, Metadata, Result, Rgba};

pub(crate) struct SliceDecoder<T> {
    input: T,
    offset: usize,
    core: IncrementalDecoder,
}

impl<T: AsRef<[u8]>> SliceDecoder<T> {
    pub(crate) fn new(data: T, limits: Limits, pulse: Option<&dyn Pulse>) -> Result<Self> {
        limits.check_file_size(data.as_ref().len() as u64)?;
        let mut this = Self {
            input: data,
            offset: 0,
            core: IncrementalDecoder::new(limits),
        };
        match this.advance(pulse)? {
            DecodeEvent::Header => Ok(this),
            _ => Err(at!(GifError::UnexpectedEof)),
        }
    }

    fn advance(&mut self, pulse: Option<&dyn Pulse>) -> Result<DecodeEvent> {
        let outcome = self.core.push(&self.input.as_ref()[self.offset..], pulse)?;
        self.offset += outcome.consumed();
        if outcome.event() == DecodeEvent::NeedInput {
            self.core.finish(pulse)?;
            Ok(DecodeEvent::Done)
        } else {
            Ok(outcome.event())
        }
    }

    pub(crate) fn metadata(&self) -> &Metadata {
        self.core.metadata().expect("constructor reads GIF header")
    }

    pub(crate) fn width(&self) -> u16 {
        self.metadata().width()
    }

    pub(crate) fn height(&self) -> u16 {
        self.metadata().height()
    }

    pub(crate) fn advance_composited_frame(
        &mut self,
        pulse: Option<&dyn Pulse>,
    ) -> Result<Option<(usize, u16)>> {
        match self.advance(pulse)? {
            DecodeEvent::Frame { index, delay } => Ok(Some((index, delay))),
            DecodeEvent::Done => Ok(None),
            _ => unreachable!("header read by constructor"),
        }
    }

    pub(crate) fn canvas_pixels(&self) -> &[Rgba] {
        self.core.pixels()
    }

    pub(crate) fn canvas_view(&self) -> PixelView<'_> {
        self.core.frame().expect("frame canvas")
    }

    pub(crate) fn copy_canvas(&self) -> Result<PixelBuf> {
        self.core.copy_canvas()
    }

    pub(crate) fn take_next_canvas(
        &mut self,
        pulse: Option<&dyn Pulse>,
    ) -> Result<Option<PixelBuf>> {
        if self.advance_composited_frame(pulse)?.is_some() {
            Ok(Some(self.core.take_canvas()))
        } else {
            Ok(None)
        }
    }
}
