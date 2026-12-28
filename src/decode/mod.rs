//! GIF decoding over borrowed bytes or standard-library readers.

mod incremental;
#[cfg(feature = "std")]
mod reader;
mod slice;

pub(crate) use slice::SliceDecoder;

use alloc::vec::Vec;
use how_far::Pulse;
use whereat::at;

use crate::{ComposedFrame, GifDecodeOutput, GifDecoderConfig, GifError, Limits, Result};

pub use incremental::{DecodeEvent, IncrementalDecoder, PushOutcome};
#[cfg(feature = "std")]
pub use reader::{Decoder, FrameIterator};

/// One-shot GIF decode request bound to a [`GifDecoderConfig`].
///
/// Strictly one-shot: accepts an optional [`Pulse`] and consumes `self` on
/// decode without ever storing a pulse inside a streaming decoder.
pub struct DecodeRequest<'a> {
    config: &'a GifDecoderConfig,
    limits: Option<&'a Limits>,
    pulse: Option<&'a dyn Pulse>,
}

impl<'a> DecodeRequest<'a> {
    /// Create a decode request from a decoder config.
    #[must_use]
    pub const fn new(config: &'a GifDecoderConfig) -> Self {
        Self {
            config,
            limits: None,
            pulse: None,
        }
    }

    /// Override limits for this request.
    #[must_use]
    pub const fn with_limits(mut self, limits: &'a Limits) -> Self {
        self.limits = Some(limits);
        self
    }

    /// Attach a cooperative cancellation / progress pulse for this request.
    #[must_use]
    pub const fn with_pulse(mut self, pulse: &'a dyn Pulse) -> Self {
        self.pulse = Some(pulse);
        self
    }

    /// Decode all composed frames from a GIF byte slice.
    pub fn decode(self, data: &[u8]) -> Result<GifDecodeOutput> {
        let limits = self
            .limits
            .cloned()
            .unwrap_or_else(|| self.config.effective_limits());
        decode_gif_internal(data, limits, self.pulse)
    }
}

/// Tier-1 one-shot GIF decode with default server-safe limits.
pub fn decode_gif(data: &[u8]) -> Result<GifDecodeOutput> {
    decode_gif_internal(data, Limits::default(), None)
}

/// One-shot GIF decode with explicit config and optional pulse.
pub fn decode_gif_with(
    data: &[u8],
    config: &GifDecoderConfig,
    pulse: Option<&dyn Pulse>,
) -> Result<GifDecodeOutput> {
    decode_gif_internal(data, config.effective_limits(), pulse)
}

