//! Basic usage example for zengif.
//!
//! Run with: cargo run --example basic

use zengif::{
    DecodeRequest, Decoder, EncodeRequest, EncoderConfig, FrameInput, GifDecoderConfig, Limits,
    Repeat, Rgba, decode_gif,
};

fn main() {
    // Example 1: Create and encode a simple animation
    println!("Creating a 3-frame animation...");
    let animation = create_animation();
    println!("Encoded GIF size: {} bytes", animation.len());

    // Example 2: Decode the animation
    println!("\nDecoding animation...");
    decode_animation(&animation);

    // Example 3: Streaming decode
    println!("\nStreaming decode...");
    streaming_decode(&animation);

    // Example 4: Using limits for security
    println!("\nTesting limits...");
    test_limits(&animation);
}

/// Create a simple 3-frame animation (red -> green -> blue).
fn create_animation() -> Vec<u8> {
    let width = 64;
    let height = 64;

    // Create frames with solid colors
    let red = vec![Rgba::rgb(255, 0, 0); width as usize * height as usize];
    let green = vec![Rgba::rgb(0, 255, 0); width as usize * height as usize];
    let blue = vec![Rgba::rgb(0, 0, 255); width as usize * height as usize];

    let frames = [
        FrameInput::from_rgba(width, height, 50, &red).unwrap(),
        FrameInput::from_rgba(width, height, 50, &green).unwrap(),
        FrameInput::from_rgba(width, height, 50, &blue).unwrap(),
    ];

    // Configure encoder
    let config = EncoderConfig::new()
        .with_repeat(Repeat::Infinite) // Loop forever
        .with_transparency(true); // Enable transparency optimization

    EncodeRequest::new(&config)
        .encode_frames(&frames)
        .expect("Failed to encode GIF")
        .into_vec()
}

/// Decode an animation using the convenience function.
fn decode_animation(data: &[u8]) {
    let decoded = decode_gif(data).expect("Failed to decode GIF");

    println!(
        "  Dimensions: {}x{}",
        decoded.metadata().width(),
        decoded.metadata().height()
    );
    println!("  Frame count: {}", decoded.frames().len());
    println!("  Loop: {:?}", decoded.metadata().repeat());

    for (i, frame) in decoded.frames().iter().enumerate() {
        println!(
            "  Frame {}: {}x{}, delay={}cs",
            i,
            frame.width(),
            frame.height(),
            frame.delay()
        );
    }
}

/// Streaming decode - process frames one at a time.
fn streaming_decode(data: &[u8]) {
    let limits = Limits::default();
    let cursor = std::io::Cursor::new(data);

    let mut decoder = Decoder::new(cursor, limits, None).expect("Failed to create decoder");

    println!("  Canvas: {}x{}", decoder.width(), decoder.height());

    let mut frame_count = 0;
    while let Some(frame) = decoder.next_frame(None).expect("Failed to read frame") {
        println!(
            "  Streamed frame {}: {} pixels, delay={}cs",
            frame_count,
            frame.as_rgba().len(),
            frame.delay()
        );
        frame_count += 1;
    }
}

/// Demonstrate using limits for security.
fn test_limits(data: &[u8]) {
    // Strict limits for untrusted input
    let strict_limits = Limits::default()
        .with_max_dimensions(1024, 1024) // Max 1024x1024
        .with_max_total_pixels(1_000_000) // Max 1M pixels per frame
        .with_max_frame_count(100) // Max 100 frames
        .with_max_memory(50 * 1024 * 1024); // Max 50MB total

    let cfg = GifDecoderConfig::new();
    let result = DecodeRequest::new(&cfg)
        .with_limits(&strict_limits)
        .decode(data);

    match result {
        Ok(decoded) => {
            println!(
                "  Passed limits: {}x{}, {} frames",
                decoded.metadata().width(),
                decoded.metadata().height(),
                decoded.frames().len()
            );
        }
        Err(e) => {
            println!("  Rejected by limits: {}", e);
        }
    }

    // Very restrictive limits (will reject our animation)
    let tiny_limits = Limits::default().with_max_dimensions(10, 10);

    let result = DecodeRequest::new(&cfg)
        .with_limits(&tiny_limits)
        .decode(data);

    match result {
        Ok(_) => println!("  Unexpectedly passed tiny limits"),
        Err(e) => println!("  Correctly rejected by tiny limits: {}", e.error()),
    }
}
