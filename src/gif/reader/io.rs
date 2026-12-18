use super::{
    DecodeOptions, Decoded, DecodingError, MemoryLimit, OutputBuffer, PLTE_CHANNELS,
    StreamingDecoder, converter::read_into_buffer,
};
use alloc::vec::Vec;
use core::mem;
use std::io;
use std::io::prelude::*;

use crate::gif::common::{Block, Frame};
use crate::gif::{AnyExtension, Extension, Repeat};

struct ReadDecoder<R: Read> {
    reader: io::BufReader<R>,
    decoder: StreamingDecoder,
    at_eof: bool,
}

impl<R: Read> ReadDecoder<R> {
    #[inline(never)]
    fn decode_next(
        &mut self,
        write_into: &mut OutputBuffer<'_>,
    ) -> Result<Option<Decoded>, DecodingError> {
        while !self.at_eof {
            let (consumed, result) = {
                let buf = self.reader.fill_buf()?;
                if buf.is_empty() {
                    return Err(DecodingError::UnexpectedEof);
                }

                self.decoder.update(buf, write_into)?
            };
            self.reader.consume(consumed);
            match result {
                Decoded::Nothing => (),
                Decoded::BlockStart(Block::Trailer) => {
                    self.at_eof = true;
                }
                result => return Ok(Some(result)),
            }
        }
        Ok(None)
    }

    fn decode_next_bytes(&mut self, out: &mut OutputBuffer<'_>) -> Result<usize, DecodingError> {
        match self.decode_next(out)? {
            Some(Decoded::PixelBytes(len)) => Ok(len.get()),
            Some(Decoded::DataEnd) => Ok(0),
            _ => Err(DecodingError::format("unexpected data")),
        }
    }
}
/// Headers for supported extensions.
const EXT_NAME_XMP: &[u8] = b"XMP DataXMP";
const EXT_NAME_ICC: &[u8] = b"ICCRGBG1012";
const COMMENT_EXTENSION: AnyExtension = AnyExtension(Extension::Comment as u8);

/// State when parsing application extension
#[derive(Debug)]
enum AppExtensionState {
    /// Waiting for app name
    None,
    Loop(u8),
    Xmp,
    Icc,
    Skip,
}

#[allow(dead_code)]
/// GIF decoder. Create [`DecodeOptions`] to get started, and call [`DecodeOptions::read_info`].
pub struct Decoder<R: Read> {
    decoder: ReadDecoder<R>,
    global_palette: Option<Vec<u8>>,
    memory_limit: MemoryLimit,
    bg_color: Option<u8>,
    repeat: Repeat,
    loop_priority: u8,
    pending_comment: Vec<u8>,
    comments: Vec<alloc::string::String>,
    comment_storage: u64,
    comment_limit: Option<u64>,
    current_frame: Frame<'static>,
    app_extension_state: AppExtensionState,
    /// XMP metadata bytes.
    xmp_metadata: Option<Vec<u8>>,
    /// ICC profile bytes.
    icc_profile: Option<Vec<u8>>,
}

