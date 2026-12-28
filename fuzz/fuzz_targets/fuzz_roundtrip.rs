//! Fuzz target for encode/decode round-trip.
//!
//! Tests that valid decoded frames can be re-encoded and decoded again.
//! This exercises:
//! - Encoder state machine
//! - Frame encoding
//! - Palette handling
//! - Round-trip consistency

#![no_main]

use libfuzzer_sys::fuzz_target;
use zengif::{FrameInput, GifDecoderConfig, GifEncoderConfig, Limits, Repeat};

fuzz_target!(|data: &[u8]| {
    let limits = Limits::default()
        .with_max_dimensions(256, 256) // Very small for roundtrip fuzzing
        .with_max_total_pixels(65536)
        .with_max_frame_count(10) // Few frames for speed
        .with_max_file_size(512 * 1024)
        .with_max_memory(5 * 1024 * 1024)
        .with_max_decompression_ratio(100.0);

    // Step 1: Try to decode the input
    let decode_cfg = GifDecoderConfig::new().with_limits(limits.clone());
    let decoded = match decode_cfg.decode_request().decode(data) {
        Ok(result) if !result.frames().is_empty() => result,
        _ => return, // Need at least one valid frame
    };
    let frames = decoded.frames();

    // Step 2: Convert to FrameInput for encoding
    let mut frame_inputs = Vec::with_capacity(frames.len());
    for f in frames {
        let Ok(input) = FrameInput::new(f.pixels(), f.delay().max(1)) else {
            return;
        };
        frame_inputs.push(input);
    }

    // Step 3: Encode
    let encode_cfg = GifEncoderConfig::new()
        .with_repeat(Repeat::Once)
        .with_limits(limits.clone());

    let output = match encode_cfg.encode_request().encode_frames(&frame_inputs) {
        Ok(o) => o,
        Err(_) => return, // Encoding failure is acceptable
    };

    // Step 4: Decode the re-encoded output
    // Use relaxed limits for re-decode: the encoded output can have a very
    // different compression ratio than the original input (e.g., a 33-byte
    // adversarial GIF that decodes to 256x255 transparent canvas gets
    // re-encoded as ~400 bytes, giving a 164x ratio). The re-encoded data
    // is trusted (our encoder), so relax the decompression ratio.
    let redecode_cfg =
        GifDecoderConfig::new().with_limits(limits.with_max_decompression_ratio(10000.0));
    let redecoded = match redecode_cfg.decode_request().decode(output.data()) {
        Ok(d) => d,
        Err(_) => {
            // If we successfully encoded but can't decode, that's a bug!
            // But only if the output is non-empty
            if !output.data().is_empty() {
                panic!("Successfully encoded GIF but failed to decode it");
            }
            return;
        }
    };

    // Step 5: Verify basic consistency
    let redecoded_frames = redecoded.frames();
    debug_assert_eq!(
        redecoded_frames.len(),
        frame_inputs.len(),
        "Frame count mismatch after round-trip"
    );

    for (i, (orig, dec)) in frames.iter().zip(redecoded_frames.iter()).enumerate() {
        debug_assert_eq!(orig.width(), dec.width(), "Frame {} width mismatch", i);
        debug_assert_eq!(orig.height(), dec.height(), "Frame {} height mismatch", i);
    }
});
