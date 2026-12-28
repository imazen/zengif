#![cfg(feature = "std")]
//! Tests for cooperative cancellation via `how_far::Pulse` / `almost_enough::Stopper`.

use almost_enough::{Stop, Stopper};
use how_far::StopOnly;
use zengif::{Decoder, EncodeRequest, Encoder, EncoderConfig, FrameInput, GifError, Limits, Rgba};

fn minimal_gif() -> Vec<u8> {
    vec![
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
    ]
}

#[test]
fn decode_with_pre_cancelled_stopper() {
    let limits = Limits::default();
    let stop = Stopper::new();
    stop.cancel();
    let pulse = StopOnly::borrowed(&stop);

    let cursor = std::io::Cursor::new(minimal_gif());
    let result = Decoder::new(cursor, limits, Some(&pulse));

    match result {
        Ok(_) => panic!("Expected Cancelled error"),
        Err(err) => assert!(matches!(err.error(), GifError::Cancelled(_))),
    }
}

#[test]
fn decode_can_be_cancelled_between_frames() {
    let limits = Limits::default();
    let stop = Stopper::new();
    let stop_clone = stop.clone();
    let pulse = StopOnly::borrowed(&stop);

    let cursor = std::io::Cursor::new(minimal_gif());
    let mut decoder = Decoder::new(cursor, limits, Some(&pulse)).unwrap();

    let frame = decoder.next_frame(Some(&pulse)).unwrap();
    assert!(frame.is_some());

    stop_clone.cancel();
    let _ = decoder.next_frame(Some(&pulse));
}

#[test]
fn encode_with_pre_cancelled_stopper() {
    let config = EncoderConfig::new();
    let stop = Stopper::new();
    stop.cancel();
    let pulse = StopOnly::borrowed(&stop);
    let px = [Rgba::rgb(255, 0, 0); 4];
    let frame = FrameInput::from_rgba(2, 2, 10, &px).unwrap();

    let result = EncodeRequest::new(&config)
        .with_pulse(&pulse)
        .encode_frame(frame);

    match result {
        Ok(_) => panic!("Expected Cancelled error"),
        Err(err) => assert!(matches!(err.error(), GifError::Cancelled(_))),
    }
}

#[test]
#[cfg(any(
    feature = "zenquant",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
fn encode_can_be_cancelled_between_frames() {
    let config = EncoderConfig::new();
    let stop = Stopper::new();
    let stop_clone = stop.clone();
    let pulse = StopOnly::borrowed(&stop);

    let mut encoder = Encoder::new(2, 2, config).unwrap();

    let px1 = [Rgba::rgb(255, 0, 0); 4];
    let frame = FrameInput::from_rgba(2, 2, 10, &px1).unwrap();
    encoder.add_frame(frame, Some(&pulse)).unwrap();

    stop_clone.cancel();

    let px2 = [Rgba::rgb(0, 255, 0); 4];
    let frame2 = FrameInput::from_rgba(2, 2, 10, &px2).unwrap();
    let result = encoder.add_frame(frame2, Some(&pulse));

    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err().error(),
        GifError::Cancelled(_)
    ));
}

#[test]
fn stopper_clone_cancels_all() {
    let stop1 = Stopper::new();
    let stop2 = stop1.clone();
    let stop3 = stop1.clone();

    assert!(!stop1.should_stop());
    assert!(!stop2.should_stop());
    assert!(!stop3.should_stop());

    stop2.cancel();

    assert!(stop1.should_stop());
    assert!(stop2.should_stop());
    assert!(stop3.should_stop());
}
