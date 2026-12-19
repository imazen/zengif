use super::{
    DecodeOptions, Decoded, DecodingError, MemoryLimit, OutputBuffer, PLTE_CHANNELS,
    StreamingDecoder,
};
use alloc::{string::String, vec::Vec};
use core::mem;

use crate::gif::common::Frame;
use crate::gif::{AnyExtension, Extension, Repeat};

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

pub(crate) struct Parser {
    decoder: StreamingDecoder,
    global_palette: Option<Vec<u8>>,
    in_header: bool,
    memory_limit: MemoryLimit,
    bg_color: Option<u8>,
    repeat: Repeat,
    loop_priority: u8,
    pending_comment: Vec<u8>,
    comments: Vec<alloc::string::String>,
    comment_storage: u64,
    comment_limit: Option<u64>,
    app_extension_state: AppExtensionState,
    /// XMP metadata bytes.
    xmp_metadata: Option<Vec<u8>>,
    /// ICC profile bytes.
    icc_profile: Option<Vec<u8>>,
}

impl Parser {
    pub(crate) fn new(options: DecodeOptions) -> Self {
        Self {
            decoder: StreamingDecoder::with_options(&options),
            in_header: true,
            bg_color: None,
            global_palette: None,
            memory_limit: options.memory_limit.clone(),
            repeat: Repeat::default(),
            loop_priority: 0,
            pending_comment: Vec::new(),
            comments: Vec::new(),
            comment_storage: 0,
            comment_limit: options.comment_limit,
            app_extension_state: AppExtensionState::None,
            xmp_metadata: None,
            icc_profile: None,
        }
    }

    pub(crate) fn update(
        &mut self,
        input: &[u8],
        out: &mut OutputBuffer<'_>,
    ) -> Result<(usize, Decoded), DecodingError> {
        const APP_EXTENSION: AnyExtension = AnyExtension(Extension::Application as u8);
        let (consumed, event) = self.decoder.update(input, out)?;
        match event {
            Decoded::BackgroundColor(color) => self.bg_color = Some(color),
            Decoded::GlobalPalette(palette) => {
                self.global_palette = (!palette.is_empty()).then(|| palette.into_vec());
                return Ok((consumed, Decoded::Nothing));
            }
            Decoded::SubBlock {
                ext: APP_EXTENSION,
                is_last,
            } if self.in_header => {
                self.read_application_extension(is_last)?;
            }
            Decoded::SubBlock {
                ext: COMMENT_EXTENSION,
                is_last,
            } => self.read_comment(is_last)?,
            Decoded::HeaderEnd => {
                self.in_header = false;
                if let Some(palette) = self.global_palette.as_deref()
                    && usize::from(self.bg_color.unwrap_or(0)) >= palette.len() / PLTE_CHANNELS
                {
                    self.bg_color = None;
                }
            }
            _ => {}
        }
        Ok((consumed, event))
    }

    pub(crate) fn take_frame(&mut self) -> Result<Frame<'static>, DecodingError> {
        let frame = self.decoder.current_frame_mut().take();
        if frame.palette.is_none() && self.global_palette.is_none() {
            return Err(DecodingError::format(
                "no color table available for current frame",
            ));
        }
        Ok(frame)
    }

    pub(crate) fn global_palette(&self) -> Option<&[u8]> {
        self.global_palette.as_deref()
    }

    pub(crate) fn bg_color(&self) -> Option<u8> {
        self.bg_color
    }

    pub(crate) fn repeat(&self) -> Repeat {
        self.repeat
    }

    fn read_application_extension(&mut self, is_last: bool) -> Result<(), DecodingError> {
        let data = self.decoder.last_ext_sub_block();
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
        let payload = self.decoder.last_ext_sub_block();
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

    pub(crate) fn take_comments(&mut self) -> (Vec<String>, u64) {
        (
            mem::take(&mut self.comments),
            mem::take(&mut self.comment_storage),
        )
    }
}
