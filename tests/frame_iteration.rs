//! The frame-iteration APIs and the `max_file_size` limit, exercised over real
//! multi-frame GIFs from the checked-in corpus.
//!
//! Note: internal `Stats` `current()`/`peak()` unit assertions now live in
//! `src/decode/mod.rs` (`#[cfg(test)]`) because `Stats` is crate-private.

#![cfg(feature = "std")]

use std::io::Cursor;
use zengif::{Decoder, GifDecoderConfig, GifError, Limits, Rgba, decode_gif, decode_gif_with};

const CORPUS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/corpus/codec-corpus");

#[test]
fn small_interlaced_frame_decodes_in_display_order() {
    let gif = [
        0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x02, 0x00, 0x06, 0x00, 0x81, 0x00, 0x00, 0x00, 0x00,
        0x00, 0xff, 0x00, 0x00, 0x00, 0xff, 0x00, 0x00, 0x00, 0xff, 0x2c, 0x00, 0x00, 0x00, 0x00,
        0x02, 0x00, 0x06, 0x00, 0x40, 0x02, 0x05, 0x8c, 0x71, 0x22, 0x08, 0x05, 0x00, 0x3b,
    ];
    let black = Rgba::rgb(0, 0, 0);
    let red = Rgba::rgb(255, 0, 0);
    let green = Rgba::rgb(0, 255, 0);
    let expected = [
        [red, red],
        [black, green],
        [red, red],
        [green, black],
        [red, black],
        [red, black],
    ];

    let decoded = decode_gif(&gif).unwrap();
    assert_eq!(decoded.frames().len(), 1);
    assert_eq!(
        (decoded.frames()[0].width(), decoded.frames()[0].height()),
        (2, 6)
    );
    assert_eq!(decoded.frames()[0].as_rgba(), expected.as_flattened());

    let mut decoder = Decoder::new(Cursor::new(gif), Limits::default(), None).unwrap();
    assert_eq!(
        decoder.next_frame(None).unwrap().unwrap().as_rgba(),
        expected.as_flattened()
    );
    assert!(decoder.next_frame(None).unwrap().is_none());
}

fn corpus(name: &str) -> Vec<u8> {
    let path = format!("{CORPUS}/{name}");
    std::fs::read(&path).unwrap_or_else(|e| panic!("checked-in corpus file {path} must exist: {e}"))
}

fn multi_frame_fixtures() -> Vec<(&'static str, usize)> {
    let names = [
        "any-disposal.gif",
        "mixed-disposal.gif",
        "large-gif-anim-combine.gif",
        "large-gif-anim-full-frame-replace.gif",
    ];
    let cfg = GifDecoderConfig::new().with_limits(Limits::none());
    names
        .iter()
        .map(|name| {
            let data = corpus(name);
            let out = decode_gif_with(&data, &cfg, None)
                .unwrap_or_else(|e| panic!("{name} must decode: {e:?}"));
            assert!(
                out.frames().len() > 1,
                "{name} is meant to be a multi-frame fixture, got {} frame(s)",
                out.frames().len()
            );
            (*name, out.frames().len())
        })
        .collect()
}

#[test]
fn next_frame_take_loop_does_not_panic() {
    for (name, frame_count) in multi_frame_fixtures() {
        let data = corpus(name);
        let mut decoder = Decoder::new(Cursor::new(&data[..]), Limits::none(), None)
            .unwrap_or_else(|e| panic!("{name}: decoder must construct: {e:?}"));

        let mut taken = 0usize;
        loop {
            match decoder.next_frame_take(None) {
                Ok(Some(frame)) => {
                    assert_eq!(frame.index(), taken, "{name}: frame index out of order");
                    assert!(!frame.as_rgba().is_empty(), "{name}: empty composed frame");
                    taken += 1;
                    assert!(
                        taken <= frame_count,
                        "{name}: produced more frames than exist"
                    );
                }
                Ok(None) => break,
                Err(e) => {
                    assert!(
                        matches!(e.error(), GifError::InvalidDecoderState { .. }),
                        "{name}: expected InvalidDecoderState, got {e:?}"
                    );
                    break;
                }
            }
        }
        assert!(taken >= 1, "{name}: no frames produced at all");
    }
}

#[test]
fn next_frame_take_single_frame_completes_cleanly() {
    let data = corpus("sample_1.gif");
    let mut decoder =
        Decoder::new(Cursor::new(&data[..]), Limits::none(), None).expect("construct");

    let first = decoder
        .next_frame_take(None)
        .expect("first frame")
        .expect("some");
    assert_eq!(first.index(), 0);
    assert!(
        decoder
            .next_frame_take(None)
            .expect("second call must not error on a single-frame GIF")
            .is_none(),
        "a single-frame GIF must end with None, not an error"
    );
    assert!(decoder.is_finished());
}

#[test]
fn next_frame_after_take_is_typed_not_panic() {
    let (name, _) = multi_frame_fixtures()[0];
    let data = corpus(name);
    let mut decoder =
        Decoder::new(Cursor::new(&data[..]), Limits::none(), None).expect("construct");
    decoder.next_frame_take(None).expect("first").expect("some");
    match decoder.next_frame(None) {
        Ok(None) => {}
        Ok(Some(_)) => panic!("{name}: composited a frame onto a canvas that was moved out"),
        Err(e) => assert!(
            matches!(e.error(), GifError::InvalidDecoderState { .. }),
            "{name}: expected InvalidDecoderState, got {e:?}"
        ),
    }
}

