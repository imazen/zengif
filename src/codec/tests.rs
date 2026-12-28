//! Unit tests for zencodec trait implementations.

use alloc::borrow::Cow;
use alloc::sync::Arc;
use alloc::vec::Vec;
use zencodec::animation::FrameDuration;
use zencodec::decode::{AnimationFrame, DecodeJob as _, DecoderConfig as _};
use zencodec::encode::EncoderConfig as _;
#[cfg(any(
    feature = "zenquant",
    feature = "__quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
use zencodec::encode::{EncodeJob as _, Encoder as _};
use zencodec::{ImageFormat, Metadata, ResourceLimits};
#[cfg(any(
    feature = "zenquant",
    feature = "__quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
use zenpixels::PixelView;
use zenpixels::{ColorSpace, PixelBuf, PixelFormat};

use super::decode::{GifOutput, GifPreferences, convert_decoded_format};
use super::{GIF_ENCODE_CAPS, GifDecoderConfig, limits_from_resource, merge_resource_limits};
use crate::{GifEncoderConfig, Limits, gif};

#[test]
fn negotiate_padded_pixels_preserves_samples_and_origin_token() {
    use zenpixels::ColorOrigin;

    let profile: Arc<[u8]> = Arc::from([1, 2, 3]);
    for preferred in [GifOutput::Rgba, GifOutput::Rgb, GifOutput::Bgra] {
        let mut data = vec![0xEEu8; 40];
        data[3..11].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        data[19..27].copy_from_slice(&[9, 10, 11, 12, 13, 14, 15, 16]);
        let input = PixelBuf::from_external_mut_with_byte_offset(
            data,
            3,
            2,
            2,
            16,
            PixelFormat::RGBA8_SRGB,
        )
        .unwrap()
        .with_origin(ColorOrigin::from_icc(profile.clone()));
        let before = input.as_view().row(0).as_ptr();
        let target = GifPreferences::new(&[preferred.format()]).select(|| {
            let view = input.as_view();
            (0..view.height()).all(|y| {
                view.row(y)
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| pixel[3] == 255)
            })
        });
        let output = convert_decoded_format(input, target);
        assert!(Arc::ptr_eq(
            output.origin().icc().as_ref().unwrap(),
            &profile
        ));
        let rows = output.as_view();
        if preferred == GifOutput::Bgra {
            assert_eq!(output.format(), &PixelFormat::BGRA8_SRGB);
            assert_eq!(rows.row(0), &[3, 2, 1, 4, 7, 6, 5, 8]);
            assert_eq!(rows.row(1), &[11, 10, 9, 12, 15, 14, 13, 16]);
        } else {
            assert_eq!(output.format(), &PixelFormat::RGBA8_SRGB);
            assert_eq!(rows.row(0).as_ptr(), before);
            assert_eq!(rows.row(0), &[1, 2, 3, 4, 5, 6, 7, 8]);
            assert_eq!(rows.row(1), &[9, 10, 11, 12, 13, 14, 15, 16]);
            assert_eq!(output.as_strided().unwrap().1, 16);
        }
    }
}

#[test]
fn retained_icc_is_rejected_for_still_and_animation_jobs() {
    use zencodec::encode::EncodeJob as _;
    let config = GifEncoderConfig::new;
    let metadata = Metadata::none().with_icc(alloc::vec![0; 256]);
    let policy = zencodec::MetadataPolicy::PreserveExact;
    assert!(
        config()
            .job()
            .with_unfiltered_metadata(zenmeta::metadata::filter(&metadata, &policy))
            .encoder()
            .is_err()
    );
    assert!(
        config()
            .job()
            .with_unfiltered_metadata(zenmeta::metadata::filter(&metadata, &policy))
            .animation_frame_encoder()
            .is_err()
    );
    assert!(
        config()
            .job()
            .with_unfiltered_metadata(zenmeta::metadata::filter(&Metadata::none(), &policy))
            .encoder()
            .is_ok()
    );
    assert!(
        config()
            .job()
            .with_unfiltered_metadata(zenmeta::metadata::filter(&Metadata::none(), &policy))
            .animation_frame_encoder()
            .is_ok()
    );
}

#[test]
fn explicit_srgb_cicp_is_admitted_but_other_cicp_is_rejected() {
    use zencodec::encode::EncodeJob as _;
    let policy = zencodec::MetadataPolicy::PreserveExact;
    let mut wide_gamut = zencodec::Cicp::SRGB;
    wide_gamut.color_primaries = 9;
    for (cicp, accepted) in [(zencodec::Cicp::SRGB, true), (wide_gamut, false)] {
        let mut metadata = Metadata::none();
        metadata.cicp = Some(cicp);
        assert_eq!(
            GifEncoderConfig::new()
                .job()
                .with_unfiltered_metadata(zenmeta::metadata::filter(&metadata, &policy))
                .encoder()
                .is_ok(),
            accepted
        );
        assert_eq!(
            GifEncoderConfig::new()
                .job()
                .with_unfiltered_metadata(zenmeta::metadata::filter(&metadata, &policy))
                .animation_frame_encoder()
                .is_ok(),
            accepted
        );
    }
}

#[test]
fn swizzle_preserves_valid_srgb_icc_through_borrow_and_copy() {
    use zenpixels::ColorOrigin;

    let profile: Arc<[u8]> = moxcms::ColorProfile::new_srgb().encode().unwrap().into();
    assert_eq!(
        moxcms::ColorProfile::new_from_slice(&profile)
            .unwrap()
            .color_space,
        moxcms::DataColorSpace::Rgb,
    );
    let input = PixelBuf::from_bytes(vec![11, 22, 33, 255], 1, 1, PixelFormat::RGBA8_SRGB)
        .unwrap()
        .with_origin(ColorOrigin::from_icc(profile.clone()));
    let output = convert_decoded_format(input, GifOutput::Bgra);
    let view = output.as_view();
    assert_eq!(view.format(), &PixelFormat::BGRA8_SRGB);
    assert_eq!(view.row(0), &[33, 22, 11, 255]);
    assert!(Arc::ptr_eq(
        view.origin().unwrap().icc().as_ref().unwrap(),
        &profile
    ));
    let frame = AnimationFrame::with_duration(view, FrameDuration::from_millis(20), 0);
    let owned = frame.try_to_owned_frame().unwrap().into_buffer();
    assert_eq!(owned.origin(), output.origin());
    assert_eq!(owned.as_view().row(0), &[33, 22, 11, 255]);
}

