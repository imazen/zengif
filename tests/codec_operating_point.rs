#![cfg(feature = "std")]

use zencodec::encode::{
    ConflictPolicy, CustomCodecParams, CustomParamsError, DecodeComplexity, Effort, EffortError,
    EncodeParams, EncodeParamsError, EncoderConfig, ResolutionAdjustment, ResolutionAxis,
    custom_params_eq,
};
use zencodec::estimate::ImageCharacteristics;
use zengif::{GifCustomParams, GifEncoderConfig};
use zenpixels::PixelFormat;

const RGBA: PixelFormat = PixelFormat::RGBA8_SRGB;

#[test]
fn decode_tier_aliases_and_snap() {
    let config = GifEncoderConfig::new();
    let options = config.supported_decode_complexities();
    assert_eq!(options.len(), 1);
    let tier = options[0];
    assert_eq!(tier.tier(), DecodeComplexity::Normal);
    assert!(tier.matches(DecodeComplexity::Unconstrained));
    assert!(tier.decode_cost().unwrap() > 0.0);
    assert_eq!(tier.native_level(), None);
    assert!(
        config
            .check_decode_complexity(DecodeComplexity::Fast)
            .is_err()
    );

    let image = ImageCharacteristics::new(24, 16, RGBA);
    let normal = config
        .clone()
        .try_with_decode_complexity(DecodeComplexity::Normal)
        .unwrap();
    assert_eq!(normal.decode_complexity(), Some(DecodeComplexity::Normal));
    let normal = normal.try_resolve_operating_point(&image).unwrap();
    let unconstrained = config
        .try_resolve_operating_point_with(
            &EncodeParams::new().with_decode_complexity(DecodeComplexity::Unconstrained),
            &image,
        )
        .unwrap();
    assert!(normal.collapses_with(&unconstrained));
    assert!(unconstrained.is_exact());
    assert_eq!(
        unconstrained.requested_decode_complexity(),
        Some(DecodeComplexity::Unconstrained)
    );
    assert_eq!(
        unconstrained.effective_decode_complexity(),
        DecodeComplexity::Normal
    );
    assert_eq!(unconstrained.effective_decode_level(), None);
    assert_eq!(unconstrained.decode_cost(), tier.decode_cost());

    let fast = EncodeParams::new().with_decode_complexity(DecodeComplexity::Fast);
    assert!(matches!(
        config.check_params(&fast),
        Err(EncodeParamsError::DecodeComplexity(_))
    ));
    let snapped = config
        .try_resolve_operating_point_with(
            &fast.with_conflict_policy(ConflictPolicy::SnapToSupported),
            &image,
        )
        .unwrap();
    assert!(normal.collapses_with(&snapped));
    assert_eq!(
        snapped.requested_decode_complexity(),
        Some(DecodeComplexity::Fast)
    );
    assert!(matches!(
        snapped.adjustments(),
        [ResolutionAdjustment::Snapped {
            axis: ResolutionAxis::DecodeComplexity,
            ..
        }]
    ));
}

#[derive(Debug, PartialEq, Eq)]
struct Foreign;

impl CustomCodecParams for Foreign {
    fn format(&self) -> zencodec::ImageFormat {
        // Matching the format is insufficient. The native patch type must match.
        zencodec::ImageFormat::Gif
    }
    fn dyn_eq(&self, other: &dyn CustomCodecParams) -> bool {
        custom_params_eq(self, other)
    }
}

