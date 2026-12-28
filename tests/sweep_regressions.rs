//! Regressions for sweep issue #14.
#![cfg(feature = "std")]

use zengif::{EncodeRequest, EncoderConfig, FrameInput, Palette, Repeat, Rgba, decode_gif};

const CHANGED: [(u16, u16); 2] = [(2, 2), (61, 61)];

fn two_frame_pixels(w: u16, h: u16) -> (Vec<Rgba>, Vec<Rgba>) {
    let mut f1 = Vec::with_capacity(usize::from(w) * usize::from(h));
    for y in 0..h {
        for x in 0..w {
            f1.push(Rgba::rgb(
                (x * 3 % 200) as u8 + 20,
                (y * 5 % 200) as u8 + 20,
                ((x + y) * 7 % 200) as u8 + 20,
            ));
        }
    }
    let mut f2 = f1.clone();
    for &(x, y) in &CHANGED {
        f2[usize::from(y) * usize::from(w) + usize::from(x)] = Rgba::rgb(250, 250, 250);
    }
    (f1, f2)
}

fn assert_static_region_survives(gif: &[u8], w: u16, h: u16, ctx: &str) {
    let out = decode_gif(gif).unwrap_or_else(|e| panic!("{ctx}: decode failed: {e}"));
    let frames = out.frames();
    assert_eq!(frames.len(), 2, "{ctx}: frame count");
    let (a, b) = (frames[0].as_rgba(), frames[1].as_rgba());
    let mut wrong = 0usize;
    for y in 0..h {
        for x in 0..w {
            if CHANGED.contains(&(x, y)) {
                continue;
            }
            let i = usize::from(y) * usize::from(w) + usize::from(x);
            if a[i] != b[i] {
                wrong += 1;
            }
        }
    }
    assert_eq!(
        wrong, 0,
        "{ctx}: {wrong} unchanged pixels repainted — diff markers were encoded onto opaque palette entries"
    );
    for &(x, y) in &CHANGED {
        let i = usize::from(y) * usize::from(w) + usize::from(x);
        assert_ne!(a[i], b[i], "{ctx}: change at ({x},{y}) lost");
    }
}

#[cfg(any(
    feature = "zenquant",
    feature = "__quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
#[test]
fn diff_static_region_survives_shared_palette() {
    let (w, h) = (64u16, 64u16);
    let (p1, p2) = two_frame_pixels(w, h);
    let frames = [
        FrameInput::from_rgba(w, h, 10, &p1).unwrap(),
        FrameInput::from_rgba(w, h, 10, &p2).unwrap(),
    ];
    let config = EncoderConfig::new()
        .with_repeat(Repeat::Once)
        .with_transparency(true);
    let gif = EncodeRequest::new(&config).encode_frames(&frames).unwrap();
    assert_static_region_survives(gif.data(), w, h, "shared-palette");
}

#[test]
fn diff_static_region_survives_passthrough_opaque_palette() {
    let (w, h) = (64u16, 64u16);
    let palette = Palette::from_rgb_bytes(&[
        0, 0, 0, 255, 255, 255, 200, 40, 40, 40, 200, 40, 40, 40, 200, 200, 200, 40,
    ])
    .unwrap();
    let (p1, p2) = two_frame_pixels(w, h);
    let frames = [
        FrameInput::from_rgba(w, h, 10, &p1)
            .unwrap()
            .with_remap_palette(palette.as_ref()),
        FrameInput::from_rgba(w, h, 10, &p2)
            .unwrap()
            .with_remap_palette(palette.as_ref()),
    ];
    let config = EncoderConfig::new()
        .with_repeat(Repeat::Once)
        .with_transparency(true);
    let gif = EncodeRequest::new(&config).encode_frames(&frames).unwrap();
    assert_static_region_survives(gif.data(), w, h, "passthrough-opaque-palette");
}

#[cfg(feature = "__quantette")]
#[test]
fn quantette_dark_pixels_stay_opaque() {
    let (w, h) = (32u16, 32u16);
    let mut px = Vec::with_capacity(usize::from(w) * usize::from(h));
    for y in 0..h {
        for x in 0..w {
            if x < w / 2 {
                px.push(Rgba::new(8, 8, 8, 255));
            } else if y < h / 2 {
                px.push(Rgba::new(0, 0, 0, 0));
            } else {
                px.push(Rgba::rgb(220, 40, 40));
            }
        }
    }
    let config = EncoderConfig::new()
        .with_repeat(Repeat::Once)
        .with_transparency(true)
        .with_quantizer_preference(vec![zengif::QuantizerBackend::Quantette]);
    let gif = EncodeRequest::new(&config)
        .encode_frame(FrameInput::from_rgba(w, h, 10, &px).unwrap())
        .unwrap();
    let decoded = decode_gif(gif.data()).unwrap();
    let f = decoded.frames()[0].as_rgba();
    for y in 0..usize::from(h) {
        for x in 0..usize::from(w / 2) {
            let p = f[y * usize::from(w) + x];
            assert_eq!(
                p.a, 255,
                "dark opaque pixel ({x},{y}) became transparent (issue #14): {p:?}"
            );
        }
    }
    let hole = f[usize::from(w) - 1];
    assert_eq!(hole.a, 0, "transparent hole was flattened: {hole:?}");
}