#[test]
fn color_planner_refuses_linear_output_without_a_gif_carrier() {
    use zencodec::color::{ColorEmitError, IccDisposition};
    use zencodec::{Cicp, ColorEmitPolicy, SourceColor};

    assert!(!GIF_ENCODE_CAPS.icc());
    assert!(!GIF_ENCODE_CAPS.cicp());
    let source = SourceColor::default()
        .with_cicp(Cicp::new(1, 8, 0, true))
        .with_color_authority(zencodec::decode::ColorAuthority::Cicp);
    assert_eq!(
        zencodec::color::resolve_color_emit(
            &source,
            &ColorSpace::LINEAR_SRGB,
            &GIF_ENCODE_CAPS,
            ColorEmitPolicy::Balanced,
        ),
        Err(ColorEmitError::Unrepresentable),
    );
    let plan = zencodec::color::resolve_color_emit(
        &source,
        &ColorSpace::SRGB,
        &GIF_ENCODE_CAPS,
        ColorEmitPolicy::Balanced,
    )
    .unwrap();
    assert_eq!(plan.icc, IccDisposition::Drop);
    assert_eq!(plan.cicp, None);
}

const MINIMAL_GIF: &[u8] = &[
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
];

#[test]
fn decode_minimal() {
    let dec = GifDecoderConfig::new();
    let output = dec.decode(MINIMAL_GIF).unwrap();
    assert_eq!(output.width(), 1);
    assert_eq!(output.height(), 1);
    assert_eq!(output.format(), ImageFormat::Gif);
}

#[test]
fn envelope_category_survives_dyn_erasure() {
    use zencodec::decode::DynDecoderConfig;
    use zencodec::errors::ImageError;
    use zencodec::{CodecError, CodecErrorExt, ErrorCategory};

    let cfg = GifDecoderConfig::new();
    let dyn_cfg: &dyn DynDecoderConfig = &cfg;
    let erased = dyn_cfg
        .dyn_job()
        .probe(b"not a GIF file!!!")
        .expect_err("malformed magic must fail");
    assert_eq!(
        erased.error_category(),
        Some(ErrorCategory::Image(ImageError::Malformed))
    );
    assert_eq!(
        erased.codec_error().and_then(CodecError::codec),
        Some("zengif")
    );
}

#[test]
fn envelope_cancelled_category_survives_dyn_erasure() {
    use zencodec::decode::DynDecoderConfig;
    use zencodec::how_far::StopOnly;
    use zencodec::{CodecError, CodecErrorExt, ErrorCategory, SharedPulse};

    let cfg = GifDecoderConfig::new();
    let dyn_cfg: &dyn DynDecoderConfig = &cfg;
    let mut job = dyn_cfg.dyn_job();

    let stopper = almost_enough::Stopper::new();
    stopper.cancel();
    job.set_pulse(SharedPulse::new(StopOnly::new(stopper)));

    let erased = job
        .probe(MINIMAL_GIF)
        .expect_err("pre-cancelled stop token must fail probe");
    assert_eq!(
        erased.error_category(),
        Some(ErrorCategory::Stopped(enough::StopReason::Cancelled))
    );
    assert_eq!(
        erased.codec_error().and_then(CodecError::codec),
        Some("zengif")
    );
}

#[test]
fn fidelity_targets_roundtrip() {
    use zencodec::encode::Fidelity;

    let ll = GifEncoderConfig::new().with_fidelity(Fidelity::Lossless);
    assert_eq!(ll.resolved_target_fidelity(), Some(Fidelity::Lossless));
    assert_eq!(ll.is_lossless_inner(), Some(true));

    let cq = GifEncoderConfig::new().with_fidelity(Fidelity::codec_quality(70.0));
    assert_eq!(
        cq.resolved_target_fidelity(),
        Some(Fidelity::codec_quality(70.0))
    );
    assert_eq!(cq.is_lossless_inner(), Some(false));

    let s2 = GifEncoderConfig::new().with_fidelity(Fidelity::ssim2(90.0));
    assert_eq!(
        s2.resolved_target_fidelity(),
        Some(Fidelity::codec_quality(90.0))
    );
    let bt = GifEncoderConfig::new().with_fidelity(Fidelity::butteraugli(2.0));
    assert_eq!(
        bt.resolved_target_fidelity(),
        Some(Fidelity::codec_quality(76.0))
    );
}

#[test]
fn probe_header_minimal() {
    let dec = GifDecoderConfig::new();
    let info = dec.probe_header(MINIMAL_GIF).unwrap();
    assert_eq!(info.width, 1);
    assert_eq!(info.height, 1);
    assert_eq!(info.format, ImageFormat::Gif);
    assert_eq!(info.frame_count(), Some(1));
}

#[test]
fn probe_full_minimal() {
    let dec = GifDecoderConfig::new();
    let info = dec.probe_full(MINIMAL_GIF).unwrap();
    assert_eq!(info.width, 1);
    assert_eq!(info.height, 1);
    assert_eq!(info.format, ImageFormat::Gif);
    assert!(!info.is_animation());
    assert_eq!(info.frame_count(), Some(1));
}

#[test]
fn output_info_minimal() {
    let dec = GifDecoderConfig::new();
    let info = dec.job().output_info(MINIMAL_GIF).unwrap();
    assert_eq!(info.width, 1);
    assert_eq!(info.height, 1);
}

#[cfg(any(
    feature = "zenquant",
    feature = "__quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
