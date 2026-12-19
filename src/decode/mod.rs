//! GIF decoding over borrowed bytes or standard-library readers.

mod incremental;
#[cfg(feature = "std")]
mod reader;
mod slice;

pub(crate) use slice::SliceDecoder;

use alloc::vec::Vec;
use enough::Stop;
use whereat::at;

use crate::{ComposedFrame, GifError, Limits, Metadata, Result, Stats};

pub use incremental::{DecodeEvent, IncrementalDecoder};
#[cfg(feature = "std")]
pub use reader::{Decoder, FrameIterator};

/// Decode all composed frames from a GIF byte slice.
pub fn decode_gif(
    mut data: &[u8],
    limits: Limits,
    stop: &dyn Stop,
) -> Result<(Metadata, Vec<ComposedFrame>, Stats)> {
    limits.check_file_size(data.len() as u64)?;
    let mut decoder = IncrementalDecoder::new(limits, stop);
    let mut frames = Vec::new();
    loop {
        let (used, event) = decoder.push(data)?;
        data = &data[used..];
        match event {
            DecodeEvent::Header => {}
            DecodeEvent::Frame { index, delay } => {
                push_frame(&mut frames, decoder.composed_frame(index, delay, false)?)?;
            }
            DecodeEvent::NeedInput => {
                decoder.finish()?;
                break;
            }
            DecodeEvent::Done => break,
        }
    }
    Ok(decoder.finish_output(frames))
}

