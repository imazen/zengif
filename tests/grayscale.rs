#![cfg(any(
    feature = "zenquant",
    feature = "__quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
//! Native grayscale fast path (issue #4).

use zengif::{EncodeRequest, Encoder, EncoderConfig, FrameInput, Repeat, Rgba, decode_gif};

fn gray(v: u8) -> Rgba {
    Rgba::rgb(v, v, v)
}

fn gray_config() -> EncoderConfig {
    EncoderConfig::new().with_quality(100)
}

fn full_range_gray_pixels() -> Vec<Rgba> {
    (0..256u16).map(|v| gray(v as u8)).collect()
}

#[test]
fn single_frame_grayscale_is_lossless() {
    let original = full_range_gray_pixels();
    let frame = FrameInput::from_rgba(16, 16, 0, &original).unwrap();
    let cfg = gray_config().with_repeat(Repeat::Once);
    let encoded = EncodeRequest::new(&cfg).encode_frame(frame).unwrap();

    let decoded = decode_gif(encoded.data()).unwrap();
    assert_eq!(decoded.frames().len(), 1);
    assert_eq!(decoded.frames()[0].as_rgba(), original.as_slice());
}

#[test]
fn decoded_palette_is_grayscale() {
    let px = full_range_gray_pixels();
    let cfg = gray_config().with_repeat(Repeat::Once);
    let encoded = EncodeRequest::new(&cfg)
        .encode_frame(FrameInput::from_rgba(16, 16, 0, &px).unwrap())
        .unwrap();

    let decoded = decode_gif(encoded.data()).unwrap();
    let palette = decoded.frames()[0]
        .palette()
        .expect("decoded frame should expose its palette");

    for c in palette.entries() {
        assert!(
            c[0] == c[1] && c[1] == c[2],
            "palette entry {c:?} is not a true gray"
        );
    }
}

#[test]
fn grayscale_animation_round_trips_losslessly() {
    let a = vec![gray(40); 8 * 8];
    let mut b = vec![gray(40); 8 * 8];
    for y in 2..6 {
        for x in 2..6 {
            b[y * 8 + x] = gray(200);
        }
    }
    let frames = [
        FrameInput::from_rgba(8, 8, 10, &a).unwrap(),
        FrameInput::from_rgba(8, 8, 10, &b).unwrap(),
    ];
    let cfg = gray_config();
    let encoded = EncodeRequest::new(&cfg).encode_frames(&frames).unwrap();

    let decoded = decode_gif(encoded.data()).unwrap();
    assert_eq!(decoded.frames().len(), 2);
    assert_eq!(decoded.metadata().width(), 8);
    assert_eq!(decoded.frames()[0].as_rgba(), a.as_slice());
    assert_eq!(decoded.frames()[1].as_rgba(), b.as_slice());

    let palette = decoded.frames()[1].palette().unwrap();
    for c in palette.entries() {
        assert!(c[0] == c[1] && c[1] == c[2]);
    }
}

#[test]
fn grayscale_lossless_with_per_frame_palette() {
    let original = full_range_gray_pixels();
    let cfg = gray_config()
        .with_shared_palette(false)
        .with_repeat(Repeat::Once);
    let encoded = EncodeRequest::new(&cfg)
        .encode_frame(FrameInput::from_rgba(16, 16, 0, &original).unwrap())
        .unwrap();

    let decoded = decode_gif(encoded.data()).unwrap();
    assert_eq!(decoded.frames()[0].as_rgba(), original.as_slice());
}

#[test]
fn full_range_gray_survives_midstream_byte_cap_flush() {
    let original = full_range_gray_pixels();
    let cfg = gray_config().with_max_buffer_bytes(1);
    let encoded = EncodeRequest::new(&cfg)
        .encode_frame(FrameInput::from_rgba(16, 16, 0, &original).unwrap())
        .unwrap();

    let decoded = decode_gif(encoded.data()).unwrap();
    assert_eq!(decoded.frames()[0].as_rgba(), original.as_slice());

    let palette = decoded.frames()[0].palette().expect("frame palette");
    let expected: Vec<[u8; 3]> = (0..=255u8).map(|i| [i, i, i]).collect();
    assert_eq!(palette.entries(), expected.as_slice());
}

#[test]
fn fast_path_gated_off_below_quality_100() {
    let mut pixels: Vec<Rgba> = (0..256u16).map(|v| gray(v as u8)).collect();
    pixels.extend(std::iter::repeat_n(gray(200), 16));
    let frame = FrameInput::from_rgba(16, 17, 0, &pixels).unwrap();
    let at = |q: u8| {
        let cfg = EncoderConfig::new()
            .with_quality(q)
            .with_shared_palette(false)
            .with_repeat(Repeat::Once);
        EncodeRequest::new(&cfg)
            .encode_frame(frame.clone())
            .unwrap()
            .into_vec()
    };
    let q100 = at(100);
    let q80 = at(80);
    assert_ne!(q100, q80);

    let decoded100 = decode_gif(&q100).unwrap();
    let pal100 = decoded100.frames()[0].palette().expect("q100 palette");
    let expected: Vec<[u8; 3]> = (0..=255u8).map(|i| [i, i, i]).collect();
    assert_eq!(pal100.entries(), expected.as_slice());
}

