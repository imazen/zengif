//! Replay seed inputs from `fuzz/regression/` through every fuzz target
//! entry point. Shared scaffolding lives in `zenutils-fuzz`.
//!
//! The decode/encode entry points exercised here (`decode_gif`, `encode_gif`,
//! `Decoder`, `EncoderConfig`) are gated behind the `std` feature, so this whole
//! test compiles to nothing without it (e.g. `--no-default-features`).
#![cfg(feature = "std")]

use std::io::Cursor;
use std::path::Path;
use zengif::{
    Decoder, EncodeRequest, EncoderConfig, FrameInput, GifDecoderConfig, Limits, Repeat,
    decode_gif_with,
};
use zenutils_fuzz::RegressionSuite;

const MIN_SEEDS: usize = 2;

fn replayable_seeds(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut found = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            found += replayable_seeds(&path);
        } else if path.is_file() {
            let lower = name.to_ascii_lowercase();
            if !lower.ends_with(".md") && !lower.ends_with(".txt") {
                found += 1;
            }
        }
    }
    found
}

fn assert_corpus_present() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/regression");
    let found = replayable_seeds(&dir);
    assert!(
        found >= MIN_SEEDS,
        "{} holds {found} replayable seeds, expected at least {MIN_SEEDS}",
        dir.display()
    );
}

fn fuzz_limits() -> Limits {
    Limits::default()
        .with_max_dimensions(1024, 1024)
        .with_max_total_pixels(1_000_000)
        .with_max_frame_count(100)
        .with_max_file_size(1024 * 1024)
        .with_max_memory(10 * 1024 * 1024)
        .with_max_decompression_ratio(100.0)
}

#[test]
fn fuzz_regression() {
    assert_corpus_present();
    RegressionSuite::new("fuzz/regression")
        .target("decode", |input| {
            let cfg = GifDecoderConfig::new().with_limits(fuzz_limits());
            let _ = decode_gif_with(input, &cfg, None);
        })
        .target("decode_streaming", |input| {
            let reader = Cursor::new(input);
            let Ok(mut decoder) = Decoder::new(reader, fuzz_limits(), None) else {
                return;
            };
            let mut frame_count = 0;
            while let Ok(Some(_frame)) = decoder.next_frame(None) {
                frame_count += 1;
                if frame_count >= 100 {
                    break;
                }
            }
        })
        .target("inventory", |_input| {
            #[cfg(feature = "inventory")]
            {
                use zencodec::decode::{DecodeJob, DecoderConfig};
                let inv = zengif::GifDecoderConfig::new()
                    .job()
                    .inventory(_input)
                    .expect("inventory must not fail on regression inputs");
                assert_eq!(inv.input_len(), _input.len() as u64);
                inv.validate().expect("inventory must validate");
            }
        })
        .target("roundtrip", |input| {
            let limits = Limits::default()
                .with_max_dimensions(256, 256)
                .with_max_total_pixels(65536)
                .with_max_frame_count(10)
                .with_max_file_size(512 * 1024)
                .with_max_memory(5 * 1024 * 1024)
                .with_max_decompression_ratio(100.0);
            let dec_cfg = GifDecoderConfig::new().with_limits(limits.clone());
            let Ok(decoded) = decode_gif_with(input, &dec_cfg, None) else {
                return;
            };
            if decoded.frames().is_empty() {
                return;
            }
            let frame_inputs: Vec<FrameInput<'_>> = decoded
                .frames()
                .iter()
                .map(|f| {
                    FrameInput::from_rgba(f.width(), f.height(), f.delay().max(1), f.as_rgba())
                        .unwrap()
                })
                .collect();
            let config = EncoderConfig::new()
                .with_repeat(Repeat::Once)
                .with_limits(limits.clone());
            let Ok(output) = EncodeRequest::new(&config).encode_frames(&frame_inputs) else {
                return;
            };
            if !output.data().is_empty() {
                let redecode_cfg = GifDecoderConfig::new()
                    .with_limits(limits.with_max_decompression_ratio(10000.0));
                let _ = decode_gif_with(output.data(), &redecode_cfg, None);
            }
        })
        .run();
}
