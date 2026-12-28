//! Minimal GIF wire encoder with fallible allocations, cancellation, comments, and 4-pass interlacing.

use alloc::fmt;
use alloc::vec::Vec;
use core::error;

use weezl::{BitOrder, encode::Encoder as LzwEncoder};

use crate::gif::common::{Block, DisposalMethod, Extension, Frame, Repeat};

/// The image has incorrect properties, making it impossible to encode as a gif.
#[derive(Debug)]
#[non_exhaustive]
pub enum EncodingFormatError {
    /// The image has too many colors.
    TooManyColors,
    /// The image has no color palette which is required.
    MissingColorPalette,
}

impl error::Error for EncodingFormatError {}
impl fmt::Display for EncodingFormatError {
    #[cold]
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyColors => write!(fmt, "the image has too many colors"),
            Self::MissingColorPalette => write!(
                fmt,
                "the GIF format requires a color palette but none was given"
            ),
        }
    }
}

/// Encoding error.
#[derive(Debug)]
#[non_exhaustive]
pub enum EncodingError {
    /// Frame buffer length does not match the declared dimensions.
    FrameBufferLengthMismatch,
    /// Failed to internally allocate a buffer of sufficient size.
    OutOfMemory,
    /// Expected a writer but none found.
    WriterNotFound,
    /// Cancelled via cooperative pulse/stop token.
    Cancelled(enough::StopReason),
    /// Output exceeded configured byte budget.
    OutputTooLarge { size: u64, max: u64 },
    /// Returned if the image is not encodable as a gif.
    Format(EncodingFormatError),
}

impl fmt::Display for EncodingError {
    #[cold]
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FrameBufferLengthMismatch => {
                fmt.write_str("Frame buffer length does not match declared dimensions")
            }
            Self::OutOfMemory => fmt.write_str("Out of Memory"),
            Self::WriterNotFound => fmt.write_str("Writer Not Found"),
            Self::Cancelled(r) => write!(fmt, "Encoding cancelled: {r}"),
            Self::OutputTooLarge { size, max } => {
                write!(fmt, "Output size {size} exceeds limit {max}")
            }
            Self::Format(err) => err.fmt(fmt),
        }
    }
}

impl error::Error for EncodingError {
    #[cold]
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Format(err) => Some(err),
            _ => None,
        }
    }
}

impl From<EncodingFormatError> for EncodingError {
    #[cold]
    fn from(err: EncodingFormatError) -> Self {
        Self::Format(err)
    }
}

/// Extension data.
#[non_exhaustive]
pub enum ExtensionData {
    /// Control extension. Use `ExtensionData::new_control_ext` to construct.
    Control {
        /// Flags.
        flags: u8,
        /// Frame delay.
        delay: u16,
        /// Transparent index.
        trns: u8,
    },
    /// Sets the number of repetitions.
    Repetitions(Repeat),
}

impl ExtensionData {
    /// Constructor for control extension data.
    ///
    /// `delay` is given in units of 10 ms.
    #[must_use]
    pub fn new_control_ext(
        delay: u16,
        dispose: DisposalMethod,
        needs_user_input: bool,
        trns: Option<u8>,
    ) -> Self {
        let mut flags = 0;
        let trns = match trns {
            Some(trns) => {
                flags |= 1;
                trns
            }
            None => 0,
        };
        flags |= u8::from(needs_user_input) << 1;
        flags |= (dispose as u8) << 2;
        Self::Control { flags, delay, trns }
    }
}

/// Header options for the Logical Screen Descriptor.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ScreenDescriptorOptions {
    pub background_color_index: u8,
    pub pixel_aspect_ratio: u8,
}

