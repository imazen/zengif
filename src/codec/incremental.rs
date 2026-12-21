//! Drive the byte-fed core through zencodec's still-image sink protocol.

use alloc::sync::Arc;
use whereat::At;
use zencodec::decode::{
    BatchMeta, DecodeRowSink, Event, IncrementalDecode, Input, InputRequest, MetadataUpdate,
    OutputInfo, Progress, StepError,
};
use zencodec::{CodecError, ImageFormat, ImageInfo, Pulse, SharedPulse};
use zenpixels::PixelFormat;

use crate::{DecodeEvent, GifError, IncrementalDecoder, Limits};

use super::{GifPreferences, convert_decoded_format, orient_pixel_buf};

pub(super) struct IncrementalGif {
    decoder: IncrementalDecoder<'static>,
    preferences: GifPreferences,
    orientation: zencodec::Orientation,
    info: Option<ImageInfo>,
    output: Option<OutputInfo>,
    need: Option<InputRequest>,
    offset: u64,
    max_file_size: Option<u64>,
}

impl IncrementalGif {
    pub(super) fn new(
        limits: Limits,
        pulse: SharedPulse,
        preferred: &[PixelFormat],
        orientation: zencodec::Orientation,
    ) -> Self {
        let max_file_size = limits.max_file_size;
        Self {
            decoder: IncrementalDecoder::with_owned_stop(limits, Arc::new(pulse)),
            preferences: GifPreferences::new(preferred),
            orientation,
            info: None,
            output: None,
            need: None,
            offset: 0,
            max_file_size,
        }
    }
}

impl IncrementalDecode for IncrementalGif {
    type Error = At<CodecError>;

    fn step(
        &mut self,
        input: Input<'_>,
        sink: &mut dyn DecodeRowSink,
        pulse: Option<&dyn Pulse>,
    ) -> core::result::Result<Progress, StepError<Self::Error>> {
        self.need = None;
        if let Some(pulse) = pulse {
            pulse.check()?;
        }
        if let Some(info) = &self.output {
            sink.finish().map_err(StepError::Sink)?;
            return Ok(Progress::new(0, Event::Done(info.clone())));
        }
        if let (Some(size), Some(max)) = (input.total_len, self.max_file_size)
            && size > max
        {
            return Err(StepError::Codec(
                GifError::FileTooLarge { size, max }.into(),
            ));
        }
        if input.offset != self.offset {
            self.need = Some(InputRequest::at_least(self.offset, 1));
            return Ok(Progress::need(0));
        }
        let (consumed, event) = self
            .decoder
            .push_with_stop(input.bytes, pulse.map(|pulse| pulse as &dyn enough::Stop))
            .map_err(step_error)?;
        self.offset += consumed as u64;
        let event = match event {
            DecodeEvent::Header => {
                let metadata = self.decoder.metadata().expect("GIF header event");
                let (w, h) = self
                    .orientation
                    .output_dimensions(u32::from(metadata.width), u32::from(metadata.height));
                self.info = Some(ImageInfo::new(w, h, ImageFormat::Gif).with_alpha(true));
                Event::Metadata(MetadataUpdate::HeaderReady)
            }
            DecodeEvent::Frame { .. } => {
                let target = self.preferences.for_canvas(self.decoder.pixels());
                let pixels = convert_decoded_format(self.decoder.take_canvas(), target);
                let stop: &dyn enough::Stop = match pulse {
                    Some(p) => p,
                    None => &enough::Unstoppable,
                };
                let pixels =
                    orient_pixel_buf(pixels, self.orientation, stop).map_err(StepError::Codec)?;
                let (w, h) = (pixels.width(), pixels.height());
                let format = pixels.as_view().format().clone();
                let meta = BatchMeta::final_rows(0);
                sink.begin(w, h, format.clone()).map_err(StepError::Sink)?;
                sink.push_rows(meta, pixels.as_view())
                    .map_err(StepError::Sink)?;
                self.output = Some(
                    OutputInfo::full_decode(w, h, format)
                        .with_orientation_applied(self.orientation),
                );
                Event::Rows { meta, rows: h }
            }
            DecodeEvent::NeedInput if !input.reaches_end() => {
                self.need = Some(InputRequest::at_least(self.offset, 1));
                Event::Need
            }
            DecodeEvent::NeedInput | DecodeEvent::Done => {
                return Err(StepError::Codec(GifError::UnexpectedEof.into()));
            }
        };
        Ok(Progress::new(consumed, event))
    }

    fn requested(&self) -> &[InputRequest] {
        self.need.as_slice()
    }

    fn info(&self) -> Option<&ImageInfo> {
        self.info.as_ref()
    }

    fn output_pixel_format(&self) -> Option<PixelFormat> {
        self.output.as_ref().map(|info| info.native_format.clone())
    }

    fn streams_before_eof(&self) -> Option<bool> {
        Some(true)
    }
}

fn step_error(error: At<GifError>) -> StepError<At<CodecError>> {
    if let GifError::Cancelled(reason) = error.error() {
        StepError::Cancelled(*reason)
    } else {
        StepError::Codec(CodecError::of(error))
    }
}