#[test]
fn foreign_alpha_and_streaming_policies() {
    let config = GifEncoderConfig::new();
    let image = ImageCharacteristics::new(24, 16, RGBA);
    let baseline = config.try_resolve_operating_point(&image).unwrap();
    let foreign = EncodeParams::new().with_custom(Foreign);
    for policy in [ConflictPolicy::Strict, ConflictPolicy::PreferCustom] {
        assert!(matches!(
            config.check_params(&foreign.clone().with_conflict_policy(policy)),
            Err(EncodeParamsError::Custom(
                CustomParamsError::ForeignType { .. }
            ))
        ));
    }
    for policy in [
        ConflictPolicy::PreferStandard,
        ConflictPolicy::SnapToSupported,
    ] {
        let params = foreign
            .clone()
            .with_conflict_policy(policy)
            .with_alpha_quality(90.0)
            .with_prefer_streaming(true);
        let point = config
            .try_resolve_operating_point_with(&params, &image)
            .unwrap();
        assert!(baseline.collapses_with(&point));
        assert!(!point.is_exact());
        assert!(matches!(
            point.adjustments(),
            [
                ResolutionAdjustment::IgnoredForeignCustom { .. },
                ResolutionAdjustment::IgnoredUnsupported {
                    axis: ResolutionAxis::AlphaQuality,
                    ..
                },
                ResolutionAdjustment::IgnoredUnsupported {
                    axis: ResolutionAxis::Streaming,
                    ..
                }
            ]
        ));
        assert!(point.resolved_custom_as::<GifCustomParams>().is_some());
        assert!(config.check_params(&point.apply_to_params(&params)).is_ok());
    }
    assert!(matches!(
        config.check_params(&EncodeParams::new().with_alpha_quality(90.0)),
        Err(EncodeParamsError::UnsupportedKnob {
            axis: ResolutionAxis::AlphaQuality,
            ..
        })
    ));
    for alpha in [f32::NAN, -1.0, 100.1, f32::INFINITY] {
        for policy in [ConflictPolicy::Strict, ConflictPolicy::SnapToSupported] {
            assert!(matches!(
                config.check_params(
                    &EncodeParams::new()
                        .with_alpha_quality(alpha)
                        .with_conflict_policy(policy)
                ),
                Err(EncodeParamsError::InvalidValue {
                    axis: ResolutionAxis::AlphaQuality,
                    ..
                })
            ));
        }
    }
    let streaming = config
        .try_resolve_operating_point_with(&EncodeParams::new().with_prefer_streaming(true), &image)
        .unwrap();
    assert!(baseline.collapses_with(&streaming));
    assert!(!streaming.is_exact());
}

#[test]
fn lossless_and_native_frame_differencing_conflict() {
    use zencodec::encode::Fidelity;

    let config = GifEncoderConfig::new();
    let image = ImageCharacteristics::new(24, 16, RGBA).with_frame_count(2);
    let params = EncodeParams::new()
        .with_fidelity(Fidelity::Lossless)
        .with_custom(GifCustomParams::new().with_lossy_tolerance(8));
    assert!(matches!(
        config.check_params(&params),
        Err(EncodeParamsError::Custom(CustomParamsError::Conflict {
            axis: ResolutionAxis::Fidelity,
            ..
        }))
    ));
    assert!(
        config
            .with_lossy_tolerance(8)
            .check_params(&EncodeParams::new().with_fidelity(Fidelity::Lossless))
            .is_err()
    );
    for policy in [
        ConflictPolicy::PreferStandard,
        ConflictPolicy::PreferCustom,
        ConflictPolicy::SnapToSupported,
    ] {
        let config = GifEncoderConfig::new();
        let params = params.clone().with_conflict_policy(policy);
        let point = config
            .try_resolve_operating_point_with(&params, &image)
            .unwrap();
        let custom_wins = policy == ConflictPolicy::PreferCustom;
        assert_eq!(point.requested_fidelity(), Some(Fidelity::Lossless));
        assert_eq!(
            point.effective_fidelity() == Some(Fidelity::Lossless),
            !custom_wins
        );
        assert_eq!(
            point
                .resolved_custom_as::<GifCustomParams>()
                .unwrap()
                .lossy_tolerance(),
            Some(if custom_wins { 8 } else { 0 })
        );
        assert!(matches!(
            (custom_wins, point.adjustments()),
            (
                true,
                [ResolutionAdjustment::StandardOverridden {
                    axis: ResolutionAxis::Fidelity,
                    ..
                }]
            ) | (
                false,
                [ResolutionAdjustment::CustomOverridden {
                    axis: ResolutionAxis::Fidelity,
                    field: "lossy_tolerance",
                    ..
                }]
            )
        ));
        let replay = config
            .try_resolve_operating_point_with(&point.apply_to_params(&params), &image)
            .unwrap();
        assert!(point.collapses_with(&replay));
    }
}

#[cfg(not(feature = "zenquant"))]
#[test]
fn build_without_zenquant_has_no_effort_axis() {
    let config = GifEncoderConfig::new();
    assert!(!config.supported_efforts().is_supported());
    assert_eq!(
        config.check_effort(Effort::BALANCED),
        Err(EffortError::Unsupported)
    );
    assert_eq!(
        config.check_effort(Effort::Fixed(f32::NAN)),
        Err(EffortError::InvalidValue)
    );
    let cap = EncodeParams::new().with_custom(GifCustomParams::new().with_max_colors(16));
    assert!(matches!(
        config.check_params(&cap),
        Err(EncodeParamsError::UnsupportedKnob {
            axis: ResolutionAxis::Custom,
            ..
        })
    ));
}