impl<W: Output> Encoder<W> {
    /// Creates a new encoder with default LSD fields (bg=0, aspect=0).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new(
        w: W,
        width: u16,
        height: u16,
        global_palette: &[u8],
    ) -> Result<Self, EncodingError> {
        Self::with_options(
            w,
            width,
            height,
            global_palette,
            ScreenDescriptorOptions::default(),
        )
    }

    /// Creates a new encoder with explicit Logical Screen Descriptor fields.
    ///
    /// When `global_palette` is empty, the GCT flag (bit 7) is cleared and zero
    /// palette bytes are written (and `background_color_index` is forced to 0 per spec).
    pub(crate) fn with_options(
        w: W,
        width: u16,
        height: u16,
        global_palette: &[u8],
        opts: ScreenDescriptorOptions,
    ) -> Result<Self, EncodingError> {
        Self {
            w: Some(w),
            global_palette: false,
            width,
            height,
            buffer: Vec::new(),
            interlace_scratch: Vec::new(),
        }
        .write_global_palette(global_palette, opts)
    }

    /// Write an extension block that signals a repeat behaviour.
    pub fn set_repeat(&mut self, repeat: Repeat) -> Result<(), EncodingError> {
        self.write_extension(ExtensionData::Repetitions(repeat))
    }

    /// Write a GIF89a Comment Extension (`0x21 0xFE`, chunked in <=255-byte sub-blocks).
    pub fn write_comment(&mut self, comment: &[u8]) -> Result<(), EncodingError> {
        let writer = self.writer()?;
        let sub_blocks = if comment.is_empty() {
            0
        } else {
            comment.len().div_ceil(255)
        };
        writer.reserve(3 + comment.len() + sub_blocks)?;
        writer.write_le(Block::Extension as u8)?;
        writer.write_le(Extension::Comment as u8)?;
        for chunk in comment.chunks(255) {
            writer.write_le(chunk.len() as u8)?;
            writer.write_all(chunk)?;
        }
        writer.write_le(0u8)
    }

    /// Writes the Logical Screen Descriptor and optional Global Color Table.
    fn write_global_palette(
        mut self,
        palette: &[u8],
        opts: ScreenDescriptorOptions,
    ) -> Result<Self, EncodingError> {
        if palette.is_empty() {
            self.global_palette = false;
            // Color resolution = 7 (8 bits/primary), GCT flag = 0, GCT size = 0.
            let flags = 0b0111_0000;
            self.write_screen_desc(flags, 0, opts.pixel_aspect_ratio)?;
            return Ok(self);
        }

        let (palette, padding, table_size) = Self::check_color_table(palette)?;
        self.global_palette = true;
        // GCT flag (0x80) | 8-bit color resolution (0x70) | table_size
        let flags = 0b1111_0000 | table_size;
        self.write_screen_desc(flags, opts.background_color_index, opts.pixel_aspect_ratio)?;
        Self::write_color_table(self.writer()?, palette, padding)?;
        Ok(self)
    }

    /// Writes a frame to the image without cancellation or output byte cap (test helper).
    #[cfg(test)]
    pub fn write_frame(&mut self, frame: &Frame<'_>) -> Result<(), EncodingError> {
        self.write_frame_controlled(frame, &how_far::NoPulse, 0, None)
    }

    /// Writes a frame with cooperative cancellation polling and an optional total output byte cap.
    pub(crate) fn write_frame_controlled(
        &mut self,
        frame: &Frame<'_>,
        pulse: &dyn how_far::Pulse,
        emitted_so_far: u64,
        max_output_bytes: Option<u64>,
    ) -> Result<(), EncodingError> {
        pulse.check().map_err(EncodingError::Cancelled)?;

        let expected = usize::from(frame.width)
            .checked_mul(usize::from(frame.height))
            .ok_or(EncodingError::FrameBufferLengthMismatch)?;
        if frame.buffer.len() != expected {
            return Err(EncodingError::FrameBufferLengthMismatch);
        }

        let palette = match frame.palette.as_deref() {
            Some(palette) => Some(Self::check_color_table(palette)?),
            None if self.global_palette => None,
            None => return Err(EncodingFormatError::MissingColorPalette.into()),
        };
        let table_bytes = palette.map_or(0, |(bytes, padding, _)| bytes.len() + padding * 3);

        // Reorder rows into 4-pass GIF interlace order when requested.
        let pixel_stream: &[u8] = if frame.interlaced && frame.height > 1 {
            interlace_rows(
                &frame.buffer,
                usize::from(frame.width),
                usize::from(frame.height),
                &mut self.interlace_scratch,
                pulse,
            )?;
            &self.interlace_scratch
        } else {
            &frame.buffer
        };

        self.buffer.clear();
        // Overhead before compressed payload: GCE(8) + descriptor(10) + LCT + min_code_size(1) + terminator(1)
        let header_overhead = 20u64.saturating_add(table_bytes as u64);
        let lzw_cap = max_output_bytes.map(|max| {
            let remaining = max.saturating_sub(emitted_so_far.saturating_add(header_overhead));
            // Reserve 1 byte for trailer + sub-block framing overhead (at most ~1/255)
            remaining
        });
        lzw_encode_controlled(
            pixel_stream,
            &mut self.buffer,
            pulse,
            emitted_so_far,
            max_output_bytes,
            lzw_cap,
        )?;

        let compressed = self.buffer.len();
        // Reserve the entire frame before emitting its header:
        // GCE(8) + Image Descriptor(10) + LCT + min_code_size(1) + data + sub-block headers + 0x00(1)
        let sub_block_bytes = compressed.saturating_sub(1);
        let additional = 19 + table_bytes + compressed + sub_block_bytes.div_ceil(255) + 1;
        if let Some(max) = max_output_bytes {
            let projected = emitted_so_far.saturating_add(additional as u64);
            if projected > max {
                return Err(EncodingError::OutputTooLarge {
                    size: projected,
                    max,
                });
            }
        }
        self.writer()?.reserve(additional)?;
        self.write_frame_header(frame, palette)?;
        let writer = self.w.as_mut().ok_or(EncodingError::WriterNotFound)?;
        Self::write_encoded_image_block(writer, &self.buffer)
    }

    fn write_frame_header(
        &mut self,
        frame: &Frame<'_>,
        palette: Option<(&[u8], usize, u8)>,
    ) -> Result<(), EncodingError> {
        self.write_extension(ExtensionData::new_control_ext(
            frame.delay,
            frame.dispose,
            frame.needs_user_input,
            frame.transparent,
        ))?;
        let mut flags = 0;
        if frame.interlaced {
            flags |= 0b0100_0000;
        }
        if let Some((_, _, table_size)) = palette {
            flags |= 0x80 | table_size;
        }
        let mut tmp = tmp_buf::<10>();
        tmp.write_le(Block::Image as u8)?;
        tmp.write_le(frame.left)?;
        tmp.write_le(frame.top)?;
        tmp.write_le(frame.width)?;
        tmp.write_le(frame.height)?;
        tmp.write_le(flags)?;
        let writer = self.writer()?;
        tmp.finish(&mut *writer)?;
        if let Some((palette, padding, _)) = palette {
            Self::write_color_table(writer, palette, padding)?;
        }
        Ok(())
    }

    fn write_encoded_image_block(
        writer: &mut W,
        data_with_min_code_size: &[u8],
    ) -> Result<(), EncodingError> {
        let (&min_code_size, data) = data_with_min_code_size.split_first().unwrap_or((&2, &[]));
        writer.write_le(min_code_size)?;

        let (full, last_block) = data.as_chunks::<0xFF>();
        for full_block in full {
            writer.write_le(0xFFu8)?;
            writer.write_all(full_block)?;
        }
        if !last_block.is_empty() {
            writer.write_le(last_block.len() as u8)?;
            writer.write_all(last_block)?;
        }
        writer.write_le(0u8)
    }

    fn write_color_table(
        writer: &mut W,
        table: &[u8],
        padding: usize,
    ) -> Result<(), EncodingError> {
        writer.write_all(table)?;
        for _ in 0..padding {
            writer.write_all(&[0, 0, 0])?;
        }
        Ok(())
    }

    /// Returns rounded palette slice, number of padding entries, and table size flag.
    fn check_color_table(table: &[u8]) -> Result<(&[u8], usize, u8), EncodingError> {
        let num_colors = table.len() / 3;
        if num_colors == 0 {
            return Err(EncodingError::from(
                EncodingFormatError::MissingColorPalette,
            ));
        }
        if num_colors > 256 {
            return Err(EncodingError::from(EncodingFormatError::TooManyColors));
        }
        let table_size = flag_size(num_colors);
        let padding = (2 << table_size) - num_colors;
        Ok((&table[..num_colors * 3], padding, table_size))
    }

    /// Writes an extension to the image.
    pub fn write_extension(&mut self, extension: ExtensionData) -> Result<(), EncodingError> {
        use self::ExtensionData::*;
        if let Repetitions(Repeat::Finite(0)) = extension {
            return Ok(());
        }
        let writer = self.writer()?;
        writer.write_le(Block::Extension as u8)?;
        match extension {
            Control { flags, delay, trns } => {
                let mut tmp = tmp_buf::<6>();
                tmp.write_le(Extension::Control as u8)?;
                tmp.write_le(4u8)?;
                tmp.write_le(flags)?;
                tmp.write_le(delay)?;
                tmp.write_le(trns)?;
                tmp.finish(&mut *writer)?;
            }
            Repetitions(repeat) => {
                let mut tmp = tmp_buf::<17>();
                tmp.write_le(Extension::Application as u8)?;
                tmp.write_le(11u8)?;
                tmp.write_all(b"NETSCAPE2.0")?;
                tmp.write_le(3u8)?;
                tmp.write_le(1u8)?;
                tmp.write_le(match repeat {
                    Repeat::Finite(no) => no,
                    Repeat::Infinite => 0u16,
                })?;
                tmp.finish(&mut *writer)?;
            }
        }
        writer.write_le(0u8)
    }

    /// Writes the Logical Screen Descriptor (13 bytes: `GIF89a` + LSD).
    fn write_screen_desc(
        &mut self,
        flags: u8,
        bg_index: u8,
        pixel_aspect_ratio: u8,
    ) -> Result<(), EncodingError> {
        let mut tmp = tmp_buf::<13>();
        tmp.write_all(b"GIF89a")?;
        tmp.write_le(self.width)?;
        tmp.write_le(self.height)?;
        tmp.write_le(flags)?;
        tmp.write_le(bg_index)?;
        tmp.write_le(pixel_aspect_ratio)?;
        tmp.finish(self.writer()?)
    }

    /// Gets a reference to the writer instance, if still present.
    pub fn get_ref(&self) -> Option<&W> {
        self.w.as_ref()
    }

    /// Gets a mutable reference to the writer instance, if still present.
    pub fn get_mut(&mut self) -> Option<&mut W> {
        self.w.as_mut()
    }

    /// Finishes writing and returns the underlying writer.
    pub fn into_inner(mut self) -> Result<W, EncodingError> {
        self.write_trailer()?;
        self.w.take().ok_or(EncodingError::WriterNotFound)
    }

    /// Write the final trailer (`0x3B`).
    fn write_trailer(&mut self) -> Result<(), EncodingError> {
        self.writer()?.write_le(Block::Trailer as u8)
    }

    #[inline]
    fn writer(&mut self) -> Result<&mut W, EncodingError> {
        self.w.as_mut().ok_or(EncodingError::WriterNotFound)
    }
}