pub(crate) fn decode_gif_internal(
    mut data: &[u8],
    limits: Limits,
    pulse: Option<&dyn Pulse>,
) -> Result<GifDecodeOutput> {
    limits.check_file_size(data.len() as u64)?;
    let mut decoder = IncrementalDecoder::new(limits);
    let mut frames = Vec::new();
    loop {
        let outcome = decoder.push(data, pulse)?;
        data = &data[outcome.consumed()..];
        match outcome.event() {
            DecodeEvent::Header => {}
            DecodeEvent::Frame { index, delay } => {
                push_frame(&mut frames, decoder.composed_frame(index, delay, false)?)?;
            }
            DecodeEvent::NeedInput => {
                decoder.finish(pulse)?;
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
        let mut decoder = IncrementalDecoder::new(Limits::default());
        let mut bad_header = MINIMAL_GIF.to_vec();
        bad_header[3..6].copy_from_slice(b"90z");
        let error = decoder.push(&bad_header, None).unwrap_err();
        assert!(matches!(
            error.error(),
            GifError::UnsupportedVersion { version } if version == b"90z"
        ));
        let error = decoder.push(MINIMAL_GIF, None).unwrap_err();
        assert!(matches!(
            error.error(),
            GifError::InvalidDecoderState { .. }
        ));
    }

    #[test]
    fn reader_retries_interrupted_input_and_tracks_internal_peak() {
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
        let mut decoder = Decoder::new(reader, Limits::default(), None).unwrap();
        assert_eq!(decoder.frame_index(), 0);
        let frames = decoder.decode_all(None).unwrap();
        assert_eq!(decoder.frame_index(), 1);
        assert_eq!(decoder.repeat(), crate::Repeat::Once);
        assert_eq!(frames[0].as_rgba(), [crate::Rgba::rgb(255, 0, 0)]);
        assert!(decoder.stats().peak() >= 4);
    }

    #[test]
    fn decode_minimal_gif() {
        let limits = Limits::default();
        let cursor = Cursor::new(MINIMAL_GIF);
        let mut decoder = Decoder::new(cursor, limits, None).unwrap();

        assert_eq!(decoder.width(), 1);
        assert_eq!(decoder.height(), 1);

        let frame = decoder.next_frame(None).unwrap().unwrap();
        assert_eq!(frame.width(), 1);
        assert_eq!(frame.height(), 1);
        assert_eq!(frame.as_rgba().len(), 1);

        assert!(decoder.next_frame(None).unwrap().is_none());
        assert!(decoder.is_finished());
    }

    #[test]
    fn decode_with_limits() {
        let limits = Limits::default().with_max_dimensions(0, 0);
        let cursor = Cursor::new(MINIMAL_GIF);
        assert!(Decoder::new(cursor, limits, None).is_err());
    }

    #[test]
    fn frame_iterator() {
        let cursor = Cursor::new(MINIMAL_GIF);
        let decoder = Decoder::new(cursor, Limits::default(), None).unwrap();
        let frames: Vec<_> = decoder.frames().collect();
        assert_eq!(frames.len(), 1);
        assert!(frames[0].is_ok());
    }

    #[test]
    fn frame_iterator_ends_after_terminal_error() {
        let limits = Limits::default().with_max_decompression_ratio(0.01);
        let decoder = Decoder::new(Cursor::new(MINIMAL_GIF), limits, None).unwrap();
        let mut frames = decoder.frames();
        assert!(matches!(
            frames.next().unwrap().unwrap_err().error(),
            GifError::DecompressionRatioExceeded { .. }
        ));
        assert!(frames.next().is_none());
    }

    #[test]
    fn decode_all() {
        let output = decode_gif(MINIMAL_GIF).unwrap();
        assert_eq!(output.metadata().width(), 1);
        assert_eq!(output.metadata().height(), 1);
        assert_eq!(output.frames().len(), 1);
    }

    #[test]
    fn decompression_ratio_check() {
        let limits = Limits::default().with_max_decompression_ratio(0.01);
        let cursor = Cursor::new(MINIMAL_GIF);
        let mut decoder = Decoder::new(cursor, limits, None).unwrap();
        let result = decoder.next_frame(None);
        assert!(matches!(
            result.unwrap_err().error(),
            GifError::DecompressionRatioExceeded { .. }
        ));
    }

    #[test]
    fn decompression_ratio_ok() {
        let limits = Limits::default().with_max_decompression_ratio(1000.0);
        let cursor = Cursor::new(MINIMAL_GIF);
        let mut decoder = Decoder::new(cursor, limits, None).unwrap();
        assert!(decoder.next_frame(None).unwrap().is_some());
    }

    #[test]
    fn pixel_aspect_ratio_variants() {
        let decoder = Decoder::new(Cursor::new(MINIMAL_GIF), Limits::default(), None).unwrap();
        assert_eq!(decoder.metadata().pixel_aspect_ratio(), None);
        assert_eq!(decoder.metadata().pixel_aspect_ratio_raw(), 0);

        for (byte, expected) in [(49u8, 1.0f32), (113, 2.0), (1, 0.25)] {
            let mut gif_data = MINIMAL_GIF.to_vec();
            gif_data[12] = byte;
            let decoder = Decoder::new(Cursor::new(&gif_data), Limits::default(), None).unwrap();
            let par = decoder.metadata().pixel_aspect_ratio().unwrap();
            assert!((par - expected).abs() < f32::EPSILON);
            assert_eq!(decoder.metadata().pixel_aspect_ratio_raw(), byte);
        }
    }

    #[test]
    fn raw_only_incremental_decoder_skips_screen_and_returns_raw_frame() {
        let mut dec = IncrementalDecoder::new_raw(Limits::default());
        let mut data = MINIMAL_GIF;
        let mut got_raw = false;
        loop {
            let outcome = dec.push(data, None).unwrap();
            data = &data[outcome.consumed()..];
            match outcome.event() {
                DecodeEvent::Frame { index, delay } => {
                    assert_eq!(index, 0);
                    assert_eq!(delay, 0);
                    assert!(
                        dec.frame().is_none(),
                        "raw mode does not allocate RGBA canvas"
                    );
                    let raw = dec.raw_frame().expect("raw frame available");
                    assert_eq!((raw.width(), raw.height()), (1, 1));
                    assert_eq!(raw.indices(), &[0]);
                    got_raw = true;
                }
                DecodeEvent::Done => break,
                DecodeEvent::NeedInput => {
                    dec.finish(None).unwrap();
                    break;
                }
                _ => {}
            }
        }
        assert!(got_raw);
    }

    /// Preserves the exact internal `Stats` peak assertion moved from `tests/overhanging_frames.rs`
    /// when `Stats` became `pub(crate)` (no assertions weakened).
    #[test]
    fn strict_overhanging_frame_does_not_inflate_internal_stats_peak() {
        // 4x4 canvas, frame 0 is 4x4, frame 1 overhangs (3,3,64x64)
        let mut data = Vec::new();
        data.extend_from_slice(b"GIF89a");
        data.extend_from_slice(&4u16.to_le_bytes());
        data.extend_from_slice(&4u16.to_le_bytes());
        data.extend_from_slice(&[0x80, 0x00, 0x00]); // 2-entry GCT
        data.extend_from_slice(&[255, 0, 0, 0, 255, 0]);
        // Frame 0: 4x4 all zeros
        let mut enc = crate::RawEncoder::new(
            crate::RawEncoderConfig::new(4, 4)
                .unwrap()
                .with_global_palette(crate::Palette::new(vec![[255, 0, 0], [0, 255, 0]]).unwrap())
                .with_repeat(crate::Repeat::Once),
        )
        .unwrap();
        enc.add_frame(
            crate::RawFrameRef::new(4, 4, &[0u8; 16])
                .unwrap()
                .with_delay(7),
            None,
        )
        .unwrap();
        let mut base = enc.finish(None).unwrap().into_vec();
        base.pop(); // strip trailer
        // Append overhanging frame descriptor (left=3, top=3, 64x64)
        base.push(0x2C);
        base.extend_from_slice(&3u16.to_le_bytes());
        base.extend_from_slice(&3u16.to_le_bytes());
        base.extend_from_slice(&64u16.to_le_bytes());
        base.extend_from_slice(&64u16.to_le_bytes());
        base.push(0x00);
        base.push(0x02);
        base.push(0x00);
        base.push(0x3B);

        let limits = Limits::default().with_frame_bounds(crate::FrameBounds::Strict);
        let mut dec = IncrementalDecoder::new(limits);
        let o1 = dec.push(&base, None).unwrap();
        assert_eq!(o1.event(), DecodeEvent::Header);
        let rest = &base[o1.consumed()..];
        let o2 = dec.push(rest, None).unwrap();
        assert_eq!(o2.event(), DecodeEvent::Frame { index: 0, delay: 7 });
        let rest = &rest[o2.consumed()..];
        let err = dec.push(rest, None).unwrap_err();
        assert!(matches!(err.error(), GifError::InvalidFrameBounds { .. }));
        // Exact peak: 4*4*4 (64B canvas) + 4*4 (16B pixel_buffer) = 80 bytes
        assert_eq!(dec.stats().peak(), 80);
    }

    /// Preserves the exact internal `Stats` current/peak assertions moved from `tests/frame_iteration.rs`
    /// when `Stats` became `pub(crate)` (no assertions weakened).
    #[test]
    fn dropped_composed_frames_are_untracked_and_peak_reflects_canvas_plus_frame() {
        // Build a 3-frame 16x16 GIF via RawEncoder
        let pal = crate::Palette::new(vec![[255, 0, 0], [0, 255, 0], [0, 0, 255]]).unwrap();
        let mut enc = crate::RawEncoder::new(
            crate::RawEncoderConfig::new(16, 16)
                .unwrap()
                .with_global_palette(pal),
        )
        .unwrap();
        for idx in 0..3u8 {
            let buf = vec![idx; 256];
            enc.add_frame(
                crate::RawFrameRef::new(16, 16, &buf)
                    .unwrap()
                    .with_delay(5)
                    .with_disposal(crate::DisposalMethod::Keep),
                None,
            )
            .unwrap();
        }
        let data = enc.finish(None).unwrap().into_vec();

        let mut copying = Decoder::new(Cursor::new(&data[..]), Limits::none(), None).unwrap();
        let mut after_first = None;
        while let Some(frame) = copying.next_frame(None).unwrap() {
            let current = copying.stats().current();
            if after_first.is_none() {
                after_first = Some(current);
            }
            drop(frame);
            assert!(copying.stats().current() <= after_first.unwrap());
        }
        let copying_peak = copying.stats().peak();

        let mut in_place = Decoder::new(Cursor::new(&data[..]), Limits::none(), None).unwrap();
        while in_place.with_next_frame(None, |_| ()).unwrap().is_some() {}
        let in_place_peak = in_place.stats().peak();
        assert!(copying_peak > in_place_peak);

        // Tight budget = in_place_peak: in-place succeeds, copying refuses with MemoryLimitExceeded
        let cap = in_place_peak as u64;
        let mut ok = Decoder::new(
            Cursor::new(&data[..]),
            Limits::none().with_max_memory(cap),
            None,
        )
        .unwrap();
        while ok.with_next_frame(None, |_| ()).unwrap().is_some() {}

        let mut tight = Decoder::new(
            Cursor::new(&data[..]),
            Limits::none().with_max_memory(cap),
            None,
        )
        .unwrap();
        let err = tight.next_frame(None).unwrap_err();
        assert!(matches!(err.error(), GifError::MemoryLimitExceeded { .. }));
    }
}