#[test]
fn roundtrip_via_pixel_buffer() {
    let mut rgba_bytes = Vec::with_capacity(16 * 16 * 4);
    for _ in 0..16 * 16 {
        rgba_bytes.extend_from_slice(&[255, 0, 0, 255]);
    }
    let buf = PixelBuf::from_bytes(rgba_bytes, 16, 16, PixelFormat::RGBA8_SRGB).unwrap();
    let pixels = buf.as_view();

    let config = GifEncoderConfig::new();
    let encoder = config.job().encoder().unwrap();
    let output = encoder.encode(pixels).unwrap();
    assert!(!output.is_empty());
    assert_eq!(output.format(), ImageFormat::Gif);

    let dec = GifDecoderConfig::new();
    let decoded = dec.decode(output.data()).unwrap();
    assert_eq!(decoded.width(), 16);
    assert_eq!(decoded.height(), 16);
}

#[test]
fn four_layer_decode_flow() {
    use zencodec::decode::Decode as _;
    let config = GifDecoderConfig::new();
    let decoded = config
        .job()
        .decoder(Cow::Borrowed(MINIMAL_GIF), &[])
        .unwrap()
        .decode()
        .unwrap();
    assert_eq!(decoded.width(), 1);
    assert_eq!(decoded.height(), 1);
}

#[cfg(any(
    feature = "zenquant",
    feature = "__quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
#[test]
fn encoder_trait_rgba8() {
    let mut rgba_bytes = Vec::with_capacity(16 * 16 * 4);
    for i in 0u32..16 * 16 {
        rgba_bytes.extend_from_slice(&[(i % 256) as u8, 128, 64, 255]);
    }
    let buf = PixelBuf::from_bytes(rgba_bytes, 16, 16, PixelFormat::RGBA8_SRGB).unwrap();
    let output = GifEncoderConfig::new()
        .job()
        .encoder()
        .unwrap()
        .encode(buf.as_view())
        .unwrap();
    assert!(!output.is_empty());
    assert_eq!(output.format(), ImageFormat::Gif);
}

#[cfg(any(
    feature = "zenquant",
    feature = "__quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
#[test]
fn encoder_trait_rgb8() {
    let mut rgb_bytes = Vec::with_capacity(16 * 16 * 3);
    for i in 0u32..16 * 16 {
        rgb_bytes.extend_from_slice(&[(i % 256) as u8, 128, 64]);
    }
    let buf = PixelBuf::from_bytes(rgb_bytes, 16, 16, PixelFormat::RGB8_SRGB).unwrap();
    let output = GifEncoderConfig::new()
        .job()
        .encoder()
        .unwrap()
        .encode(buf.as_view())
        .unwrap();
    assert!(!output.is_empty());
    assert_eq!(output.format(), ImageFormat::Gif);
}

#[cfg(any(
    feature = "zenquant",
    feature = "__quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
#[test]
fn encoder_trait_gray8() {
    let gray_bytes: Vec<u8> = (0..16 * 16).map(|i| (i % 256) as u8).collect();
    let buf = PixelBuf::from_bytes(gray_bytes, 16, 16, PixelFormat::GRAY8_SRGB).unwrap();
    let output = GifEncoderConfig::new()
        .job()
        .encoder()
        .unwrap()
        .encode(buf.as_view())
        .unwrap();
    assert!(!output.is_empty());
    assert_eq!(output.format(), ImageFormat::Gif);
}

#[cfg(any(
    feature = "zenquant",
    feature = "__quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
#[test]
fn encoder_trait_rgb_f32() {
    let mut f32_bytes = Vec::with_capacity(16 * 16 * 12);
    for i in 0u32..16 * 16 {
        let r = (i % 256) as f32 / 255.0;
        f32_bytes.extend_from_slice(&r.to_ne_bytes());
        f32_bytes.extend_from_slice(&0.5f32.to_ne_bytes());
        f32_bytes.extend_from_slice(&0.25f32.to_ne_bytes());
    }
    let buf = PixelBuf::from_bytes(f32_bytes, 16, 16, PixelFormat::RGBF32_LINEAR).unwrap();
    let output = GifEncoderConfig::new()
        .job()
        .encoder()
        .unwrap()
        .encode(buf.as_view())
        .unwrap();
    assert!(!output.is_empty());
    assert_eq!(output.format(), ImageFormat::Gif);
}

#[cfg(any(
    feature = "zenquant",
    feature = "__quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
#[test]
fn encoder_trait_rgba_f32() {
    let mut f32_bytes = Vec::with_capacity(16 * 16 * 16);
    for i in 0u32..16 * 16 {
        let r = (i % 256) as f32 / 255.0;
        f32_bytes.extend_from_slice(&r.to_ne_bytes());
        f32_bytes.extend_from_slice(&0.5f32.to_ne_bytes());
        f32_bytes.extend_from_slice(&0.25f32.to_ne_bytes());
        f32_bytes.extend_from_slice(&1.0f32.to_ne_bytes());
    }
    let buf = PixelBuf::from_bytes(f32_bytes, 16, 16, PixelFormat::RGBAF32_LINEAR).unwrap();
    let output = GifEncoderConfig::new()
        .job()
        .encoder()
        .unwrap()
        .encode(buf.as_view())
        .unwrap();
    assert!(!output.is_empty());
    assert_eq!(output.format(), ImageFormat::Gif);
}

#[cfg(any(
    feature = "zenquant",
    feature = "__quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
#[test]
fn encoder_trait_gray_f32() {
    let mut f32_bytes = Vec::with_capacity(16 * 16 * 4);
    for i in 0u32..16 * 16 {
        let v = (i % 256) as f32 / 255.0;
        f32_bytes.extend_from_slice(&v.to_ne_bytes());
    }
    let buf = PixelBuf::from_bytes(f32_bytes, 16, 16, PixelFormat::GRAYF32_LINEAR).unwrap();
    let output = GifEncoderConfig::new()
        .job()
        .encoder()
        .unwrap()
        .encode(buf.as_view())
        .unwrap();
    assert!(!output.is_empty());
    assert_eq!(output.format(), ImageFormat::Gif);
}