/// Reorder rows from progressive scanline order into GIF89a 4-pass interlace order.
fn interlace_rows(
    src: &[u8],
    width: usize,
    height: usize,
    dst: &mut Vec<u8>,
    pulse: &dyn how_far::Pulse,
) -> Result<(), EncodingError> {
    dst.clear();
    dst.try_reserve_exact(src.len())
        .map_err(|_| EncodingError::OutOfMemory)?;
    const PASSES: [(usize, usize); 4] = [(0, 8), (4, 8), (2, 4), (1, 2)];
    let mut rows_done = 0usize;
    for &(start, step) in &PASSES {
        let mut y = start;
        while y < height {
            if rows_done.is_multiple_of(64) {
                pulse.check().map_err(EncodingError::Cancelled)?;
            }
            let row_start = y * width;
            dst.extend_from_slice(&src[row_start..row_start + width]);
            rows_done += 1;
            y += step;
        }
    }
    Ok(())
}

/// Chunked, fallible, cancellable LZW encode.
///
/// The first byte pushed into `buffer` is `min_code_size`, followed by LZW bitstream bytes.
fn lzw_encode_controlled(
    data: &[u8],
    buffer: &mut Vec<u8>,
    pulse: &dyn how_far::Pulse,
    emitted_so_far: u64,
    max_output_bytes: Option<u64>,
    lzw_cap: Option<u64>,
) -> Result<(), EncodingError> {
    let mut max_byte = 0u8;
    for chunk in data.chunks(16_384) {
        pulse.check().map_err(EncodingError::Cancelled)?;
        for &byte in chunk {
            if byte > max_byte {
                max_byte = byte;
                if byte > 127 {
                    break;
                }
            }
        }
        if max_byte > 127 {
            break;
        }
    }
    let palette_min_len = u32::from(max_byte) + 1;
    // As per GIF spec: the minimal code size has to be >= 2.
    let min_code_size = palette_min_len.max(4).next_power_of_two().trailing_zeros() as u8;

    let initial_cap = (data.len() / 4).max(64).saturating_add(1);
    buffer
        .try_reserve(initial_cap)
        .map_err(|_| EncodingError::OutOfMemory)?;
    buffer.push(min_code_size);

    let mut enc = LzwEncoder::new(BitOrder::Lsb, min_code_size);
    const IN_CHUNK: usize = 16_384;
    const OUT_CHUNK: usize = 16_384;
    let mut out_scratch = [0u8; OUT_CHUNK];

    let mut pos = 0usize;
    while pos < data.len() {
        pulse.check().map_err(EncodingError::Cancelled)?;
        let end = (pos + IN_CHUNK).min(data.len());
        let mut slice = &data[pos..end];
        while !slice.is_empty() {
            pulse.check().map_err(EncodingError::Cancelled)?;
            let res = enc.encode_bytes(slice, &mut out_scratch);
            if res.consumed_out > 0 {
                if let (Some(cap), Some(max)) = (lzw_cap, max_output_bytes) {
                    let next_len = (buffer.len() as u64).saturating_add(res.consumed_out as u64);
                    if next_len > cap {
                        return Err(EncodingError::OutputTooLarge {
                            size: emitted_so_far.saturating_add(next_len),
                            max,
                        });
                    }
                }
                buffer
                    .try_reserve(res.consumed_out)
                    .map_err(|_| EncodingError::OutOfMemory)?;
                buffer.extend_from_slice(&out_scratch[..res.consumed_out]);
            }
            slice = &slice[res.consumed_in..];
            if res.consumed_in == 0 && res.consumed_out == 0 {
                break;
            }
        }
        pos = end;
    }

    // Mark stream ended so the next encode_bytes flushes pending bits + EOI code.
    enc.finish();
    loop {
        pulse.check().map_err(EncodingError::Cancelled)?;
        let res = enc.encode_bytes(&[], &mut out_scratch);
        if res.consumed_out > 0 {
            if let (Some(cap), Some(max)) = (lzw_cap, max_output_bytes) {
                let next_len = (buffer.len() as u64).saturating_add(res.consumed_out as u64);
                if next_len > cap {
                    return Err(EncodingError::OutputTooLarge {
                        size: emitted_so_far.saturating_add(next_len),
                        max,
                    });
                }
            }
            buffer
                .try_reserve(res.consumed_out)
                .map_err(|_| EncodingError::OutOfMemory)?;
            buffer.extend_from_slice(&out_scratch[..res.consumed_out]);
        }
        if matches!(res.status, Ok(weezl::LzwStatus::Done)) || res.consumed_out == 0 {
            break;
        }
    }

    Ok(())
}

