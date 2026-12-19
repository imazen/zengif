//! Pulling frames from a resident slice uses the byte-fed decoder directly.

use alloc::sync::Arc;
use enough::Stop;
use whereat::at;
use zenpixels::{PixelBuf, PixelView};

use super::{DecodeEvent, IncrementalDecoder, incremental::DecodeStop};
use crate::{GifError, Limits, Metadata, Result, Rgba};

pub(crate) struct SliceDecoder<'a, T> {
    input: T,
    offset: usize,
    core: IncrementalDecoder<'a>,
}

impl<T: AsRef<[u8]>> SliceDecoder<'static, T> {
    pub(crate) fn with_owned_stop(data: T, limits: Limits, stop: Arc<dyn Stop>) -> Result<Self> {
        Self::with_stop(data, limits, DecodeStop::Owned(stop))
    }
}

impl<'a, T: AsRef<[u8]>> SliceDecoder<'a, T> {
    pub(crate) fn new(data: T, limits: Limits, stop: &'a dyn Stop) -> Result<Self> {
        Self::with_stop(data, limits, DecodeStop::Borrowed(stop))
    }

    fn with_stop(data: T, limits: Limits, stop: DecodeStop<'a>) -> Result<Self> {
        limits.check_file_size(data.as_ref().len() as u64)?;
        let mut this = Self {
            input: data,
            offset: 0,
            core: IncrementalDecoder::with_stop(limits, stop),
        };
        match this.advance()? {
            DecodeEvent::Header => Ok(this),
            _ => Err(at!(GifError::UnexpectedEof)),
        }
    }

    fn advance(&mut self) -> Result<DecodeEvent> {
        let (used, event) = self.core.push(&self.input.as_ref()[self.offset..])?;
        self.offset += used;
        if event == DecodeEvent::NeedInput {
            self.core.finish()?;
            Ok(DecodeEvent::Done)
        } else {
            Ok(event)
        }
    }

    pub(crate) fn metadata(&self) -> &Metadata {
        self.core.metadata().expect("constructor reads GIF header")
    }

    pub(crate) fn width(&self) -> u16 {
        self.metadata().width
    }

    pub(crate) fn height(&self) -> u16 {
        self.metadata().height
    }

    pub(crate) fn advance_composited_frame(&mut self) -> Result<Option<(usize, u16)>> {
        match self.advance()? {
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

    pub(crate) fn take_next_canvas(&mut self) -> Result<Option<PixelBuf>> {
        if self.advance_composited_frame()?.is_some() {
            Ok(Some(self.core.take_canvas()))
        } else {
            Ok(None)
        }
    }
}
