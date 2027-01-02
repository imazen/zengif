//! Test hybrid palette mode (shared with per-frame fallback)

use fast_ssim2::{PixelFormat, PixelView};
use std::fs;
use std::path::Path;
use zengif::{Decoder, EncodeRequest, EncoderConfig, FrameInput, Limits, Repeat, Rgba};

fn decode_to_frames(data: &[u8]) -> Option<(u16, u16, Vec<Vec<Rgba>>)> {
    let cursor = std::io::Cursor::new(data);
    let mut decoder = Decoder::new(cursor, Limits::none(), None).ok()?;
    let metadata = decoder.metadata().clone();
    let mut frames = Vec::new();
    while let Some(frame) = decoder.next_frame(None).ok()? {
        frames.push(frame.as_rgba().to_vec());
    }
    Some((metadata.width(), metadata.height(), frames))
}

fn compute_ssim2(original: &[Rgba], encoded: &[Rgba], width: usize, height: usize) -> f64 {
    let orig_rgb: Vec<u8> = original.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
    let enc_rgb: Vec<u8> = encoded.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
    let (Ok(w), Ok(h)) = (u32::try_from(width), u32::try_from(height)) else {
        return -1.0;
    };
    let Ok(orig_view) = PixelView::from_bytes(&orig_rgb, w, h, PixelFormat::RGB8_SRGB) else {
        return -1.0;
    };
    let Ok(enc_view) = PixelView::from_bytes(&enc_rgb, w, h, PixelFormat::RGB8_SRGB) else {
        return -1.0;
    };
    fast_ssim2::compute_ssimulacra2(&orig_view, &enc_view).unwrap_or(-1.0)
}

#[test]
fn test_hybrid_palette_quality() {
    let test_dir = Path::new("/tmp/gif-testset");
    if !test_dir.exists() {
        eprintln!("Test directory not found");
        return;
    }

    let problem_gifs = ["spinner", "cat_typing"];

    for entry in fs::read_dir(test_dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy();

        if !problem_gifs.iter().any(|p| name.contains(p)) {
            continue;
        }

        let data = fs::read(&path).unwrap();
        let (width, height, original_frames) = decode_to_frames(&data).unwrap();
        let w = width as usize;
        let h = height as usize;

        let frame_inputs: Vec<FrameInput<'_>> = original_frames
            .iter()
            .map(|pixels| FrameInput::from_rgba(width, height, 10, pixels).unwrap())
            .collect();

        for (mode_name, shared, threshold) in [
            ("Per-frame only", false, None),
            ("Shared only", true, None),
            ("Hybrid (threshold=15)", true, Some(15.0)),
            ("Hybrid (threshold=10)", true, Some(10.0)),
            ("Hybrid (threshold=5)", true, Some(5.0)),
        ] {
            let mut config = EncoderConfig::new()
                .with_repeat(Repeat::Infinite)
                .with_shared_palette(shared)
                .with_limits(Limits::none());
            if let Some(t) = threshold {
                config = config.with_palette_error_threshold(Some(t));
            } else if shared {
                config = config.with_palette_error_threshold(None);
            }
            let output = EncodeRequest::new(&config)
                .encode_frames(&frame_inputs)
                .unwrap();

            let (_, _, encoded_frames) = decode_to_frames(output.data()).unwrap();

            let mut scores = Vec::new();
            for i in 0..original_frames.len().min(encoded_frames.len()) {
                let score = compute_ssim2(&original_frames[i], &encoded_frames[i], w, h);
                if score >= 0.0 {
                    scores.push(score);
                }
            }

            let avg = scores.iter().sum::<f64>() / scores.len() as f64;
            let worst = scores.iter().cloned().fold(f64::INFINITY, f64::min);

            println!(
                "{:<25} {:>7}KB  avg={:>5.1}  worst={:>5.1}",
                mode_name,
                output.data().len() / 1024,
                avg,
                worst
            );
        }
    }
}