/// GIF encoder.
pub struct Encoder<W: Output> {
    w: Option<W>,
    global_palette: bool,
    width: u16,
    height: u16,
    buffer: Vec<u8>,
    interlace_scratch: Vec<u8>,
}

impl<W: Output> Drop for Encoder<W> {
    fn drop(&mut self) {
        if self.w.is_some() {
            let _ = self.write_trailer();
        }
    }
}

// Color table size converted to flag bits
fn flag_size(size: usize) -> u8 {
    (size.clamp(2, 255).next_power_of_two().trailing_zeros() - 1) as u8
}

#[test]
fn test_flag_size() {
    #[rustfmt::skip]
    fn expected(size: usize) -> u8 {
        match size {
            0  ..=2   => 0,
            3  ..=4   => 1,
            5  ..=8   => 2,
            9  ..=16  => 3,
            17 ..=32  => 4,
            33 ..=64  => 5,
            65 ..=128 => 6,
            129..=256 => 7,
            _ => 7
        }
    }

    for i in 0..300 {
        assert_eq!(flag_size(i), expected(i));
    }
    for i in 4..=255u8 {
        let expected = match flag_size(1 + i as usize) + 1 {
            1 => 2,
            n => n,
        };
        let actual = (u32::from(i) + 1)
            .max(4)
            .next_power_of_two()
            .trailing_zeros() as u8;
        assert_eq!(actual, expected);
    }
}