#[cfg(any(
    feature = "zenquant",
    feature = "__quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
#[test]
fn encoder_trait_dyn_encoder() {
    let mut rgba_bytes = Vec::with_capacity(32 * 32 * 4);
    for _ in 0..32 * 32 {
        rgba_bytes.extend_from_slice(&[100, 150, 200, 255]);
    }
    let buf = PixelBuf::from_bytes(rgba_bytes, 32, 32, PixelFormat::RGBA8_SRGB).unwrap();
    let dyn_enc = GifEncoderConfig::new().job().dyn_encoder().unwrap();
    let output = dyn_enc.encode(buf.as_view()).unwrap();
    assert!(!output.is_empty());
    assert_eq!(output.format(), ImageFormat::Gif);
}

#[test]
fn supported_pixel_formats_includes_rgbx_and_bgrx() {
    let formats = GifEncoderConfig::supported_pixel_formats();
    assert!(formats.contains(&PixelFormat::RGBX8_SRGB));
    assert!(formats.contains(&PixelFormat::BGRX8_SRGB));
}

#[cfg(any(
    feature = "zenquant",
    feature = "__quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
#[test]
fn encode_rgbx8_roundtrip() {
    let (w, h) = (16u32, 16u32);
    let mut buf = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..(w * h) {
        buf.extend_from_slice(&[255, 128, 0, 0x13]);
    }
    let pbuf = PixelBuf::from_bytes(buf, w, h, PixelFormat::RGBX8_SRGB).unwrap();
    let output = GifEncoderConfig::new()
        .job()
        .encoder()
        .unwrap()
        .encode(pbuf.as_view())
        .unwrap();
    assert!(!output.is_empty());
    assert_eq!(output.format(), ImageFormat::Gif);

    let decoded = GifDecoderConfig::new().decode(output.data()).unwrap();
    let out_buf = decoded.into_buffer();
    assert_eq!(out_buf.format(), &PixelFormat::RGBA8_SRGB);
    let px = out_buf.as_view();
    assert_eq!(&px.row(0)[0..4], &[255, 128, 0, 255]);
}

#[cfg(any(
    feature = "zenquant",
    feature = "__quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
#[test]
fn encode_bgrx8_roundtrip() {
    let (w, h) = (16u32, 16u32);
    let mut buf = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..(w * h) {
        buf.extend_from_slice(&[0, 128, 255, 0x42]);
    }
    let pbuf = PixelBuf::from_bytes(buf, w, h, PixelFormat::BGRX8_SRGB).unwrap();
    let output = GifEncoderConfig::new()
        .job()
        .encoder()
        .unwrap()
        .encode(pbuf.as_view())
        .unwrap();
    assert!(!output.is_empty());
    assert_eq!(output.format(), ImageFormat::Gif);

    let decoded = GifDecoderConfig::new().decode(output.data()).unwrap();
    let out_buf = decoded.into_buffer();
    assert_eq!(out_buf.format(), &PixelFormat::RGBA8_SRGB);
    let px = out_buf.as_view();
    assert_eq!(&px.row(0)[0..4], &[255, 128, 0, 255]);
}

#[cfg(any(
    feature = "zenquant",
    feature = "__quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
#[test]
fn encode_rgbx8_and_rgb8_produce_similar_sizes() {
    let (w, h) = (16u32, 16u32);
    let mut rgbx = Vec::with_capacity((w * h * 4) as usize);
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    for i in 0..(w * h) {
        let r = (i & 0xff) as u8;
        let g = ((i >> 1) & 0xff) as u8;
        let b = ((i >> 2) & 0xff) as u8;
        rgbx.extend_from_slice(&[r, g, b, 0x55]);
        rgb.extend_from_slice(&[r, g, b]);
    }

    let rgbx_buf = PixelBuf::from_bytes(rgbx, w, h, PixelFormat::RGBX8_SRGB).unwrap();
    let rgb_buf = PixelBuf::from_bytes(rgb, w, h, PixelFormat::RGB8_SRGB).unwrap();

    let rgbx_out = GifEncoderConfig::new()
        .job()
        .encoder()
        .unwrap()
        .encode(rgbx_buf.as_view())
        .unwrap();
    let rgb_out = GifEncoderConfig::new()
        .job()
        .encoder()
        .unwrap()
        .encode(rgb_buf.as_view())
        .unwrap();

    let rgbx_len = rgbx_out.data().len();
    let rgb_len = rgb_out.data().len();
    let diff = (rgbx_len as i64 - rgb_len as i64).abs();
    let tol = (rgb_len.max(rgbx_len) as i64 * 5 + 99) / 100;
    assert!(diff <= tol);
}

#[cfg(any(
    feature = "zenquant",
    feature = "__quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
#[test]
fn animation_frame_encoder_roundtrip() {
    use zencodec::decode::AnimationFrameDecoder as _;
    use zencodec::encode::AnimationFrameEncoder as _;

    let mut frame1_bytes = Vec::with_capacity(8 * 8 * 4);
    for _ in 0..8 * 8 {
        frame1_bytes.extend_from_slice(&[255, 0, 0, 255]);
    }
    let buf1 = PixelBuf::from_bytes(frame1_bytes, 8, 8, PixelFormat::RGBA8_SRGB).unwrap();

    let mut frame2_bytes = Vec::with_capacity(8 * 8 * 4);
    for _ in 0..8 * 8 {
        frame2_bytes.extend_from_slice(&[0, 0, 255, 255]);
    }
    let buf2 = PixelBuf::from_bytes(frame2_bytes, 8, 8, PixelFormat::RGBA8_SRGB).unwrap();

    let mut enc = GifEncoderConfig::new()
        .job()
        .with_loop_count(Some(0))
        .animation_frame_encoder()
        .unwrap();

    enc.push_frame(buf1.as_view(), FrameDuration::from_millis(100), None)
        .unwrap();
    enc.push_frame(buf2.as_view(), FrameDuration::from_millis(100), None)
        .unwrap();
    let output = enc.finish(None).unwrap();
    assert!(!output.is_empty());

    let mut frame_dec = GifDecoderConfig::new()
        .job()
        .animation_frame_decoder(Cow::Borrowed(output.data()), &[])
        .unwrap();
    let mut count = 0;
    while frame_dec.render_next_frame(None).unwrap().is_some() {
        count += 1;
    }
    assert_eq!(count, 2);
}