#[cfg(feature = "zenquant")]
mod zenquant {
    use super::*;
    use zencodec::encode::{
        AnimationFrameEncoder, DynEncoderConfig, EncodeJob, Encoder, Fidelity,
        ParamsRejectionStage, enumerate_dyn_operating_points_with, enumerate_operating_points_with,
        select_dyn_encode_params, select_encode_params,
    };
    use zencodec::estimate::ComputeEnvironment;
    use zencodec::{CodecSet, ImageFormat, UnsupportedOperation, find_cause};
    use zengif::{QuantizerBackend, Rgba};
    use zenpixels::{PixelView, formats};

    const W: u32 = 128;
    const H: u32 = 96;

    fn pixels(phase: u32) -> Vec<u8> {
        let mut seed = 29u32;
        (0..W * H)
            .flat_map(|i| {
                // Adjacent samples remain related, with enough unique colors to
                // require palette refinement even at the full GIF palette size.
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let (x, y) = ((i % W) as u8, (i / W) as u8);
                let n = (seed >> 27) as u8;
                let phase = if x > 16 && x < 32 { phase as u8 } else { 0 };
                [
                    (2 * x).wrapping_add(n).wrapping_add(phase),
                    (2 * y).wrapping_add(n),
                    x.wrapping_add(2 * y).wrapping_add(n),
                    255,
                ]
            })
            .collect()
    }

