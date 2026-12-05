//! Empirical validation of the curated sweep axes (`zengif::sweep`) —
//! playbook patterns 6 + 14 + 15 (`zenjpeg/docs/VARIANT_GENERATION.md`).
//!
//! Gates: every cell must encode AND decode (pattern 14) with matching
//! dimensions and exactly one frame; every curated step must change
//! output bytes vs the default stratum somewhere (liveness). GIF is
//! quantizer-lossy, so there is no exactness gate — but the palette-
//! friendly corpus leg (≤256 distinct colors) must roundtrip pixels
//! EXACTLY at quality 100 with dithering 0 (the quantizer has nothing
//! to lose there; if that drifts, a backend is broken, not "lossy").
//! Corpus: palette bands / noise / odd 509×381 / tiny (pattern 15:
//! odd dims exercise width-edge paths).

// Mirrors the lib's gating: `zengif::sweep` needs a quantizer backend,
// `encode_gif`/`decode_gif` need std.
#![cfg(all(
    feature = "std",
    any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    )
))]

use zencodec::encode::EncoderConfig as _;
use zencodec::estimate::ImageCharacteristics;
use zengif::sweep::{QualityGrid, SweepAxes, SweepVariant, fingerprint, plan};
use zengif::{FrameInput, GifEncoderConfig, Limits, Rgba, decode_gif, encode_gif};
use zenpixels::PixelFormat;

fn adapter(variant: &SweepVariant) -> GifEncoderConfig {
    let mut config = GifEncoderConfig::new();
    *config.inner_mut() = variant.build();
    config
}

fn px(r: u8, g: u8, b: u8) -> Rgba {
    Rgba { r, g, b, a: 255 }
}

fn bands(w: usize, h: usize) -> Vec<Rgba> {
    let palette = [
        px(220, 50, 47),
        px(38, 139, 210),
        px(133, 153, 0),
        px(181, 137, 0),
        px(42, 161, 152),
        px(253, 246, 227),
    ];
    (0..w * h)
        .map(|i| palette[((i % w) / 17 + (i / w) / 23) % palette.len()])
        .collect()
}

fn noise(w: usize, h: usize, mut state: u32) -> Vec<Rgba> {
    (0..w * h)
        .map(|_| {
            let mut n = || {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state >> 24) as u8
            };
            px(n(), n(), n())
        })
        .collect()
}

struct Image {
    name: &'static str,
    w: u16,
    h: u16,
    pixels: Vec<Rgba>,
}

fn corpus() -> Vec<Image> {
    vec![
        Image {
            name: "bands256",
            w: 256,
            h: 256,
            pixels: bands(256, 256),
        },
        Image {
            name: "noise256",
            w: 256,
            h: 256,
            pixels: noise(256, 256, 0x9e37_79b9),
        },
        Image {
            name: "odd509x381",
            w: 509,
            h: 381,
            pixels: bands(509, 381),
        },
        Image {
            name: "tiny48",
            w: 48,
            h: 48,
            pixels: noise(48, 48, 0x1234_5678),
        },
    ]
}

fn encode_cell(v: &zengif::sweep::SweepVariant, img: &Image) -> Vec<u8> {
    let frame = FrameInput::new(img.w, img.h, 0, img.pixels.clone());
    encode_gif(
        vec![frame],
        img.w,
        img.h,
        v.build(),
        Limits::none(),
        &enough::Unstoppable,
    )
    .unwrap_or_else(|e| panic!("encode failed on {}: {e:?}", img.name))
}