#[test]
fn encoding_clone_send_sync() {
    fn assert_traits<T: Clone + Send + Sync>() {}
    assert_traits::<GifEncoderConfig>();
}

#[test]
fn decoding_clone_send_sync() {
    fn assert_traits<T: Clone + Send + Sync>() {}
    assert_traits::<GifDecoderConfig>();
}

#[test]
fn animation_lends_native_canvas_and_retains_owned_frames() {
    use zencodec::decode::AnimationFrameDecoder as _;

    let (red, blue, green, clear) = (
        [11, 22, 33, 255],
        [44, 55, 66, 255],
        [77, 88, 99, 255],
        [0, 0, 0, 0],
    );
    let mut bytes = Vec::new();
    {
        let palette = [0, 0, 0, 11, 22, 33, 44, 55, 66, 77, 88, 99];
        let mut enc = gif::Encoder::new(&mut bytes, 2, 1, &palette).unwrap();
        for (left, color, delay, dispose) in [
            (0, 1, 0, gif::DisposalMethod::Keep),
            (1, 2, u16::MAX, gif::DisposalMethod::Previous),
            (0, 3, 7, gif::DisposalMethod::Background),
            (1, 2, 11, gif::DisposalMethod::Keep),
        ] {
            enc.write_frame(&gif::Frame {
                left,
                width: 1,
                height: 1,
                delay,
                dispose,
                transparent: Some(0),
                buffer: Cow::Owned(vec![color]),
                ..gif::Frame::default()
            })
            .unwrap();
        }
    }
    let expected = [
        ([red, clear], 0),
        ([red, blue], u16::MAX),
        ([green, clear], 7),
        ([clear, blue], 11),
    ];

    for preferred in [GifOutput::Rgba, GifOutput::Rgb, GifOutput::Bgra] {
        let mut dec = GifDecoderConfig::new()
            .job()
            .animation_frame_decoder(Cow::Borrowed(&bytes), &[preferred.format()])
            .unwrap();
        let canvas = dec.decoder.canvas_pixels().as_ptr().cast::<u8>();
        let mut owned = Vec::new();
        for (index, (rgba, delay)) in expected.into_iter().enumerate() {
            let format = if preferred == GifOutput::Rgb && index != 1 {
                GifOutput::Rgba
            } else {
                preferred
            };
            let spec = format.format();
            let bpp = spec.layout().bytes_per_pixel();
            let expected_row: Vec<u8> = rgba
                .into_iter()
                .flat_map(|[r, g, b, a]| {
                    match format {
                        GifOutput::Rgba => [r, g, b, a],
                        GifOutput::Rgb => [r, g, b, 0],
                        GifOutput::Bgra => [b, g, r, a],
                    }
                    .into_iter()
                    .take(bpp)
                })
                .collect();
            let (pixels, duration, frame_index) = if index % 2 == 0 {
                let frame = dec.render_next_frame(None).unwrap().unwrap();
                let pixels = frame.pixels().clone();
                if format == GifOutput::Rgba {
                    assert_eq!(pixels.row(0).as_ptr(), canvas);
                }
                (pixels, frame.duration(), frame.frame_index())
            } else {
                owned.push((
                    dec.render_next_frame_owned(None).unwrap().unwrap(),
                    expected_row.clone(),
                ));
                let frame = &owned.last().unwrap().0;
                (frame.pixels(), frame.duration(), frame.frame_index())
            };
            assert_eq!(pixels.format(), &spec);
            assert_eq!(pixels.row(0), expected_row);
            assert_eq!(duration.ticks_at(100), Ok(u64::from(delay)));
            assert_eq!(frame_index, index as u32);
        }
        assert!(dec.render_next_frame(None).unwrap().is_none());
        for (frame, row) in owned {
            assert_eq!(frame.pixels().row(0), row);
        }
    }

    let mut dec = GifDecoderConfig::new()
        .job()
        .with_start_frame_index(2)
        .animation_frame_decoder(Cow::Owned(bytes), &[])
        .unwrap();
    let frame = dec.render_next_frame(None).unwrap().unwrap();
    assert_eq!(frame.frame_index(), 2);
    assert_eq!(frame.pixels().row(0), [green, clear].as_flattened());
}

#[test]
fn animation_frame_decoder_loop_count() {
    use zencodec::decode::AnimationFrameDecoder as _;

    let dec = GifDecoderConfig::new();
    let frame_dec = dec
        .job()
        .animation_frame_decoder(Cow::Borrowed(MINIMAL_GIF), &[])
        .unwrap();
    assert!(frame_dec.loop_count().is_some());
}

#[test]
fn capabilities_reported() {
    let enc_caps = GifEncoderConfig::capabilities();
    assert!(enc_caps.animation());
    assert!(enc_caps.stop());
    assert!(enc_caps.native_alpha());

    let dec_caps = GifDecoderConfig::capabilities();
    assert!(dec_caps.animation());
    assert!(!dec_caps.cheap_probe());
    assert!(dec_caps.stop());
}