#[test]
fn with_next_frame_after_take_is_typed_not_panic() {
    let (name, _) = multi_frame_fixtures()[0];
    let data = corpus(name);
    let mut decoder =
        Decoder::new(Cursor::new(&data[..]), Limits::none(), None).expect("construct");
    decoder.next_frame_take(None).expect("first").expect("some");
    match decoder.with_next_frame(None, |frame| frame.as_rgba().len()) {
        Ok(None) => {}
        Ok(Some(_)) => panic!("{name}: composited a frame onto a canvas that was moved out"),
        Err(e) => assert!(
            matches!(e.error(), GifError::InvalidDecoderState { .. }),
            "{name}: expected InvalidDecoderState, got {e:?}"
        ),
    }
}

#[test]
fn next_frame_loop_still_walks_every_frame() {
    for (name, frame_count) in multi_frame_fixtures() {
        let data = corpus(name);
        let mut decoder =
            Decoder::new(Cursor::new(&data[..]), Limits::none(), None).expect("construct");
        let mut seen = 0usize;
        while let Some(frame) = decoder
            .next_frame(None)
            .unwrap_or_else(|e| panic!("{name}: {e:?}"))
        {
            assert_eq!(frame.index(), seen);
            seen += 1;
        }
        assert_eq!(seen, frame_count, "{name}: next_frame lost frames");

        let mut decoder =
            Decoder::new(Cursor::new(&data[..]), Limits::none(), None).expect("construct");
        let mut seen = 0usize;
        while decoder
            .with_next_frame(None, |_| ())
            .unwrap_or_else(|e| panic!("{name}: {e:?}"))
            .is_some()
        {
            seen += 1;
        }
        assert_eq!(seen, frame_count, "{name}: with_next_frame lost frames");
    }
}

#[test]
fn decode_gif_enforces_max_file_size() {
    let data = corpus("large-gif-anim-combine.gif");
    let under = data.len() as u64;

    let cfg = GifDecoderConfig::new().with_limits(Limits::none().with_max_file_size(under - 1));
    let err = decode_gif_with(&data, &cfg, None)
        .map(|_| ())
        .expect_err("a file larger than max_file_size must be rejected");
    match err.error() {
        GifError::FileTooLarge { size, max } => {
            assert_eq!(*size, data.len() as u64);
            assert_eq!(*max, under - 1);
        }
        other => panic!("expected FileTooLarge, got {other:?}"),
    }

    let cfg_ok = GifDecoderConfig::new().with_limits(Limits::none().with_max_file_size(under));
    decode_gif_with(&data, &cfg_ok, None).expect("a file exactly at max_file_size must decode");
}

#[test]
fn streaming_decoder_enforces_max_file_size() {
    let data = corpus("large-gif-anim-combine.gif");
    let limits = Limits::none().with_max_file_size(64);

    let result = (|| -> zengif::Result<usize> {
        let mut decoder = Decoder::new(Cursor::new(&data[..]), limits, None)?;
        let mut n = 0;
        while decoder.next_frame(None)?.is_some() {
            n += 1;
        }
        Ok(n)
    })();

    let err = result.expect_err("streaming past max_file_size must be rejected");
    assert!(
        matches!(err.error(), GifError::FileTooLarge { .. }),
        "expected FileTooLarge, got {err:?}"
    );
}

#[test]
fn max_file_size_above_input_is_transparent() {
    for (name, frame_count) in multi_frame_fixtures() {
        let data = corpus(name);
        let cfg = GifDecoderConfig::new()
            .with_limits(Limits::none().with_max_file_size(data.len() as u64 * 4));
        let out = decode_gif_with(&data, &cfg, None)
            .unwrap_or_else(|e| panic!("{name} must still decode: {e:?}"));
        assert_eq!(
            out.frames().len(),
            frame_count,
            "{name}: frame count changed"
        );
    }
}

#[test]
fn code_size_one_decodes_consecutive_frames_identically() {
    let mut gif = b"GIF89a\x01\0\x01\0\x80\0\0\xff\0\0\0\xff\0".to_vec();
    let frame = b"\x2c\0\0\0\0\x01\0\x01\0\0\x01\x01\x32\0";
    gif.extend_from_slice(frame);
    gif.extend_from_slice(frame);
    gif.push(0x3b);

    let out = decode_gif(&gif).unwrap();
    assert_eq!(out.frames().len(), 2);
    for frame in out.frames() {
        assert_eq!(frame.as_rgba(), [Rgba::rgb(255, 0, 0)]);
    }
}

#[test]
fn animation_metadata_preserves_loop_count_and_comments() {
    let mut gif = b"GIF89a\x01\0\x01\0\x80\0\0\xff\0\0\0\xff\0".to_vec();
    gif.extend_from_slice(b"\x21\xff\x0bANIMEXTS1.0\x03\x01\x03\0\0");
    gif.extend_from_slice(b"\x21\xfe\x01\xc3\x02\xa9\xff\0");
    let frame = b"\x2c\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0";
    gif.extend_from_slice(frame);
    gif.extend_from_slice(frame);
    gif.extend_from_slice(b"\x21\xfe\x03end\0\x3b");

    let out = decode_gif(&gif).unwrap();
    assert_eq!(out.frames().len(), 2);
    assert_eq!(out.metadata().repeat(), zengif::Repeat::Count(3));
    assert_eq!(out.metadata().comments(), ["é\u{fffd}", "end"]);
}

#[test]
fn short_interlaced_frame_is_incomplete_at_data_end() {
    let gif = b"GIF89a\x01\0\x04\0\x80\0\0\xff\0\0\0\xff\0\x2c\0\0\0\0\x01\0\x04\0\x40\x02\x02\x44\x01\0\x3b";
    let error = decode_gif(gif).unwrap_err();
    assert!(
        matches!(error.error(), GifError::UnexpectedEof),
        "{error:?}"
    );
}

#[test]
fn screen_retains_unwind_safety_traits() {
    fn assert_traits<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
    assert_traits::<zengif::Screen>();
}