impl<R> Decoder<R>
where
    R: Read,
{
    pub(super) fn with_no_init(
        reader: R,
        decoder: StreamingDecoder,
        options: DecodeOptions,
    ) -> Self {
        Self {
            decoder: ReadDecoder {
                reader: io::BufReader::new(reader),
                decoder,
                at_eof: false,
            },
            bg_color: None,
            global_palette: None,
            memory_limit: options.memory_limit.clone(),
            repeat: Repeat::default(),
            loop_priority: 0,
            pending_comment: Vec::new(),
            comments: Vec::new(),
            comment_storage: 0,
            comment_limit: options.comment_limit,
            current_frame: Frame::default(),
            app_extension_state: AppExtensionState::None,
            xmp_metadata: None,
            icc_profile: None,
        }
    }

    pub(super) fn init(mut self) -> Result<Self, DecodingError> {
        const APP_EXTENSION: AnyExtension = AnyExtension(Extension::Application as u8);
        loop {
            match self.decoder.decode_next(&mut OutputBuffer::None)? {
                Some(Decoded::BackgroundColor(bg_color)) => {
                    self.bg_color = Some(bg_color);
                }
                Some(Decoded::GlobalPalette(palette)) => {
                    self.global_palette = (!palette.is_empty()).then(|| palette.into_vec());
                }
                Some(Decoded::SubBlock {
                    ext: APP_EXTENSION,
                    is_last,
                }) => {
                    self.read_application_extension(is_last)?;
                }
                Some(Decoded::SubBlock {
                    ext: COMMENT_EXTENSION,
                    is_last,
                }) => {
                    self.read_comment(is_last)?;
                }
                Some(Decoded::HeaderEnd) => break,
                Some(_) => {
                    // There will be extra events when parsing application extension
                    continue;
                }
                None => {
                    return Err(DecodingError::format(
                        "file does not contain any image data",
                    ));
                }
            }
        }
        // If the background color is invalid, ignore it
        if let Some(palette) = self.global_palette.as_deref()
            && self.bg_color.unwrap_or(0) as usize >= palette.len() / PLTE_CHANNELS
        {
            self.bg_color = None;
        }
        Ok(self)
    }

    fn read_application_extension(&mut self, is_last: bool) -> Result<(), DecodingError> {
        let data = self.decoder.decoder.last_ext_sub_block();
        match self.app_extension_state {
            AppExtensionState::None => {
                // GIF spec requires len == 11
                self.app_extension_state = match data {
                    identifier if crate::gif::loop_extension_priority(identifier) != 0 => {
                        AppExtensionState::Loop(crate::gif::loop_extension_priority(identifier))
                    }
                    EXT_NAME_XMP => {
                        self.xmp_metadata = Some(Vec::new());
                        AppExtensionState::Xmp
                    }
                    EXT_NAME_ICC => {
                        self.icc_profile = Some(Vec::new());
                        AppExtensionState::Icc
                    }
                    _ => AppExtensionState::Skip,
                }
            }
            AppExtensionState::Loop(priority) => {
                if let [1, lo, hi] = *data
                    && priority >= self.loop_priority
                {
                    self.loop_priority = priority;
                    let repeat = u16::from_le_bytes([lo, hi]);
                    self.repeat = if repeat == 0 {
                        Repeat::Infinite
                    } else {
                        Repeat::Finite(repeat)
                    };
                }
                self.app_extension_state = AppExtensionState::Skip;
            }
            AppExtensionState::Xmp => {
                if let Some(xmp_metadata) = &mut self.xmp_metadata {
                    // XMP is not written as a valid "pascal-string", so we need to stitch together
                    // the text from our collected sublock-lengths.
                    self.memory_limit
                        .try_reserve(xmp_metadata, 1 + data.len())?;
                    xmp_metadata.push(data.len() as u8);
                    xmp_metadata.extend_from_slice(data);
                    if is_last {
                        // XMP adds a "ramp" of 257 bytes to the end of the metadata to let the "pascal-strings"
                        // parser converge to the null byte. The ramp looks like "0x01, 0xff, .., 0x01, 0x00".
                        // For convenience and to allow consumers to not be bothered with this implementation detail,
                        // we cut the ramp.
                        const RAMP_SIZE: usize = 257;
                        if xmp_metadata.len() >= RAMP_SIZE
                            && xmp_metadata.ends_with(&[0x03, 0x02, 0x01, 0x00])
                            && xmp_metadata[xmp_metadata.len() - RAMP_SIZE..]
                                .starts_with(&[0x01, 0x0ff])
                        {
                            xmp_metadata.truncate(xmp_metadata.len() - RAMP_SIZE);
                        }
                    }
                }
            }
            AppExtensionState::Icc => {
                if let Some(icc) = &mut self.icc_profile {
                    self.memory_limit.try_reserve(icc, data.len())?;
                    icc.extend_from_slice(data);
                }
            }
            AppExtensionState::Skip => {}
        };
        if is_last {
            self.app_extension_state = AppExtensionState::None;
        }
        Ok(())
    }

    fn check_comment_storage(
        limit: Option<u64>,
        stored: u64,
        additional: usize,
    ) -> Result<(), DecodingError> {
        if limit.is_some_and(|limit| stored.saturating_add(additional as u64) > limit) {
            return Err(DecodingError::MemoryLimit);
        }
        Ok(())
    }

    fn read_comment(&mut self, is_last: bool) -> Result<(), DecodingError> {
        use alloc::string::String;
        let payload = self.decoder.decoder.last_ext_sub_block();
        let slot = core::mem::size_of::<String>();
        let bytes = self.pending_comment.len().saturating_add(payload.len());
        Self::check_comment_storage(
            self.comment_limit,
            self.comment_storage,
            bytes.saturating_add(slot),
        )?;
        if bytes > self.pending_comment.capacity() {
            let cap = self
                .comment_limit
                .unwrap_or(u64::MAX)
                .saturating_sub(self.comment_storage)
                .saturating_sub(slot as u64);
            let target = bytes.max(self.pending_comment.capacity().saturating_mul(2));
            let target = target.min(usize::try_from(cap).unwrap_or(usize::MAX));
            self.pending_comment
                .try_reserve_exact(target - self.pending_comment.len())
                .map_err(|_| DecodingError::OutOfMemory)?;
        }
        self.pending_comment.extend_from_slice(payload);
        if !is_last {
            return Ok(());
        }
        let comment = match String::from_utf8(mem::take(&mut self.pending_comment)) {
            Ok(comment) => comment,
            Err(error) => {
                let source = error.into_bytes();
                let len: usize = source
                    .utf8_chunks()
                    .map(|chunk| chunk.valid().len() + 3 * usize::from(!chunk.invalid().is_empty()))
                    .sum();
                Self::check_comment_storage(
                    self.comment_limit,
                    self.comment_storage,
                    source.capacity().saturating_add(len).saturating_add(slot),
                )?;
                let mut comment = String::new();
                comment
                    .try_reserve_exact(len)
                    .map_err(|_| DecodingError::OutOfMemory)?;
                for chunk in source.utf8_chunks() {
                    comment.push_str(chunk.valid());
                    if !chunk.invalid().is_empty() {
                        comment.push(char::REPLACEMENT_CHARACTER);
                    }
                }
                comment
            }
        };
        self.comments
            .try_reserve_exact(1)
            .map_err(|_| DecodingError::OutOfMemory)?;
        self.comment_storage += (comment.capacity() + slot) as u64;
        self.comments.push(comment);
        Ok(())
    }

    pub(crate) fn set_comment_limit(&mut self, limit: Option<u64>) {
        self.comment_limit = limit;
    }

    pub(crate) fn take_comments(&mut self) -> (Vec<alloc::string::String>, u64) {
        (
            mem::take(&mut self.comments),
            mem::take(&mut self.comment_storage),
        )
    }

    /// Returns the next frame info
    pub fn next_frame_info(&mut self) -> Result<Option<&Frame<'static>>, DecodingError> {
        loop {
            match self.decoder.decode_next(&mut OutputBuffer::None)? {
                Some(Decoded::FrameMetadata) => {
                    self.current_frame = self.decoder.decoder.current_frame_mut().take();
                    if self.current_frame.palette.is_none() && self.global_palette().is_none() {
                        return Err(DecodingError::format(
                            "no color table available for current frame",
                        ));
                    }
                    break;
                }
                Some(Decoded::SubBlock {
                    ext: COMMENT_EXTENSION,
                    is_last,
                }) => {
                    self.read_comment(is_last)?;
                }
                Some(_) => (),
                None => return Ok(None),
            }
        }
        Ok(Some(&self.current_frame))
    }

    /// Reads the data of the current frame into a pre-allocated buffer.
    ///
    /// `Self::next_frame_info` needs to be called beforehand.
    /// The buffer must hold one byte per frame pixel.
    /// Deinterlaces the result.
    pub fn read_into_buffer(&mut self, buf: &mut [u8]) -> Result<(), DecodingError> {
        read_into_buffer(&self.current_frame, buf, &mut |out| {
            self.decoder.decode_next_bytes(out)
        })
    }

    /// The global color palette
    pub fn global_palette(&self) -> Option<&[u8]> {
        self.global_palette.as_deref()
    }

    /// Width of the image
    #[inline]
    pub fn width(&self) -> u16 {
        self.decoder.decoder.width()
    }

    /// Height of the image
    #[inline]
    pub fn height(&self) -> u16 {
        self.decoder.decoder.height()
    }

    /// Index of the background color in the global palette
    ///
    /// In practice this is not used, and the background is
    /// always transparent
    pub fn bg_color(&self) -> Option<usize> {
        self.bg_color.map(|v| v as usize)
    }

    /// Number of loop repetitions
    #[inline]
    pub fn repeat(&self) -> Repeat {
        self.repeat
    }
}
