use std::borrow::Cow;

use zencodec::decode::{AnimationFrameDecoder, DecodeJob, DecoderConfig};
use zencodec::errors::{ImageError, LimitKind, ResourceError};
use zencodec::resources::AllocPreference;
use zencodec::{ErrorCategory, ResourceLimits};
use zengif::{
    DecodeEvent, FrameBounds, GifDecoderConfig, GifError, IncrementalDecoder, Limits, Rgba,
    Unstoppable, decode_gif,
};

const BLUE: Rgba = Rgba::rgb(0, 0, 255);
const RED: Rgba = Rgba::rgb(255, 0, 0);

fn frame(left: u16, top: u16, width: u16, height: u16) -> gif::Frame<'static> {
    let buffer = (0..height)
        .flat_map(|y| (0..width).map(move |x| ((x / 2 + y) % 2) as u8))
        .collect();
    gif::Frame {
        left,
        top,
        width,
        height,
        delay: 7,
        dispose: gif::DisposalMethod::Keep,
        buffer: Cow::Owned(buffer),
        ..gif::Frame::default()
    }
}

fn gif(screen: (u16, u16), frames: &[gif::Frame<'_>]) -> Vec<u8> {
    let mut data = Vec::new();
    {
        let mut encoder =
            gif::Encoder::new(&mut data, screen.0, screen.1, &[0, 0, 255, 255, 0, 0]).unwrap();
        for frame in frames {
            encoder.write_frame(frame).unwrap();
        }
    }
    data
}

fn expected_clip(screen: (u16, u16), left: u16, top: u16) -> Vec<Rgba> {
    (0..screen.1)
        .flat_map(|y| {
            (0..screen.0).map(move |x| {
                if x < left || y < top {
                    Rgba::TRANSPARENT
                } else if ((x - left) / 2 + (y - top)).is_multiple_of(2) {
                    BLUE
                } else {
                    RED
                }
            })
        })
        .collect()
}

fn assert_clipped(screen: (u16, u16), data: &[u8], expected: &[Vec<Rgba>]) {
    let (metadata, composed, _) = decode_gif(data, Limits::default(), &Unstoppable).unwrap();
    assert_eq!((metadata.width, metadata.height), screen);
    assert_eq!(composed.len(), expected.len());
    for (actual, expected) in composed.iter().zip(expected) {
        assert_eq!(
            (actual.width, actual.height, actual.delay),
            (screen.0, screen.1, 7)
        );
        assert_eq!(&actual.pixels, expected);
    }

    let mut decoder = IncrementalDecoder::new(Limits::default(), &Unstoppable);
    let mut count = 0;
    for mut chunk in data.chunks(3) {
        while !chunk.is_empty() {
            let (used, event) = decoder.push(chunk).unwrap();
            chunk = &chunk[used..];
            if let DecodeEvent::Frame { index, delay } = event {
                let view = decoder.frame().unwrap();
                assert_eq!(
                    (view.width(), view.height()),
                    (screen.0.into(), screen.1.into())
                );
                assert_eq!((index, delay), (count, 7));
                assert_eq!(
                    view.as_contiguous_transmute::<Rgba>().unwrap(),
                    expected[count]
                );
                count += 1;
            }
        }
    }
    decoder.finish().unwrap();
    assert_eq!(count, expected.len());

    let mut adapter = GifDecoderConfig::new()
        .job()
        .with_limits(
            ResourceLimits::none().with_prefer_fallible_allocations(AllocPreference::Infallible),
        )
        .animation_frame_decoder(Cow::Borrowed(data), &[])
        .unwrap();
    for expected in expected {
        let frame = adapter.render_next_frame(None).unwrap().unwrap();
        assert_eq!(
            frame.pixels().as_contiguous_transmute::<Rgba>().unwrap(),
            expected
        );
    }
    assert!(adapter.render_next_frame(None).unwrap().is_none());

    #[cfg(feature = "std")]
    {
        let mut reader = zengif::Decoder::new(data, Limits::default(), &Unstoppable).unwrap();
        for expected in expected {
            assert_eq!(&reader.next_frame().unwrap().unwrap().pixels, expected);
        }
        assert!(reader.next_frame().unwrap().is_none());
    }
}

#[test]
fn clips_large_and_offset_frames() {
    let screen = (4, 4);
    assert_clipped(
        screen,
        &gif(screen, &[frame(0, 0, 64, 64)]),
        &[expected_clip(screen, 0, 0)],
    );

    let screen = (10, 10);
    assert_clipped(
        screen,
        &gif(screen, &[frame(5, 5, 10, 10)]),
        &[expected_clip(screen, 5, 5)],
    );
}

#[test]
fn strict_bounds_accept_screen_edges_and_reject_overhang_before_buffer_growth() {
    let screen = (4, 4);
    let limits = Limits::default().with_frame_bounds(FrameBounds::Strict);
    let data = gif(screen, &[frame(0, 0, 4, 4), frame(3, 3, 64, 64)]);
    let mut decoder = IncrementalDecoder::new(limits.clone(), &Unstoppable);
    let (header, event) = decoder.push(&data).unwrap();
    assert_eq!(event, DecodeEvent::Header);
    let (used, event) = decoder.push(&data[header..]).unwrap();
    assert_eq!(event, DecodeEvent::Frame { index: 0, delay: 7 });
    let remaining = &data[header + used..];
    let error = decoder.push(remaining).unwrap_err();
    assert!(matches!(
        error.error(),
        GifError::InvalidFrameBounds {
            frame_left: 3,
            frame_top: 3,
            frame_width: 64,
            frame_height: 64,
            canvas_width: 4,
            canvas_height: 4,
        }
    ));
    assert_eq!(decoder.stats().peak(), 80);
    assert!(matches!(
        decode_gif(&data, limits.clone(), &Unstoppable)
            .unwrap_err()
            .error(),
        GifError::InvalidFrameBounds { .. }
    ));

    #[cfg(feature = "std")]
    {
        let mut reader = zengif::Decoder::new(data.as_slice(), limits, &Unstoppable).unwrap();
        assert!(reader.next_frame().unwrap().is_some());
        assert!(matches!(
            reader.next_frame().unwrap_err().error(),
            GifError::InvalidFrameBounds { .. }
        ));
    }
}

#[test]
fn zencodec_strict_bounds_validate_rendered_and_skipped_frames() {
    let screen = (4, 4);
    let config = GifDecoderConfig::new().with_frame_bounds(FrameBounds::Strict);
    let overhang = gif(screen, &[frame(3, 3, 2, 2)]);
    let error = GifDecoderConfig::decode(&config, &overhang).unwrap_err();
    assert_eq!(
        error.error().category(),
        ErrorCategory::Image(ImageError::Malformed)
    );

    let animation = gif(
        screen,
        &[frame(0, 0, 4, 4), frame(3, 3, 2, 2), frame(0, 0, 4, 4)],
    );
    let info = config.clone().job().output_info(&animation).unwrap();
    assert_eq!((info.width, info.height), (4, 4));
    assert!(config.probe_full(&animation).is_err());
    for start in [0, 2] {
        let mut decoder = config
            .clone()
            .job()
            .with_limits(ResourceLimits::none().with_max_pixels(4096))
            .with_start_frame_index(start)
            .animation_frame_decoder(Cow::Borrowed(&animation), &[])
            .unwrap();
        if start == 0 {
            assert_eq!(
                decoder
                    .render_next_frame(None)
                    .unwrap()
                    .unwrap()
                    .frame_index(),
                0
            );
        }
        let Err(error) = decoder.render_next_frame(None) else {
            panic!("strict bounds must reject the overhang");
        };
        assert_eq!(
            error.error().category(),
            ErrorCategory::Image(ImageError::Malformed)
        );
    }
}

#[test]
fn grows_the_indexed_buffer_for_a_later_overhanging_frame() {
    let screen = (4, 4);
    let mut first = frame(0, 0, 4, 4);
    first.buffer.to_mut().fill(1);
    let data = gif(
        screen,
        &[first, frame(0, 0, 64, 64), frame(u16::MAX, 0, 64, 64)],
    );
    let clipped = expected_clip(screen, 0, 0);
    assert_clipped(screen, &data, &[vec![RED; 16], clipped.clone(), clipped]);
}

fn oversized_descriptor(first: bool) -> Vec<u8> {
    let small = frame(0, 0, 1, 1);
    let mut data = if first {
        gif((4, 4), &[small, frame(0, 0, 4, 4)])
    } else {
        gif((4, 4), &[frame(0, 0, 4, 4), small])
    };
    let desc = data
        .windows(10)
        .position(|bytes| bytes == [0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0])
        .unwrap();
    data[desc + 5..desc + 7].copy_from_slice(&5000u16.to_le_bytes());
    data[desc + 7..desc + 9].copy_from_slice(&5000u16.to_le_bytes());
    data
}

#[test]
fn oversized_declared_frames_hit_limits_before_index_buffer_growth() {
    for first in [true, false] {
        let data = oversized_descriptor(first);
        let limit_cases = [
            (
                Limits::none().max_dimensions(1024, u16::MAX),
                GifError::DimensionsTooLarge {
                    width: 5000,
                    height: 5000,
                    max_width: 1024,
                    max_height: u16::MAX,
                },
            ),
            (
                Limits::none().max_dimensions(u16::MAX, 1024),
                GifError::DimensionsTooLarge {
                    width: 5000,
                    height: 5000,
                    max_width: u16::MAX,
                    max_height: 1024,
                },
            ),
            (
                Limits::none().max_total_pixels(4096),
                GifError::TotalPixelsTooLarge {
                    pixels: 25_000_000,
                    max_pixels: 4096,
                },
            ),
            (
                Limits::none().max_memory(4096),
                GifError::MemoryLimitExceeded {
                    current: 25_000_064,
                    limit: 4096,
                },
            ),
        ];
        for (limits, expected) in limit_cases {
            let mut decoder = IncrementalDecoder::new(limits, &Unstoppable);
            let (header, event) = decoder.push(&data).unwrap();
            assert_eq!(event, DecodeEvent::Header);
            let mut rest = &data[header..];
            if !first {
                let (consumed, event) = decoder.push(rest).unwrap();
                assert_eq!(event, DecodeEvent::Frame { index: 0, delay: 7 });
                rest = &rest[consumed..];
            }
            let error = decoder.push(rest).unwrap_err();
            assert_eq!(
                std::mem::discriminant(error.error()),
                std::mem::discriminant(&expected)
            );
            assert_eq!(error.error().to_string(), expected.to_string());
            assert_eq!(decoder.stats().peak(), 80);
        }
    }
}

#[test]
fn animation_start_index_does_not_bypass_frame_limits() {
    let data = oversized_descriptor(true);
    let mut decoder = GifDecoderConfig::new()
        .job()
        .with_limits(ResourceLimits::none().with_max_pixels(4096))
        .with_start_frame_index(1)
        .animation_frame_decoder(Cow::Borrowed(&data), &[])
        .unwrap();
    let Err(error) = decoder.render_next_frame(None) else {
        panic!("the skipped frame must still pass the pixel limit");
    };
    assert_eq!(
        error.error().category(),
        ErrorCategory::Resource(ResourceError::Limits(LimitKind::TotalPixels)),
    );
}

#[test]
fn clipped_frames_still_require_nonzero_geometry_and_complete_image_data() {
    let one_pixel = gif((4, 4), &[frame(0, 0, 1, 1)]);
    let mut zero_screen = one_pixel.clone();
    zero_screen[6..8].fill(0);
    let error = decode_gif(&zero_screen, Limits::default(), &Unstoppable).unwrap_err();
    assert!(matches!(error.error(), GifError::InvalidScreenDescriptor));

    let descriptor = one_pixel.iter().position(|&b| b == 0x2c).unwrap();
    let mut zero_frame = one_pixel.clone();
    zero_frame[descriptor + 5..descriptor + 7].fill(0);
    let error = decode_gif(&zero_frame, Limits::default(), &Unstoppable).unwrap_err();
    assert!(matches!(error.error(), GifError::ZeroDimensionFrame { .. }));

    let mut truncated = one_pixel;
    truncated[descriptor + 5..descriptor + 7].copy_from_slice(&64u16.to_le_bytes());
    let error = decode_gif(&truncated, Limits::default(), &Unstoppable).unwrap_err();
    assert!(matches!(error.error(), GifError::UnexpectedEof));
}

#[cfg(feature = "inventory")]
#[test]
fn inventory_distinguishes_clipped_and_rejected_frames() {
    use zencodec::inventory::Disposition;

    let data = gif((4, 4), &[frame(0, 0, 64, 64), frame(0, 0, 4, 4)]);
    for (bounds, limits, disposition, detail) in [
        (
            FrameBounds::Clip,
            ResourceLimits::none(),
            Disposition::Structure,
            "clipped to the logical screen",
        ),
        (
            FrameBounds::Strict,
            ResourceLimits::none(),
            Disposition::Malformed,
            "strict bounds reject it",
        ),
        (
            FrameBounds::Clip,
            ResourceLimits::none().with_max_pixels(4095),
            Disposition::Malformed,
            "pixel",
        ),
        (
            FrameBounds::Clip,
            ResourceLimits::none().with_max_memory(4159),
            Disposition::Malformed,
            "memory limit",
        ),
    ] {
        let inventory = GifDecoderConfig::new()
            .with_frame_bounds(bounds)
            .job()
            .with_limits(limits)
            .inventory(&data)
            .unwrap();
        inventory.validate().unwrap();
        let frames: Vec<_> = inventory
            .parts()
            .iter()
            .filter(|part| part.label() == Some("image descriptor"))
            .collect();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].disposition(), disposition);
        assert!(frames[0].detail().unwrap().contains(detail));
        assert_eq!(
            frames[1].disposition(),
            if disposition == Disposition::Structure {
                Disposition::Structure
            } else {
                Disposition::Skipped
            }
        );
    }
}