fn push_frame(frames: &mut Vec<ComposedFrame>, frame: ComposedFrame) -> Result<()> {
    frames.try_reserve(1).map_err(|_| {
        at!(GifError::AllocationFailed {
            requested: core::mem::size_of::<ComposedFrame>() as u64,
        })
    })?;
    frames.push(frame);
    Ok(())
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use enough::Unstoppable;
    use std::io::Cursor;

    // A minimal valid GIF (1x1 red pixel)
    const MINIMAL_GIF: &[u8] = &[
        0x47, 0x49, 0x46, 0x38, 0x39, 0x61, // GIF89a
        0x01, 0x00, 0x01, 0x00, // 1x1
        0x80, // Global color table flag, 2 colors
        0x00, // Background color index
        0x00, // Pixel aspect ratio
        0xFF, 0x00, 0x00, // Color 0: Red
        0x00, 0x00, 0x00, // Color 1: Black
        0x2C, // Image descriptor
        0x00, 0x00, 0x00, 0x00, // Left, Top
        0x01, 0x00, 0x01, 0x00, // Width, Height
        0x00, // No local color table
        0x02, // LZW minimum code size
        0x02, // Block size
        0x44, 0x01, // LZW data
        0x00, // Block terminator
        0x3B, // Trailer
    ];

    #[test]
    fn incremental_decoder_rejects_pushes_after_a_parse_error() {
        let mut decoder = IncrementalDecoder::new(Limits::default(), &Unstoppable);
        let mut bad_header = MINIMAL_GIF.to_vec();
        bad_header[3..6].copy_from_slice(b"90z");
        let error = decoder.push(&bad_header).unwrap_err();
        assert!(matches!(
            error.error(),
            GifError::UnsupportedVersion { version } if version == b"90z"
        ));
        let error = decoder.push(MINIMAL_GIF).unwrap_err();
        assert!(matches!(
            error.error(),
            GifError::InvalidDecoderState { .. }
        ));
    }

    #[test]
    fn reader_retries_interrupted_input_and_can_return_its_stats() {
        struct InterruptOnce {
            interrupted: bool,
            data: &'static [u8],
        }
        impl std::io::Read for InterruptOnce {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.interrupted {
                    self.data.read(buf)
                } else {
                    self.interrupted = true;
                    Err(std::io::ErrorKind::Interrupted.into())
                }
            }
        }

        let reader = InterruptOnce {
            interrupted: false,
            data: MINIMAL_GIF,
        };
        let mut decoder =
            Decoder::with_owned_stop(reader, Limits::default(), std::sync::Arc::new(Unstoppable))
                .unwrap();
        assert_eq!(decoder.frame_index(), 0);
        let frames = decoder.decode_all().unwrap();
        assert_eq!(decoder.frame_index(), 1);
        assert_eq!(decoder.repeat(), crate::Repeat::Once);
        assert_eq!(frames[0].pixels, [crate::Rgba::rgb(255, 0, 0)]);
        assert!(decoder.into_stats().peak() >= 4);
    }

    #[test]
    fn decode_minimal_gif() {
        let limits = Limits::default();

        let cursor = Cursor::new(MINIMAL_GIF);
        let mut decoder = Decoder::new(cursor, limits, &Unstoppable).unwrap();

        assert_eq!(decoder.width(), 1);
        assert_eq!(decoder.height(), 1);

        let frame = decoder.next_frame().unwrap().unwrap();
        assert_eq!(frame.width, 1);
        assert_eq!(frame.height, 1);
        assert_eq!(frame.pixels.len(), 1);

        // Should be no more frames
        assert!(decoder.next_frame().unwrap().is_none());
        assert!(decoder.is_finished());
    }

    #[test]
    fn decode_with_limits() {
        let limits = Limits::default().max_dimensions(0, 0); // No images allowed

        let cursor = Cursor::new(MINIMAL_GIF);
        let result = Decoder::new(cursor, limits, &Unstoppable);

        assert!(result.is_err());
    }

    #[test]
    fn frame_iterator() {
        let limits = Limits::default();

        let cursor = Cursor::new(MINIMAL_GIF);
        let decoder = Decoder::new(cursor, limits, &Unstoppable).unwrap();

        let frames: Vec<_> = decoder.frames().collect();
        assert_eq!(frames.len(), 1);
        assert!(frames[0].is_ok());
    }

    #[test]
    fn frame_iterator_ends_after_terminal_error() {
        let limits = Limits::default().max_decompression_ratio(0.01);
        let decoder = Decoder::new(Cursor::new(MINIMAL_GIF), limits, &Unstoppable).unwrap();
        let mut frames = decoder.frames();
        assert!(matches!(
            frames.next().unwrap().unwrap_err().error(),
            GifError::DecompressionRatioExceeded { .. }
        ));
        assert!(frames.next().is_none());
    }

    #[test]
    fn decode_all() {
        let limits = Limits::default();

        let (metadata, frames, _stats) = decode_gif(MINIMAL_GIF, limits, &Unstoppable).unwrap();

        assert_eq!(metadata.width, 1);
        assert_eq!(metadata.height, 1);
        assert_eq!(frames.len(), 1);
    }

    #[test]
    fn decompression_ratio_check() {
        // Set a very low decompression ratio limit (0.1x means compressed must be
        // larger than decompressed, which is impossible for real GIFs)
        let limits = Limits::default().max_decompression_ratio(0.01);

        let cursor = Cursor::new(MINIMAL_GIF);
        let mut decoder = Decoder::new(cursor, limits, &Unstoppable).unwrap();

        // Should fail due to decompression ratio exceeded
        let result = decoder.next_frame();
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err().error(),
            GifError::DecompressionRatioExceeded { .. }
        ));
    }

    #[test]
    fn decompression_ratio_ok() {
        // Normal ratio limit (1000x) should pass for typical GIFs
        let limits = Limits::default().max_decompression_ratio(1000.0);

        let cursor = Cursor::new(MINIMAL_GIF);
        let mut decoder = Decoder::new(cursor, limits, &Unstoppable).unwrap();

        // Should succeed
        let frame = decoder.next_frame().unwrap();
        assert!(frame.is_some());
    }

    #[test]
    fn pixel_aspect_ratio_zero() {
        // MINIMAL_GIF has pixel aspect ratio byte = 0 → square pixels
        let limits = Limits::default();
        let cursor = Cursor::new(MINIMAL_GIF);
        let decoder = Decoder::new(cursor, limits, &Unstoppable).unwrap();
        assert_eq!(decoder.metadata().pixel_aspect_ratio, None);
    }

    #[test]
    fn pixel_aspect_ratio_nonzero() {
        // Construct a GIF with pixel aspect ratio byte = 49
        // Expected ratio: (49 + 15) / 64 = 64 / 64 = 1.0
        let mut gif_data = MINIMAL_GIF.to_vec();
        gif_data[12] = 49; // pixel aspect ratio byte
        let limits = Limits::default();
        let cursor = Cursor::new(&gif_data);
        let decoder = Decoder::new(cursor, limits, &Unstoppable).unwrap();
        let par = decoder.metadata().pixel_aspect_ratio.unwrap();
        assert!((par - 1.0).abs() < f32::EPSILON, "expected 1.0, got {par}");
    }

    #[test]
    fn pixel_aspect_ratio_wide() {
        // Byte = 113 → ratio = (113 + 15) / 64 = 128 / 64 = 2.0
        let mut gif_data = MINIMAL_GIF.to_vec();
        gif_data[12] = 113;
        let limits = Limits::default();
        let cursor = Cursor::new(&gif_data);
        let decoder = Decoder::new(cursor, limits, &Unstoppable).unwrap();
        let par = decoder.metadata().pixel_aspect_ratio.unwrap();
        assert!((par - 2.0).abs() < f32::EPSILON, "expected 2.0, got {par}");
    }

    #[test]
    fn pixel_aspect_ratio_narrow() {
        // Byte = 1 → ratio = (1 + 15) / 64 = 16 / 64 = 0.25
        let mut gif_data = MINIMAL_GIF.to_vec();
        gif_data[12] = 1;
        let limits = Limits::default();
        let cursor = Cursor::new(&gif_data);
        let decoder = Decoder::new(cursor, limits, &Unstoppable).unwrap();
        let par = decoder.metadata().pixel_aspect_ratio.unwrap();
        assert!(
            (par - 0.25).abs() < f32::EPSILON,
            "expected 0.25, got {par}"
        );
    }
}