fn build_multi_frame_gif(n: u32, transparent: bool) -> Vec<u8> {
    let mut data = Vec::new();
    data.extend_from_slice(b"GIF89a");
    data.extend_from_slice(&1u16.to_le_bytes());
    data.extend_from_slice(&1u16.to_le_bytes());
    data.push(0x80);
    data.push(0x00);
    data.push(0x00);
    data.extend_from_slice(&[0xFF, 0x00, 0x00]);
    data.extend_from_slice(&[0x00, 0x00, 0x00]);

    if n > 1 {
        data.push(0x21);
        data.push(0xFF);
        data.push(0x0B);
        data.extend_from_slice(b"NETSCAPE2.0");
        data.push(0x03);
        data.push(0x01);
        data.extend_from_slice(&0u16.to_le_bytes());
        data.push(0x00);
    }

    for _ in 0..n {
        if transparent {
            data.push(0x21);
            data.push(0xF9);
            data.push(0x04);
            data.push(0x01);
            data.extend_from_slice(&10u16.to_le_bytes());
            data.push(0x01);
            data.push(0x00);
        } else {
            data.push(0x21);
            data.push(0xF9);
            data.push(0x04);
            data.push(0x00);
            data.extend_from_slice(&10u16.to_le_bytes());
            data.push(0x00);
            data.push(0x00);
        }

        data.push(0x2C);
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&1u16.to_le_bytes());
        data.extend_from_slice(&1u16.to_le_bytes());
        data.push(0x00);

        data.push(0x02);
        data.push(0x02);
        data.extend_from_slice(&[0x44, 0x01]);
        data.push(0x00);
    }

    data.push(0x3B);
    data
}

#[test]
fn probe_returns_animation_info_single_frame() {
    let dec = GifDecoderConfig::new();
    let info = dec.probe_header(MINIMAL_GIF).unwrap();
    assert!(!info.is_animation());
    assert_eq!(info.frame_count(), Some(1));
}

#[test]
fn probe_returns_animation_info_multi_frame() {
    let gif = build_multi_frame_gif(3, false);
    let dec = GifDecoderConfig::new();
    let info = dec.probe_header(&gif).unwrap();
    assert!(info.is_animation());
    assert_eq!(info.frame_count(), Some(3));
}

#[test]
fn probe_respects_job_level_limits() {
    let gif = build_multi_frame_gif(1, false);
    let dec = GifDecoderConfig::new();
    let job_limits = ResourceLimits::none().with_max_input_bytes(5);
    assert!(dec.job().with_limits(job_limits).probe(&gif).is_err());
}

#[test]
fn probe_full_respects_job_level_limits() {
    let gif = build_multi_frame_gif(1, false);
    let dec = GifDecoderConfig::new();
    let job_limits = ResourceLimits::none().with_max_input_bytes(5);
    assert!(dec.job().with_limits(job_limits).probe_full(&gif).is_err());
}

#[test]
fn max_frames_mapped_to_gif_limits() {
    let rl = ResourceLimits::none().with_max_frames(42);
    let limits = limits_from_resource(&rl);
    assert_eq!(limits.max_frame_count(), Some(42));
}

#[test]
fn max_frames_merged_into_gif_limits() {
    let base = Limits::default();
    let rl = ResourceLimits::none().with_max_frames(7);
    let limits = merge_resource_limits(&base, &rl);
    assert_eq!(limits.max_frame_count(), Some(7));
}

#[test]
fn max_frames_enforced_during_full_frame_decode() {
    use zencodec::decode::AnimationFrameDecoder as _;

    let gif = build_multi_frame_gif(3, false);
    let dec = GifDecoderConfig::new();
    let job_limits = ResourceLimits::none().with_max_frames(1);
    let mut frame_dec = dec
        .job()
        .with_limits(job_limits)
        .animation_frame_decoder(Cow::Borrowed(&gif), &[])
        .unwrap();

    assert!(frame_dec.render_next_frame(None).unwrap().is_some());
    assert!(frame_dec.render_next_frame(None).is_err());
}

#[test]
fn probe_has_alpha_false_for_opaque_gif() {
    let dec = GifDecoderConfig::new();
    let info = dec.probe_header(MINIMAL_GIF).unwrap();
    assert!(!info.has_alpha);
}

#[test]
fn probe_has_alpha_true_for_transparent_gif() {
    let gif = build_multi_frame_gif(1, true);
    let dec = GifDecoderConfig::new();
    let info = dec.probe_header(&gif).unwrap();
    assert!(info.has_alpha);
}

#[test]
fn probe_full_has_alpha_false_for_opaque_gif() {
    let gif = build_multi_frame_gif(1, false);
    let dec = GifDecoderConfig::new();
    let info = dec.probe_full(&gif).unwrap();
    assert!(!info.has_alpha);
}

#[test]
fn probe_full_has_alpha_true_for_transparent_gif() {
    let gif = build_multi_frame_gif(1, true);
    let dec = GifDecoderConfig::new();
    let info = dec.probe_full(&gif).unwrap();
    assert!(info.has_alpha);
}

#[test]
fn decode_has_alpha_false_for_opaque_gif() {
    use zencodec::decode::Decode as _;
    let output = GifDecoderConfig::new()
        .job()
        .decoder(Cow::Borrowed(MINIMAL_GIF), &[])
        .unwrap()
        .decode()
        .unwrap();
    assert!(!output.info().has_alpha);
}

#[test]
fn decode_has_alpha_true_for_transparent_gif() {
    use zencodec::decode::Decode as _;
    let gif = build_multi_frame_gif(1, true);
    let output = GifDecoderConfig::new()
        .job()
        .decoder(Cow::Borrowed(&gif), &[])
        .unwrap()
        .decode()
        .unwrap();
    assert!(output.info().has_alpha);
}

#[test]
fn animation_frame_decoder_has_alpha_false_for_opaque() {
    use zencodec::decode::AnimationFrameDecoder as _;
    let gif = build_multi_frame_gif(1, false);
    let frame_dec = GifDecoderConfig::new()
        .job()
        .animation_frame_decoder(Cow::Borrowed(&gif), &[])
        .unwrap();
    assert!(!frame_dec.info().has_alpha);
}

#[test]
fn animation_frame_decoder_has_alpha_true_for_transparent() {
    use zencodec::decode::AnimationFrameDecoder as _;
    let gif = build_multi_frame_gif(1, true);
    let frame_dec = GifDecoderConfig::new()
        .job()
        .animation_frame_decoder(Cow::Borrowed(&gif), &[])
        .unwrap();
    assert!(frame_dec.info().has_alpha);
}

