//! Private GIF parser and writer from image-rs/image-gif.
#![allow(dead_code, unused_imports)] // Retain the upstream implementation for straightforward updates.
#![allow(clippy::manual_range_contains, clippy::new_without_default)]

mod common;
mod encoder;
mod reader;

pub use crate::gif::common::{AnyExtension, DisposalMethod, Extension, Frame, Repeat};

pub(crate) use crate::gif::common::Block;
pub use crate::gif::reader::DecodeOptions;
pub use crate::gif::reader::DecodingError;
pub use crate::gif::reader::MemoryLimit;
pub(crate) use crate::gif::reader::{Decoded, InterlaceIterator, OutputBuffer, Parser};

pub(crate) use crate::gif::encoder::ScreenDescriptorOptions;
pub use crate::gif::encoder::{Encoder, EncodingError, ExtensionData};

// NETSCAPE takes precedence when a file contains both loop extensions.
pub(crate) fn loop_extension_priority(identifier: &[u8]) -> u8 {
    match identifier {
        b"NETSCAPE2.0" => 2,
        b"ANIMEXTS1.0" => 1,
        _ => 0,
    }
}

/// Low-level, advanced decoder. Prefer [`Decoder`] instead, which can stream frames too.
pub mod streaming_decoder {
    #[cfg(test)]
    pub use crate::gif::reader::{Decoded, OutputBuffer, StreamingDecoder};
}

#[cfg(test)]
mod tests {
    use super::streaming_decoder::{Decoded, OutputBuffer, StreamingDecoder};

    #[test]
    fn alloc_parser_decodes_interlaced_indices_from_single_byte_chunks() {
        let gif = b"GIF89a\x02\0\x06\0\x81\0\0\0\0\0\xff\0\0\0\xff\0\0\0\xff\x2c\0\0\0\0\x02\0\x06\0\x40\x02\x05\x8c\x71\x22\x08\x05\0\x3b";
        let mut decoder = StreamingDecoder::new();
        let mut indices = [0; 12];
        let mut input_at = 0;
        let mut output_at = 0;
        for _ in 0..gif.len() + indices.len() + 16 {
            let input = &gif[input_at..input_at + 1];
            let mut output = OutputBuffer::Slice(&mut indices[output_at..]);
            let (consumed, event) = decoder.update(input, &mut output).unwrap();
            input_at += consumed;
            match event {
                Decoded::FrameMetadata => assert!(decoder.current_frame().interlaced),
                Decoded::PixelBytes(n) => output_at += n.get(),
                Decoded::DataEnd => {
                    assert_eq!(output_at, indices.len());
                    // The parser emits GIF pass order. The frame converter deinterlaces.
                    assert_eq!(indices, [1, 1, 1, 0, 1, 1, 0, 2, 2, 0, 1, 0]);
                    return;
                }
                _ => {}
            }
        }
        panic!("GIF parser did not complete the frame");
    }
}