#[test]
fn sweep_cells_decode_and_steps_are_live() {
    let p = plan(
        &SweepAxes::modes_full(),
        &QualityGrid::Explicit(vec![10, 50, 85]),
    );
    assert!(p.cells[0].id.starts_with("gif-"));
    assert_eq!(p.cells[0].deviations, 0);
    let images = corpus();
    let mut failures: Vec<String> = Vec::new();

    let subset: Vec<usize> = p
        .cells
        .iter()
        .enumerate()
        .take_while(|(_, c)| c.deviations <= 1)
        .map(|(i, _)| i)
        .collect();

    // bytes[cell][image]
    let mut bytes: Vec<Vec<usize>> = vec![Vec::new(); p.cells.len()];
    for &ci in &subset {
        let cell = &p.cells[ci];
        let config = adapter(&cell.variant);
        for img in &images {
            let image =
                ImageCharacteristics::new(img.w.into(), img.h.into(), PixelFormat::RGBA8_SRGB);
            let point = config.try_resolve_operating_point(&image).unwrap();
            assert_eq!(
                point.resolved_fingerprint(),
                Some(cell.fingerprint),
                "{} on {}",
                cell.id,
                img.name
            );
            let gif = encode_cell(&cell.variant, img);
            // Pattern 14: every cell must decode.
            match decode_gif(&gif, Limits::none(), &enough::Unstoppable) {
                Ok((meta, frames, _stats)) => {
                    if (meta.width, meta.height) != (img.w, img.h) {
                        failures.push(format!(
                            "DIMS: {} on {}: {}x{}",
                            cell.id, img.name, meta.width, meta.height
                        ));
                    }
                    if frames.len() != 1 {
                        failures.push(format!(
                            "FRAMES: {} on {}: {}",
                            cell.id,
                            img.name,
                            frames.len()
                        ));
                    }
                }
                Err(e) => failures.push(format!(
                    "UNDECODABLE CELL: {} on {}: {e:?}",
                    cell.id, img.name
                )),
            }
            bytes[ci].push(gif.len());
        }
    }

    // Liveness: every dev-1 stratum must differ from the default stratum
    // somewhere (compare per-q rows: cells are (stratum × q) flattened —
    // match on the q suffix).
    let q_of = |id: &str| id.rsplit_once("_q").map(|(_, q)| q.to_string());
    for &ci in &subset {
        let c = &p.cells[ci];
        if c.deviations != 1 {
            continue;
        }
        let q = q_of(&c.id).unwrap();
        let base = subset.iter().find(|&&bi| {
            p.cells[bi].deviations == 0 && q_of(&p.cells[bi].id).as_deref() == Some(q.as_str())
        });
        let Some(&bi) = base else { continue };
        if bytes[ci] == bytes[bi] {
            failures.push(format!(
                "INERT STEP: {} byte-matched the default stratum on every image",
                c.id
            ));
        }
    }

    // Exactness on representable content: ≤256-color bands at q100/d0
    // must roundtrip pixel-exact through every compiled backend.
    for backend in zengif::sweep::compiled_backends() {
        let v = zengif::sweep::SweepVariant {
            quality: 100,
            dithering: 0.0,
            backend,
        };
        let img = &images[0]; // bands256: 6 distinct colors
        let gif = encode_cell(&v, img);
        let (_, frames, _) = decode_gif(&gif, Limits::none(), &enough::Unstoppable).unwrap();
        let decoded = &frames[0].pixels;
        if decoded.len() != img.pixels.len()
            || decoded
                .iter()
                .zip(&img.pixels)
                .any(|(a, b)| (a.r, a.g, a.b) != (b.r, b.g, b.b))
        {
            failures.push(format!(
                "PALETTE-REPRESENTABLE ROUNDTRIP MISMATCH: backend {backend:?} at q100/d0"
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "{} hard failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[cfg(feature = "zenquant")]
#[test]
fn resolved_variants_match_the_adapter_across_effort_decode_and_custom_params() {
    use std::collections::BTreeSet;
    use zencodec::encode::{ConflictPolicy, DecodeComplexity, Effort, EncodeParams};
    use zengif::{GifCustomParams, QuantizerBackend};

    let variant = SweepVariant {
        quality: 80,
        dithering: 0.5,
        backend: QuantizerBackend::Zenquant,
    };
    let config = adapter(&variant);
    let image = ImageCharacteristics::new(381, 509, PixelFormat::RGBA8_SRGB);
    let base = fingerprint(&variant);
    let mut seen = BTreeSet::new();
    for effort in [
        Effort::FASTEST,
        Effort::adaptive(0.25),
        Effort::codec_specific(12_000),
    ] {
        for custom in [
            GifCustomParams::new().with_max_colors(16),
            GifCustomParams::new().with_dithering(0.0),
            GifCustomParams::new()
                .with_shared_palette(true)
                .with_transparency(true)
                .with_lossy_tolerance(4),
        ] {
            let mut aliases = BTreeSet::new();
            for tier in [
                DecodeComplexity::Normal,
                DecodeComplexity::Unconstrained,
                DecodeComplexity::Fastest,
            ] {
                let params = EncodeParams::new()
                    .with_effort(effort)
                    .with_decode_complexity(tier)
                    .with_custom(custom.clone())
                    .with_conflict_policy(ConflictPolicy::SnapToSupported);
                let native = variant.resolve(&params, &image).unwrap();
                let digest = fingerprint(native);
                let point = config
                    .try_resolve_operating_point_with(&params, &image)
                    .unwrap();
                assert_eq!(point.resolved_fingerprint(), Some(digest));
                assert_ne!(digest, base);
                aliases.insert(digest);
            }
            assert_eq!(aliases.len(), 1, "all requests select GIF LZW");
            assert!(seen.insert(*aliases.first().unwrap()));
        }
    }
    assert_eq!(seen.len(), 9);

    let params = EncodeParams::new().with_effort(Effort::adaptive(0.25));
    let small = ImageCharacteristics::new(96, 96, PixelFormat::RGBA8_SRGB);
    assert_ne!(
        fingerprint(variant.resolve(&params, &small).unwrap()),
        fingerprint(variant.resolve(&params, &image).unwrap())
    );

    let params = EncodeParams::new().with_effort(Effort::codec_specific(12_000));
    let native = variant.resolve(&params, &image).unwrap();
    let sampled = fingerprint(native.clone());
    let mut reused = GifEncoderConfig::new();
    *reused.inner_mut() = native;
    let point = reused.try_resolve_operating_point(&image).unwrap();
    assert_eq!(point.resolved_fingerprint(), Some(sampled));
    assert_eq!(point.effective_native_effort(), Some(12_000));
    let at_max = reused
        .try_with_effort(Effort::MAX_PRACTICAL)
        .unwrap()
        .try_resolve_operating_point(&image)
        .unwrap();
    assert_eq!(at_max.resolved_fingerprint(), Some(base));
}

#[cfg(all(feature = "__expert", feature = "zenquant"))]
#[test]
fn each_effective_expert_override_changes_the_digest() {
    use zengif::sweep::compiled_backends;
    use zengif::{InternalParams, QuantizerBackend};

    let variant = SweepVariant {
        quality: 80,
        dithering: 0.5,
        backend: QuantizerBackend::Zenquant,
    };
    let base = fingerprint(&variant);
    assert_eq!(
        fingerprint(variant.build_with_internal_params(InternalParams::default())),
        base
    );

    let mut quality = InternalParams::default();
    quality.quality = Some(50);
    let mut dithering = InternalParams::default();
    dithering.dithering = Some(0.0);
    let mut transparency = InternalParams::default();
    transparency.use_transparency = Some(true);
    let image = ImageCharacteristics::new(40, 30, PixelFormat::RGBA8_SRGB);
    for params in [quality, dithering, transparency] {
        let native = variant.build_with_internal_params(params);
        let mut config = GifEncoderConfig::new();
        *config.inner_mut() = native.clone();
        let digest = fingerprint(native);
        assert_ne!(digest, base);
        assert_eq!(
            config
                .try_resolve_operating_point(&image)
                .unwrap()
                .resolved_fingerprint(),
            Some(digest)
        );
    }

    for backend in compiled_backends() {
        let mut preference = InternalParams::default();
        preference.quantizer_preference = Some(vec![backend]);
        let digest = fingerprint(variant.build_with_internal_params(preference));
        if backend == variant.backend {
            assert_eq!(digest, base, "the preference resolves to the same backend");
        } else {
            assert_ne!(digest, base);
        }
    }
}