#[test]
fn fallible_alloc_decode_matches_default() {
    use zencodec::decode::Decode as _;
    use zencodec::resources::AllocPreference;

    let decode_bytes = |encoded: &[u8], pref: Option<AllocPreference>| -> Vec<u8> {
        let job = GifDecoderConfig::new().job();
        let job = match pref {
            Some(p) => job.with_limits(ResourceLimits::none().with_prefer_fallible_allocations(p)),
            None => job,
        };
        let out = job
            .decoder(Cow::Borrowed(encoded), &[])
            .unwrap()
            .decode()
            .unwrap();
        out.into_buffer().into_vec::<u8>().unwrap()
    };

    let assert_all_modes_agree = |encoded: &[u8]| {
        let default = decode_bytes(encoded, None);
        let fallible = decode_bytes(encoded, Some(AllocPreference::Fallible));
        let infallible = decode_bytes(encoded, Some(AllocPreference::Infallible));
        assert_eq!(default, fallible);
        assert_eq!(default, infallible);
    };

    assert_all_modes_agree(MINIMAL_GIF);
    assert_all_modes_agree(&build_multi_frame_gif(3, false));
    assert_all_modes_agree(&build_multi_frame_gif(3, true));
}

#[test]
fn try_set_policy_enforces_supported_fields_and_preserves_state_on_refusal() {
    use zencodec::decode::DecodePolicy;
    use zencodec::encode::{EncodeJob as _, EncodePolicy};
    use zencodec::{CodecErrorExt, ColorEmitPolicy, UnsupportedOperation};

    let mut enc_job = GifEncoderConfig::new().job();
    assert_eq!(enc_job.try_set_policy(EncodePolicy::none()), Ok(()));
    assert_eq!(
        enc_job.try_set_policy(EncodePolicy::none().with_color(ColorEmitPolicy::Balanced)),
        Ok(())
    );
    assert_eq!(
        enc_job.try_set_policy(EncodePolicy::none().with_strict(true)),
        Err(UnsupportedOperation::EncodePolicy)
    );
    assert_eq!(
        enc_job.try_set_policy(EncodePolicy::none().with_strict(false)),
        Err(UnsupportedOperation::EncodePolicy)
    );
    assert_eq!(
        enc_job.policy,
        Some(EncodePolicy::none().with_color(ColorEmitPolicy::Balanced))
    );

    let anim = build_multi_frame_gif(2, false);
    let mut dec_job = GifDecoderConfig::new().job();
    assert_eq!(dec_job.try_set_policy(DecodePolicy::none()), Ok(()));
    assert_eq!(
        dec_job.try_set_policy(DecodePolicy::none().with_allow_animation(false)),
        Ok(())
    );
    assert_eq!(
        dec_job.try_set_policy(DecodePolicy::untrusted_minimal()),
        Err(UnsupportedOperation::DecodePolicy)
    );
    let err = dec_job
        .animation_frame_decoder(Cow::Borrowed(&anim), &[])
        .err()
        .expect("allow_animation=false must remain active after refused policy update");
    assert_eq!(
        err.unsupported_operation(),
        Some(&UnsupportedOperation::AnimationDecode)
    );
}

#[test]
fn estimate_encode_resources_includes_parallel_quantizer_allowance() {
    use zencodec::estimate::{ComputeEnvironment, ImageCharacteristics};

    let cfg = GifEncoderConfig::new();
    let image = ImageCharacteristics::new(1024, 768, PixelFormat::RGBA8_SRGB);
    let compute = ComputeEnvironment::default();
    let est = cfg.estimate_encode_resources(&image, &compute);

    let backend = cfg.resolve_quantizer_backend().ok().flatten();
    let raw = crate::heuristics::estimate_encode(1024, 768, 1, backend).unwrap();
    let input = image.uncompressed_frame_bytes();
    let allowance = 8u64 << 20;

    assert_eq!(
        est.peak_memory_bytes_est().unwrap(),
        raw.peak_memory_bytes.saturating_add(input)
    );
    assert_eq!(
        est.peak_memory_bytes_max().unwrap(),
        raw.peak_memory_bytes_max
            .saturating_add(input)
            .saturating_add(allowance)
    );
}

#[test]
fn decode_job_with_orientation_handles_correct_and_exact_transform() {
    use zencodec::decode::Decode as _;
    use zencodec::{Orientation, OrientationHint};

    let pixels = vec![
        crate::Rgba::rgb(10, 0, 0),
        crate::Rgba::rgb(20, 0, 0),
        crate::Rgba::rgb(30, 0, 0),
        crate::Rgba::rgb(40, 0, 0),
        crate::Rgba::rgb(50, 0, 0),
        crate::Rgba::rgb(60, 0, 0),
    ];
    let palette = crate::Palette::new(vec![
        [10, 0, 0],
        [20, 0, 0],
        [30, 0, 0],
        [40, 0, 0],
        [50, 0, 0],
        [60, 0, 0],
    ])
    .unwrap();
    let input = crate::FrameInput::from_rgba(3, 2, 10, &pixels)
        .unwrap()
        .with_remap_palette(palette.as_ref());
    let gif = crate::encode_gif(&[input]).unwrap().into_vec();

    for hint in [OrientationHint::Preserve, OrientationHint::Correct] {
        let job = GifDecoderConfig::new().job().with_orientation(hint);
        let probe = job.probe(&gif).unwrap();
        assert_eq!((probe.width, probe.height), (3, 2));
        assert_eq!(probe.orientation, Orientation::Identity);
        let oi = job.output_info(&gif).unwrap();
        assert_eq!((oi.width, oi.height), (3, 2));
        assert_eq!(oi.orientation_applied, Orientation::Identity);
        let out = job
            .decoder(Cow::Borrowed(&gif), &[])
            .unwrap()
            .decode()
            .unwrap();
        assert_eq!((out.width(), out.height()), (3, 2));
        assert_eq!(out.info().orientation, Orientation::Identity);
    }

    let base_bytes = GifDecoderConfig::new()
        .job()
        .decoder(Cow::Borrowed(&gif), &[])
        .unwrap()
        .decode()
        .unwrap()
        .pixels()
        .as_contiguous_bytes()
        .unwrap()
        .to_vec();

    let rot_job = GifDecoderConfig::new()
        .job()
        .with_orientation(OrientationHint::ExactTransform(Orientation::Rotate90));
    let rot_probe = rot_job.probe(&gif).unwrap();
    assert_eq!((rot_probe.width, rot_probe.height), (2, 3));
    assert_eq!(rot_probe.orientation, Orientation::Identity);
    let rot_oi = rot_job.output_info(&gif).unwrap();
    assert_eq!((rot_oi.width, rot_oi.height), (2, 3));
    assert_eq!(rot_oi.orientation_applied, Orientation::Rotate90);
    let rot_out = rot_job
        .decoder(Cow::Borrowed(&gif), &[])
        .unwrap()
        .decode()
        .unwrap();
    assert_eq!((rot_out.width(), rot_out.height()), (2, 3));
    assert_eq!(rot_out.info().orientation, Orientation::Identity);
    let rot_bytes = rot_out.pixels().as_contiguous_bytes().unwrap();
    for sy in 0..2u32 {
        for sx in 0..3u32 {
            let (dx, dy) = Orientation::Rotate90.map_pixel_coordinates((sx, sy), (3, 2));
            let s = (sy * 3 + sx) as usize * 4;
            let d = (dy * 2 + dx) as usize * 4;
            assert_eq!(&rot_bytes[d..d + 4], &base_bytes[s..s + 4]);
        }
    }
}