    fn view(bytes: &[u8]) -> PixelView<'_> {
        PixelView::new(bytes, W, H, W as usize * 4, &formats::RGBA8_SRGB).unwrap()
    }

    fn still(config: GifEncoderConfig, bytes: &[u8]) -> Vec<u8> {
        config
            .job()
            .encoder()
            .unwrap()
            .encode(view(bytes))
            .unwrap()
            .data()
            .to_vec()
    }

    #[test]
    fn effort_support_and_mode_validation() {
        let config = GifEncoderConfig::new();
        let support = config.supported_efforts();
        assert_eq!(support.native_range(), Some([1024, 131_072]));
        assert_eq!(support.max_fixed(), Some(1.0));
        assert!(support.supports_adaptive());
        assert!(!support.supports_work_budget());
        assert_eq!(
            support
                .steps()
                .iter()
                .map(|step| (step.effort(), step.native_effort(), step.is_archival()))
                .collect::<Vec<_>>(),
            [
                (Effort::FASTEST, Some(1024), false),
                (Effort::BALANCED, Some(66_048), false),
                (Effort::MAX_PRACTICAL, Some(131_072), false),
            ],
        );
        for effort in [
            Effort::work(1),
            Effort::work_per_megapixel(100),
            Effort::ARCHIVAL,
            Effort::CodecSpecific(1023),
            Effort::Adaptive(1.1),
        ] {
            assert_eq!(config.check_effort(effort), Err(EffortError::Unsupported));
        }
        for effort in [
            Effort::Fixed(f32::NAN),
            Effort::Adaptive(f32::INFINITY),
            Effort::Fixed(-0.01),
        ] {
            assert_eq!(config.check_effort(effort), Err(EffortError::InvalidValue));
        }
        let fixed = config.clone().try_with_effort(Effort::BALANCED).unwrap();
        assert_eq!(fixed.effort(), Some(Effort::BALANCED));
        assert_eq!(fixed.generic_effort(), Some(66_048));
        assert_eq!(
            config.clone().with_generic_effort(1).generic_effort(),
            Some(1024)
        );
        assert!(
            !config
                .clone()
                .with_quality(39.0)
                .supported_efforts()
                .is_supported()
        );
        assert!(
            !config
                .clone()
                .with_global_palette(vec![Rgba::BLACK])
                .supported_efforts()
                .is_supported()
        );
        #[cfg(feature = "quantette")]
        assert!(
            !config
                .clone()
                .with_quantizer(zengif::Quantizer::quantette())
                .supported_efforts()
                .is_supported()
        );

        let template = config.clone().with_quality(30.0);
        let params = EncodeParams::new()
            .with_fidelity(Fidelity::codec_quality(80.0))
            .with_effort(Effort::BALANCED);
        assert!(template.check_params(&params).is_ok());
        assert!(
            config
                .check_params(
                    &EncodeParams::new()
                        .with_fidelity(Fidelity::codec_quality(30.0))
                        .with_effort(Effort::BALANCED)
                )
                .is_err()
        );
        let err = fixed
            .with_quality(30.0)
            .job()
            .encoder()
            .unwrap()
            .encode(view(&pixels(0)))
            .unwrap_err();
        assert_eq!(
            find_cause::<UnsupportedOperation>(&err),
            Some(&UnsupportedOperation::Effort)
        );
    }

    #[test]
    fn overlapping_effort_policies_and_snap_replay() {
        let config = GifEncoderConfig::new();
        let image = ImageCharacteristics::new(W, H, RGBA);
        let params = EncodeParams::new()
            .with_effort(Effort::BALANCED)
            .with_custom(GifCustomParams::new().with_kmeans_sample_cap(1024));
        assert!(matches!(
            config.check_params(&params),
            Err(EncodeParamsError::Custom(CustomParamsError::Conflict {
                axis: ResolutionAxis::Effort,
                ..
            }))
        ));
        for policy in [
            ConflictPolicy::PreferStandard,
            ConflictPolicy::PreferCustom,
            ConflictPolicy::SnapToSupported,
        ] {
            let params = params.clone().with_conflict_policy(policy);
            let point = config
                .try_resolve_operating_point_with(&params, &image)
                .unwrap();
            let custom_wins = policy == ConflictPolicy::PreferCustom;
            let cap = if custom_wins { 1024 } else { 66_048 };
            assert_eq!(point.effective_native_effort(), Some(cap));
            assert_eq!(
                point
                    .resolved_custom_as::<GifCustomParams>()
                    .unwrap()
                    .kmeans_sample_cap(),
                Some(cap)
            );
            assert!(matches!(
                (custom_wins, point.adjustments()),
                (
                    true,
                    [ResolutionAdjustment::StandardOverridden {
                        axis: ResolutionAxis::Effort,
                        ..
                    }]
                ) | (
                    false,
                    [ResolutionAdjustment::CustomOverridden {
                        axis: ResolutionAxis::Effort,
                        field: "kmeans_sample_cap",
                        ..
                    }]
                )
            ));
            let replay = config
                .try_resolve_operating_point_with(&point.apply_to_params(&params), &image)
                .unwrap();
            assert!(point.collapses_with(&replay));
        }
        let archive = EncodeParams::new()
            .with_effort(Effort::ARCHIVAL)
            .with_conflict_policy(ConflictPolicy::SnapToSupported);
        let point = config
            .try_resolve_operating_point_with(&archive, &image)
            .unwrap();
        assert_eq!(point.requested_effort(), Some(Effort::ARCHIVAL));
        assert_eq!(point.effective_effort(), Some(Effort::MAX_PRACTICAL));
        assert!(matches!(
            point.adjustments(),
            [ResolutionAdjustment::Clamped {
                axis: ResolutionAxis::Effort,
                ..
            }]
        ));
        let dual = EncodeParams::new()
            .with_generic_effort(1024)
            .with_effort(Effort::BALANCED);
        assert!(config.check_params(&dual).is_err());
        let point = config
            .try_resolve_operating_point_with(
                &dual.with_conflict_policy(ConflictPolicy::PreferStandard),
                &image,
            )
            .unwrap();
        assert_eq!(point.effective_native_effort(), Some(66_048));
        assert!(matches!(
            point.adjustments(),
            [ResolutionAdjustment::StandardOverridden {
                axis: ResolutionAxis::Effort,
                ..
            }]
        ));
    }

    #[test]
    fn emitted_palette_and_decode_aliases_replay_identically() {
        let config = GifEncoderConfig::new().with_palette_error_threshold(None);
        let image = ImageCharacteristics::new(W, H, RGBA);
        let bytes = pixels(0);
        for shared in [false, true] {
            let custom = GifCustomParams::new()
                .with_quantizer(QuantizerBackend::Zenquant)
                .with_max_colors(16)
                .with_dithering(0.0)
                .with_shared_palette(shared)
                .with_transparency(false)
                .with_lossy_tolerance(0)
                .with_kmeans_sample_cap(1024);
            let params = EncodeParams::new()
                .with_custom(custom.clone())
                .with_decode_complexity(DecodeComplexity::Normal);
            assert!(CustomCodecParams::dyn_eq(&custom, &custom.clone()));
            let point = config
                .try_resolve_operating_point_with(&params, &image)
                .unwrap();
            assert!(point.is_exact());
            assert_eq!(point.resolved_custom_as::<GifCustomParams>(), Some(&custom));
            let expected = still(params.apply(config.clone()).unwrap(), &bytes);
            let replay = point.apply_to_params(&params);
            let dynamic: &dyn DynEncoderConfig = &config;
            let output = dynamic
                .dyn_job_with(&replay)
                .unwrap()
                .encode(view(&bytes))
                .unwrap();
            assert_eq!(output.data(), expected);
            let unconstrained = params
                .clone()
                .with_decode_complexity(DecodeComplexity::Unconstrained);
            assert_eq!(
                still(unconstrained.apply(config.clone()).unwrap(), &bytes),
                expected
            );

            let mut gif = gif::DecodeOptions::new()
                .read_info(expected.as_slice())
                .unwrap();
            // The writer emits a two-entry placeholder when only a local
            // palette is supplied. Shared mode puts the real table here.
            assert_eq!(
                gif.global_palette().unwrap().len(),
                if shared { 16 * 3 } else { 2 * 3 }
            );
            let frame = gif.read_next_frame().unwrap().unwrap();
            assert_eq!(
                frame.palette.as_ref().map(Vec::len),
                (!shared).then_some(16 * 3)
            );
            assert!(frame.buffer.iter().all(|&index| index < 16));
            assert!(!frame.interlaced);
        }
    }

    #[cfg(feature = "quantette")]
    #[test]
    fn policy_resolves_effort_against_a_quantizer_pin() {
        let config = GifEncoderConfig::new();
        let image = ImageCharacteristics::new(W, H, RGBA);
        let params = EncodeParams::new()
            .with_effort(Effort::BALANCED)
            .with_custom(GifCustomParams::new().with_quantizer(QuantizerBackend::Quantette));
        assert!(matches!(
            config.check_params(&params),
            Err(EncodeParamsError::Custom(CustomParamsError::Conflict {
                axis: ResolutionAxis::Effort,
                ..
            }))
        ));
        for policy in [
            ConflictPolicy::PreferStandard,
            ConflictPolicy::PreferCustom,
            ConflictPolicy::SnapToSupported,
        ] {
            let params = params.clone().with_conflict_policy(policy);
            let point = config
                .try_resolve_operating_point_with(&params, &image)
                .unwrap();
            let custom_wins = policy == ConflictPolicy::PreferCustom;
            assert_eq!(
                point.effective_native_effort(),
                (!custom_wins).then_some(66_048)
            );
            let backend = point
                .resolved_custom_as::<GifCustomParams>()
                .unwrap()
                .quantizer();
            assert_eq!(
                backend,
                Some(if custom_wins {
                    QuantizerBackend::Quantette
                } else {
                    QuantizerBackend::Zenquant
                })
            );
            let replay = config
                .try_resolve_operating_point_with(&point.apply_to_params(&params), &image)
                .unwrap();
            assert!(point.collapses_with(&replay));
        }
    }

    #[test]
    fn stage_fingerprints_and_erased_selection_match() {
        let config = GifEncoderConfig::new();
        let image = ImageCharacteristics::new(W, H, RGBA);
        let compute = ComputeEnvironment::default();
        let base = EncodeParams::new();
        let resolve = |params: &EncodeParams| {
            config
                .try_resolve_operating_point_with(params, &image)
                .unwrap()
        };
        let default = resolve(&base);
        assert!(default.is_exact());
        assert_eq!(default.relative_file_size(), Some(1.0));
        let fixed = resolve(&EncodeParams::new().with_effort(Effort::MAX_PRACTICAL));
        let sampled = resolve(&EncodeParams::new().with_effort(Effort::CodecSpecific(131_072)));
        assert!(default.collapses_with(&fixed));
        assert!(fixed.collapses_with(&sampled));
        let a = resolve(&EncodeParams::new().with_fidelity(Fidelity::codec_quality(82.0)));
        let b = resolve(&EncodeParams::new().with_fidelity(Fidelity::codec_quality(92.0)));
        assert!(default.collapses_with(&a));
        assert!(a.collapses_with(&b));
        for custom in [
            GifCustomParams::new().with_max_colors(16),
            GifCustomParams::new().with_dithering(0.0),
            GifCustomParams::new().with_shared_palette(false),
            GifCustomParams::new().with_transparency(false),
            GifCustomParams::new().with_kmeans_sample_cap(1024),
        ] {
            assert!(!default.collapses_with(&resolve(&EncodeParams::new().with_custom(custom))));
        }
        for other in [
            config.clone().with_repeat(zengif::Repeat::Infinite),
            config
                .clone()
                .with_global_palette(vec![Rgba::BLACK, Rgba::WHITE]),
            config.clone().with_max_buffer_frames(1),
            config.clone().with_max_buffer_bytes(1),
            config.clone().with_palette_error_threshold(None),
        ] {
            assert!(!default.collapses_with(&other.try_resolve_operating_point(&image).unwrap()));
        }

        let concrete =
            enumerate_operating_points_with(&config, &base, &image, &compute, None, None).unwrap();
        let erased =
            enumerate_dyn_operating_points_with(&config, &base, &image, &compute, None, None)
                .unwrap();
        assert_eq!(concrete.len(), 3);
        assert_eq!(concrete.len(), erased.len());
        for (c, d) in concrete.iter().zip(&erased) {
            assert_eq!(c.operating_point(), d.operating_point());
            assert_eq!(c.collapsed_pairs(), d.collapsed_pairs());
            assert_eq!(c.decode_complexity(), DecodeComplexity::Normal);
        }
        let preferences = [
            EncodeParams::new().with_effort(Effort::work(50)),
            EncodeParams::new().with_decode_complexity(DecodeComplexity::Fastest),
            EncodeParams::new()
                .with_effort(Effort::BALANCED)
                .with_custom(GifCustomParams::new().with_max_colors(16)),
        ];
        let c = select_encode_params(&config, &preferences, &image, &compute, None, None).unwrap();
        let d =
            select_dyn_encode_params(&config, &preferences, &image, &compute, None, None).unwrap();
        assert_eq!((c.index(), d.index()), (2, 2));
        assert_eq!(c.operating_point(), d.operating_point());
        assert_eq!(c.prior_rejections().len(), 2);
        assert_eq!(c.prior_rejections().len(), d.prior_rejections().len());
        for (i, (a, b)) in c
            .prior_rejections()
            .iter()
            .zip(d.prior_rejections())
            .enumerate()
        {
            assert_eq!((a.index, b.index), (i, i));
            assert_eq!(a.stage, ParamsRejectionStage::Apply);
            assert_eq!(a.stage, b.stage);
            assert_eq!(a.reason.to_string(), b.reason.to_string());
        }
        let bytes = pixels(0);
        let wanted = still(c.into_config(), &bytes);
        let codecs = CodecSet::new().with_encoder(config.clone());
        let replay = d.operating_point().apply_to_params(&preferences[2]);
        let via_set = codecs
            .encode_with_params(ImageFormat::Gif, &replay, view(&bytes))
            .unwrap();
        let via_job = codecs
            .encode_job_from(&config, Some(&replay))
            .unwrap()
            .encode(view(&bytes))
            .unwrap();
        let via_selection = d
            .into_job(&config, &preferences[2])
            .unwrap()
            .encode(view(&bytes))
            .unwrap();
        assert_eq!(via_set.data(), wanted);
        assert_eq!(via_job.data(), wanted);
        assert_eq!(via_selection.data(), wanted);
    }

    #[test]
    fn adaptive_sample_cap_controls_still_and_animation_training() {
        let config = GifEncoderConfig::new();
        let adaptive = Effort::adaptive(0.01);
        let config_at = |effort| config.clone().try_with_effort(effort).unwrap();
        let still_image = ImageCharacteristics::new(W, H, RGBA);
        let frames = [pixels(0), pixels(13), pixels(26)];
        for shared in [false, true] {
            let adaptive_config = config_at(adaptive).with_shared_palette(shared);
            let point = adaptive_config
                .try_resolve_operating_point(&still_image)
                .unwrap();
            assert_eq!(point.requested_effort(), Some(adaptive));
            assert!(!point.is_exact());
            let cap = point.effective_native_effort().unwrap();
            let actual = still(adaptive_config, &frames[0]);
            let equivalent = config_at(Effort::CodecSpecific(cap)).with_shared_palette(shared);
            assert_eq!(actual, still(equivalent, &frames[0]));
            assert_ne!(
                actual,
                still(
                    config_at(Effort::FASTEST).with_shared_palette(shared),
                    &frames[0]
                )
            );
        }

        let image = still_image.with_frame_count(frames.len() as u32);
        let point = config_at(adaptive)
            .try_resolve_operating_point(&image)
            .unwrap();
        let cap = point.effective_native_effort().unwrap();
        assert_ne!(
            cap,
            config_at(adaptive)
                .try_resolve_operating_point(&image.clone().with_frame_count(1))
                .unwrap()
                .effective_native_effort()
                .unwrap()
        );
        let start = |config: GifEncoderConfig| config.job().animation_frame_encoder().unwrap();
        let encode = |config| {
            let mut anim = start(config);
            anim.begin(W, H, RGBA, Some(frames.len() as u32)).unwrap();
            for bytes in &frames {
                anim.push_frame_exact(
                    view(bytes),
                    zencodec::animation::FrameDuration::from_millis(40),
                    None,
                )
                .unwrap();
            }
            anim.finish(None).unwrap().data().to_vec()
        };
        let actual = encode(config_at(adaptive));
        assert_eq!(actual, encode(config_at(Effort::CodecSpecific(cap))));
        assert_ne!(actual, encode(config_at(Effort::FASTEST)));

        let mut anim = start(config_at(adaptive));
        let err = anim.begin(W, H, RGBA, None).unwrap_err();
        assert_eq!(
            find_cause::<UnsupportedOperation>(&err),
            Some(&UnsupportedOperation::Effort)
        );
        let err = anim
            .push_frame_exact(
                view(&frames[0]),
                zencodec::animation::FrameDuration::from_millis(40),
                None,
            )
            .unwrap_err();
        assert_eq!(
            find_cause::<UnsupportedOperation>(&err),
            Some(&UnsupportedOperation::Effort)
        );
        assert!(anim.pending_output().is_empty());
        // Rejected startup leaves the animation reusable with a declared count.
        assert!(anim.begin(W, H, RGBA, Some(3)).is_ok());
    }

    #[test]
    fn transparency_optimization_changes_frame_rectangles() {
        let config = GifEncoderConfig::new();
        let frames: Vec<Vec<u8>> = [0, 2]
            .into_iter()
            .map(|left| {
                (0..W * H)
                    .flat_map(|i| {
                        let (x, y) = (i % W, i / W);
                        if (left..left + 4).contains(&x) && y < 4 {
                            [200, 0, 0, 255]
                        } else {
                            [0, 0, 200, 255]
                        }
                    })
                    .collect()
            })
            .collect();
        let mut results = Vec::new();
        for enabled in [false, true] {
            let params = EncodeParams::new().with_custom(
                GifCustomParams::new()
                    .with_max_colors(4)
                    .with_dithering(0.0)
                    .with_shared_palette(true)
                    .with_transparency(enabled),
            );
            let image = ImageCharacteristics::new(W, H, RGBA).with_frame_count(2);
            let point = config
                .try_resolve_operating_point_with(&params, &image)
                .unwrap();
            let mut anim = config
                .clone()
                .try_with_params(&point.apply_to_params(&params))
                .unwrap()
                .job()
                .animation_frame_encoder()
                .unwrap();
            anim.begin(W, H, RGBA, Some(2)).unwrap();
            for bytes in &frames {
                anim.push_frame_exact(
                    view(bytes),
                    zencodec::animation::FrameDuration::from_millis(40),
                    None,
                )
                .unwrap();
            }
            let output = anim.finish(None).unwrap();
            let mut gif = gif::DecodeOptions::new().read_info(output.data()).unwrap();
            assert!(gif.global_palette().unwrap().len() <= 4 * 3);
            gif.read_next_frame().unwrap().unwrap();
            let second = gif.read_next_frame().unwrap().unwrap();
            assert_eq!(
                (second.width, second.height),
                if enabled {
                    (6, 4)
                } else {
                    (W as u16, H as u16)
                }
            );
            let (_, decoded, _) = zengif::decode_gif(
                output.data(),
                zengif::Limits::default(),
                &zengif::Unstoppable,
            )
            .unwrap();
            for (frame, source) in decoded.iter().zip(&frames) {
                assert_eq!(
                    bytemuck::cast_slice::<_, u8>(&frame.pixels),
                    source.as_slice()
                );
            }
            results.push(point);
        }
        assert!(!results[0].collapses_with(&results[1]));
    }
}