#[test]
fn partial_gray_change_after_slotless_flush_is_lossless() {
    let f0: Vec<Rgba> = (0..64u16).map(|i| gray(i as u8)).collect();
    let mut f1 = f0.clone();
    let at = |r: usize, c: usize| r * 8 + c;
    f1[at(1, 1)] = gray(40);
    f1[at(5, 5)] = gray(50);

    let cfg = gray_config().with_max_buffer_frames(1);
    let frames = [
        FrameInput::from_rgba(8, 8, 10, &f0).unwrap(),
        FrameInput::from_rgba(8, 8, 10, &f1).unwrap(),
    ];
    let encoded = EncodeRequest::new(&cfg).encode_frames(&frames).unwrap();

    let decoded = decode_gif(encoded.data()).unwrap();
    assert_eq!(decoded.frames().len(), 2);
    assert_eq!(decoded.frames()[0].as_rgba(), f0.as_slice());
    assert_eq!(decoded.frames()[1].as_rgba(), f1.as_slice());
}

#[test]
fn later_frame_source_transparency_is_not_dropped() {
    let p = 20usize;
    let mut f0 = vec![gray(10); 64];
    f0[p] = gray(200);
    let mut f1 = vec![gray(10); 64];
    f1[p] = Rgba::new(30, 30, 30, 0);

    let cfg = gray_config().with_max_buffer_frames(1);
    let frames = [
        FrameInput::from_rgba(8, 8, 10, &f0).unwrap(),
        FrameInput::from_rgba(8, 8, 10, &f1).unwrap(),
    ];
    let encoded = EncodeRequest::new(&cfg).encode_frames(&frames).unwrap();

    let decoded = decode_gif(encoded.data()).unwrap();
    assert_eq!(decoded.frames()[1].as_rgba()[p], Rgba::TRANSPARENT);
    assert_eq!(decoded.frames()[1].as_rgba()[0], gray(10));
}

#[test]
fn gray_then_color_frame_keeps_its_color() {
    let g_px = vec![gray(100); 64];
    let r_px = vec![Rgba::rgb(220, 10, 10); 64];
    let cfg = gray_config().with_max_buffer_frames(1);
    let frames = [
        FrameInput::from_rgba(8, 8, 10, &g_px).unwrap(),
        FrameInput::from_rgba(8, 8, 10, &r_px).unwrap(),
    ];
    let encoded = EncodeRequest::new(&cfg).encode_frames(&frames).unwrap();

    let decoded = decode_gif(encoded.data()).unwrap();
    assert_eq!(decoded.frames().len(), 2);
    let p0 = decoded.frames()[0].as_rgba()[0];
    assert!(p0.r == p0.g && p0.g == p0.b);
    let p1 = decoded.frames()[1].as_rgba()[0];
    assert!(p1.r > 150 && p1.g < 80 && p1.b < 80);
}

#[cfg(feature = "quantizr")]
#[test]
fn gray_path_never_larger_than_lossless_quantizer() {
    use zengif::{Limits, QuantizrQuantizer};

    type Pat = fn(usize) -> u8;
    let cases: [(&str, Pat); 3] = [
        ("gradient", |i| (i % 256) as u8),
        ("document", |i| if i % 37 < 3 { 0 } else { 255 }),
        ("hi_entropy", |i| (i.wrapping_mul(2654435761) >> 13) as u8),
    ];
    let (w, h) = (128u16, 128u16);
    for (name, f) in cases {
        let px: Vec<Rgba> = (0..usize::from(w) * usize::from(h))
            .map(|i| gray(f(i)))
            .collect();
        let frame = FrameInput::from_rgba(w, h, 0, &px).unwrap();

        let g_cfg = gray_config()
            .with_repeat(Repeat::Once)
            .with_limits(Limits::none());
        let g = EncodeRequest::new(&g_cfg)
            .encode_frame(frame.clone())
            .unwrap();

        let qz_cfg = EncoderConfig::new()
            .with_repeat(Repeat::Once)
            .with_quality(99) // below 100 so Quantizr runs instead of gray fast path
            .with_dithering(0.0)
            .with_limits(Limits::none());
        let qz_quant = QuantizrQuantizer::new();
        let qz = EncodeRequest::new(&qz_cfg)
            .with_quantizer(&qz_quant)
            .encode_frame(frame)
            .unwrap();

        assert!(
            g.data().len() <= qz.data().len(),
            "{name}: gray path ({} bytes) must not exceed lossless quantizr ({} bytes)",
            g.data().len(),
            qz.data().len()
        );
        let decoded = decode_gif(g.data()).unwrap();
        assert_eq!(decoded.frames()[0].as_rgba(), px.as_slice());
    }
}

#[test]
fn streaming_grayscale_round_trips_losslessly() {
    let original = full_range_gray_pixels();
    let config = gray_config().with_repeat(Repeat::Once);
    let mut encoder = Encoder::new(16, 16, config).unwrap();
    encoder
        .add_frame(FrameInput::from_rgba(16, 16, 0, &original).unwrap(), None)
        .unwrap();
    let encoded = encoder.finish(None).unwrap();

    let decoded = decode_gif(encoded.data()).unwrap();
    assert_eq!(decoded.frames()[0].as_rgba(), original.as_slice());
}