/// Private byte output used by Vec-backed encoders and fixed-size headers.
pub(crate) trait Output {
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), EncodingError>;

    fn reserve(&mut self, _additional: usize) -> Result<(), EncodingError> {
        Ok(())
    }

    #[inline]
    fn write_le(&mut self, value: impl LittleEndian) -> Result<(), EncodingError> {
        value.write(self)
    }
}

pub(crate) trait LittleEndian {
    fn write(self, output: &mut (impl Output + ?Sized)) -> Result<(), EncodingError>;
}

impl LittleEndian for u8 {
    #[inline]
    fn write(self, output: &mut (impl Output + ?Sized)) -> Result<(), EncodingError> {
        output.write_all(&[self])
    }
}

impl LittleEndian for u16 {
    #[inline]
    fn write(self, output: &mut (impl Output + ?Sized)) -> Result<(), EncodingError> {
        output.write_all(&self.to_le_bytes())
    }
}

impl Output for Vec<u8> {
    #[inline]
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), EncodingError> {
        Output::reserve(self, bytes.len())?;
        self.extend_from_slice(bytes);
        Ok(())
    }

    #[inline]
    fn reserve(&mut self, additional: usize) -> Result<(), EncodingError> {
        self.try_reserve(additional)
            .map_err(|_| EncodingError::OutOfMemory)
    }
}

impl<T: Output + ?Sized> Output for &mut T {
    #[inline]
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), EncodingError> {
        (**self).write_all(bytes)
    }

    #[inline]
    fn reserve(&mut self, additional: usize) -> Result<(), EncodingError> {
        (**self).reserve(additional)
    }
}

struct Buf<const N: usize> {
    buf: [u8; N],
    pos: usize,
}

impl<const N: usize> Output for Buf<N> {
    #[inline(always)]
    fn write_all(&mut self, buf: &[u8]) -> Result<(), EncodingError> {
        let end = self.pos + buf.len();
        self.buf[self.pos..end].copy_from_slice(buf);
        self.pos = end;
        Ok(())
    }
}

fn tmp_buf<const N: usize>() -> Buf<N> {
    Buf {
        buf: [0; N],
        pos: 0,
    }
}

impl<const N: usize> Buf<N> {
    #[inline(always)]
    fn finish(&self, mut w: impl Output) -> Result<(), EncodingError> {
        debug_assert_eq!(self.pos, N);
        w.write_all(&self.buf)
    }
}

#[test]
fn error_cast() {
    use alloc::boxed::Box;
    let _: Box<dyn error::Error> =
        EncodingError::from(EncodingFormatError::MissingColorPalette).into();
}
