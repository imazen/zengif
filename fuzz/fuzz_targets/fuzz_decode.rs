//! Fuzz target for full GIF decode path.
//!
//! Tests full-frame decoding through `GifDecoderConfig::decode_request`.
//! This exercises:
//! - Header validation
//! - LZW decompression
//! - Frame compositing
//! - Disposal method handling
//! - Transparency handling
//! - Memory tracking

#![no_main]

use libfuzzer_sys::fuzz_target;
use zengif::{GifDecoderConfig, Limits};

fuzz_target!(|data: &[u8]| {
    // Use restrictive limits for fuzzing to catch issues quickly
    let limits = Limits::default()
        .with_max_dimensions(1024, 1024) // Smaller for faster fuzzing
        .with_max_total_pixels(1_000_000) // 1 megapixel max
        .with_max_frame_count(100)
        .with_max_file_size(1024 * 1024) // 1 MB
        .with_max_memory(10 * 1024 * 1024) // 10 MB
        .with_max_decompression_ratio(100.0); // Tighter ratio for fuzzing

    let config = GifDecoderConfig::new().with_limits(limits);

    // Try to decode - we expect most inputs to fail gracefully
    let _ = config.decode_request().decode(data);
});