#[test]
fn max_total_pixels_enforced_on_animation_decode_and_probe_full() {
    use zencodec::decode::AnimationFrameDecoder;
    use zencodec::{ErrorCategory, LimitExceeded};

    let encoded = build_multi_frame_gif(3, false);
    let tight = ResourceLimits::none().with_max_total_pixels(2);
    let exact = ResourceLimits::none().with_max_total_pixels(3);

    let mut dec_tight = GifDecoderConfig::new()
        .job()
        .with_limits(tight)
        .animation_frame_decoder(Cow::Borrowed(&encoded), &[])
        .unwrap();
    assert!(dec_tight.render_next_frame(None).unwrap().is_some());
    assert!(dec_tight.render_next_frame(None).unwrap().is_some());
    let err = dec_tight
        .render_next_frame(None)
        .expect_err("3rd decoded frame must exceed max_total_pixels=2");
    assert_eq!(
        err.error().category(),
        ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
            zencodec::errors::LimitKind::TotalPixels,
        ))
    );
    assert!(matches!(
        core::error::Error::source(err.error()).and_then(|s| s.downcast_ref::<LimitExceeded>()),
        Some(LimitExceeded::TotalPixels { actual: 3, max: 2 })
    ));

    let err_probe = GifDecoderConfig::new()
        .job()
        .with_limits(tight)
        .probe_full(&encoded)
        .expect_err("probe_full must enforce max_total_pixels=2");
    assert!(matches!(
        core::error::Error::source(err_probe.error())
            .and_then(|s| s.downcast_ref::<LimitExceeded>()),
        Some(LimitExceeded::TotalPixels { actual: 3, max: 2 })
    ));
    let info_ok = GifDecoderConfig::new()
        .job()
        .with_limits(exact)
        .probe_full(&encoded)
        .unwrap();
    assert_eq!((info_ok.width, info_ok.height), (1, 1));

    let mut dec_ok = GifDecoderConfig::new()
        .job()
        .with_limits(exact)
        .animation_frame_decoder(Cow::Borrowed(&encoded), &[])
        .unwrap();
    let mut count = 0;
    while dec_ok.render_next_frame(None).unwrap().is_some() {
        count += 1;
    }
    assert_eq!(count, 3);
}

#[cfg(any(
    feature = "zenquant",
    feature = "quantizr",
    feature = "__quantette",
    feature = "imagequant",
    feature = "color_quant"
))]
#[test]
fn max_total_pixels_enforced_on_animation_encode() {
    use zencodec::encode::AnimationFrameEncoder;
    use zencodec::{ErrorCategory, LimitExceeded};

    let mut frame_pixels = [0u8; 4 * 4 * 4];
    for px in frame_pixels.as_chunks_mut::<4>().0 {
        *px = [20, 40, 60, 255];
    }
    let view = PixelView::from_bytes(&frame_pixels, 4, 4, PixelFormat::RGBA8_SRGB).unwrap();

    let tight = ResourceLimits::none().with_max_total_pixels(32);
    let mut enc_tight = GifEncoderConfig::new()
        .job()
        .with_limits(tight)
        .animation_frame_encoder()
        .unwrap();
    enc_tight
        .push_frame(view.clone(), FrameDuration::from_millis(100), None)
        .unwrap();
    enc_tight
        .push_frame(view.clone(), FrameDuration::from_millis(100), None)
        .unwrap();
    let err = enc_tight
        .push_frame(view.clone(), FrameDuration::from_millis(100), None)
        .expect_err("3rd frame must exceed max_total_pixels=32");
    assert_eq!(
        err.error().category(),
        ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
            zencodec::errors::LimitKind::TotalPixels,
        ))
    );
    assert!(matches!(
        core::error::Error::source(err.error()).and_then(|s| s.downcast_ref::<LimitExceeded>()),
        Some(LimitExceeded::TotalPixels {
            actual: 48,
            max: 32
        })
    ));

    let exact = ResourceLimits::none().with_max_total_pixels(48);
    let mut enc_ok = GifEncoderConfig::new()
        .job()
        .with_limits(exact)
        .animation_frame_encoder()
        .unwrap();
    for _ in 0..3 {
        enc_ok
            .push_frame(view.clone(), FrameDuration::from_millis(100), None)
            .unwrap();
    }
    assert!(enc_ok.finish(None).unwrap().into_vec().starts_with(b"GIF8"));
}
