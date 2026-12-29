//! Incremental (sans-I/O) decode through `dyn_incremental_decoder`: the
//! testkit's incremental contract on real files (windows of 1, 7 and 64
//! bytes and the whole file against one-shot pixels, termination,
//! cancellation, truncation as a codec error).
use zengif::GifDecoderConfig;

fn corpus(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/corpus/codec-corpus/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

#[test]
fn incremental_contract_holds_on_corpus_files() {
    use zencodec::decode::DecoderConfig;
    assert!(GifDecoderConfig::capabilities().incremental());
    for name in [
        "sample_1.gif",
        "interlaced.gif",
        "mixed-disposal.gif",
        "alpha_gif_a.gif",
        "any-disposal.gif",
    ] {
        let data = corpus(name);
        match zencodec_testkit::check_incremental_capability_honesty(GifDecoderConfig::new(), &data)
        {
            Ok(()) => {}
            Err(e) if format!("{e:?}").contains("decoded without error") => {
                let accepted = [data.len() / 4, data.len() / 2]
                    .iter()
                    .any(|&cut| GifDecoderConfig::new().decode(&data[..cut]).is_ok());
                assert!(accepted, "{name}: {e:?}");
            }
            Err(e) => panic!("{name}: {e:?}"),
        }
    }
}

#[test]
fn native_byte_chunks_preserve_all_frames() {
    use zengif::{DecodeEvent, IncrementalDecoder, Limits, Rgba};

    for name in ["mixed-disposal.gif", "interlaced.gif"] {
        let data = corpus(name);
        let expected = zengif::decode_gif(&data).unwrap();
        let expected_meta = expected.metadata();
        let expected_frames = expected.frames();
        for step in [1, 7, 256] {
            let mut decoder = IncrementalDecoder::new(Limits::default());
            let mut count = 0;
            'input: for mut chunk in data.chunks(step) {
                while !chunk.is_empty() {
                    let outcome = decoder.push(chunk, None).unwrap();
                    chunk = &chunk[outcome.consumed()..];
                    match outcome.event() {
                        DecodeEvent::Frame { index, delay } => {
                            let frame = decoder.frame().unwrap();
                            assert_eq!(index, count);
                            assert_eq!(delay, expected_frames[count].delay());
                            assert_eq!(
                                frame.as_contiguous_transmute::<Rgba>().unwrap(),
                                expected_frames[count].as_rgba(),
                                "{name} chunk size {step}, frame {count}"
                            );
                            count += 1;
                        }
                        DecodeEvent::Done => break 'input,
                        DecodeEvent::NeedInput => assert!(chunk.is_empty()),
                        DecodeEvent::Header => assert!(decoder.metadata().is_some()),
                        _ => panic!("unexpected GIF event"),
                    }
                }
            }
            decoder.finish(None).unwrap();
            let metadata = decoder.metadata().unwrap();
            assert_eq!(count, expected_frames.len());
            assert_eq!(metadata.frame_count(), count);
            assert_eq!(metadata.repeat(), expected_meta.repeat());
            assert_eq!(metadata.comments(), expected_meta.comments());
        }
    }
}

#[test]
fn palette_animation_output_can_be_drained_without_std() {
    use zencodec::animation::FrameDuration;
    use zencodec::encode::{
        AnimationFrameEncoder, AnimationOutputTiming, EncodeJob, EncoderConfig,
    };
    use zengif::{GifEncoderConfig, Palette, Rgba};
    use zenpixels::{PixelFormat, PixelView};

    let format = PixelFormat::RGBA8_SRGB;
    let colors = [Rgba::rgb(17, 20, 250), Rgba::rgb(220, 9, 5)];
    let palette = Palette::new(vec![[17, 20, 250], [220, 9, 5]]).unwrap();
    let mut encoder = GifEncoderConfig::new()
        .with_global_palette(palette)
        .job()
        .animation_frame_encoder()
        .unwrap();
    assert_eq!(
        encoder.begin(1, 1, format, Some(2)).unwrap(),
        AnimationOutputTiming::streaming(1)
    );
    let duration = FrameDuration::new(7, 100).unwrap();
    let mut encoded = Vec::new();
    for color in colors {
        let bytes = [color.r, color.g, color.b, color.a];
        let view = PixelView::from_bytes(&bytes, 1, 1, &zenpixels::formats::RGBA8_SRGB).unwrap();
        encoder.push_frame_exact(view, duration, None).unwrap();
        let pending = encoder.pending_output();
        let used = pending.len();
        encoded.extend_from_slice(pending);
        encoder.consume_output(used);
        assert!(encoder.pending_output().is_empty());
    }
    assert!(
        !encoded.is_empty(),
        "encoder should expose bytes before finish"
    );
    encoded.extend_from_slice(encoder.finish(None).unwrap().data());
    let decoded = zengif::decode_gif(&encoded).unwrap();
    assert_eq!(decoded.frames().len(), colors.len());
    for (frame, color) in decoded.frames().iter().zip(colors) {
        assert_eq!(frame.as_rgba(), [color]);
        assert_eq!(frame.delay(), 7);
    }
}

#[test]
fn supplied_palette_keeps_visible_black_separate_from_transparency() {
    use zengif::{Palette, RawEncoderConfig, RawFrameRef, encode_raw_gif};

    // Index 0 = transparent [0, 0, 0], Index 1 = visible black [0, 0, 0]
    let palette = Palette::new(vec![[0, 0, 0], [0, 0, 0]]).unwrap();
    let cfg = RawEncoderConfig::new(2, 1)
        .unwrap()
        .with_global_palette(palette);
    let frame = RawFrameRef::new(2, 1, &[1, 0])
        .unwrap()
        .with_delay(1)
        .with_transparent_index(Some(0));
    let data = encode_raw_gif(&cfg, &[frame], None).unwrap().into_vec();

    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    let mut decoder = options.read_info(data.as_slice()).unwrap();
    let frame = decoder.read_next_frame().unwrap().unwrap();
    assert!(frame.palette.is_none());
    assert_eq!(frame.transparent, Some(0));
    assert_eq!(&*frame.buffer, &[0, 0, 0, 255, 0, 0, 0, 0]);
}

#[test]
fn explicit_full_256_palette_rejects_incompatible_alpha() {
    use zengif::{FrameInput, GifError, Palette, Rgba, encode_gif};

    // A full 256-entry RGB palette where every single color is used by opaque pixels
    // leaves zero room for a transparent index when transparent pixels are also present.
    let entries: Vec<[u8; 3]> = (0..=255u8).map(|i| [i, i, i]).collect();
    let palette = Palette::new(entries).unwrap();
    let mut pixels: Vec<Rgba> = (0..=255u8).map(|i| Rgba::rgb(i, i, i)).collect();
    pixels.push(Rgba::TRANSPARENT);
    pixels.push(Rgba::BLACK); // 258 = 258 x 1
    let frame = FrameInput::from_rgba(258, 1, 1, &pixels)
        .unwrap()
        .with_remap_palette(palette.as_ref());
    let error = encode_gif(&[frame]).unwrap_err();
    assert!(matches!(error.error(), GifError::QuantizationFailed { .. }));
}

#[cfg(feature = "zenquant")]
#[test]
fn metadata_global_palette_preserves_frame_transparency_on_reencode() {
    use zengif::{Encoder, FrameInput, Limits, Rgba};

    let mut original = Vec::new();
    {
        let mut writer = gif::Encoder::new(&mut original, 2, 1, &[255, 0, 0, 0, 0, 0]).unwrap();
        writer
            .write_frame(&gif::Frame {
                width: 2,
                height: 1,
                transparent: Some(1),
                delay: 7,
                buffer: std::borrow::Cow::Borrowed(&[0, 1]),
                ..gif::Frame::default()
            })
            .unwrap();
    }

    let decoded = zengif::decode_gif(&original).unwrap();
    assert_eq!(
        decoded.frames()[0].as_rgba(),
        [Rgba::rgb(255, 0, 0), Rgba::TRANSPARENT]
    );

    let mut encoder = Encoder::from_metadata(decoded.metadata(), Limits::default()).unwrap();
    for frame in decoded.frames() {
        encoder
            .add_frame(
                FrameInput::from_rgba(
                    frame.width(),
                    frame.height(),
                    frame.delay(),
                    frame.as_rgba(),
                )
                .unwrap(),
                None,
            )
            .unwrap();
    }
    let encoded = encoder.finish(None).unwrap();
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    let mut decoder = options.read_info(encoded.data()).unwrap();
    let frame = decoder.read_next_frame().unwrap().unwrap();
    assert!(frame.palette.is_some());
    assert_eq!(frame.delay, 7);
    assert_eq!(&*frame.buffer, &[255, 0, 0, 255, 0, 0, 0, 0]);
}

#[cfg(feature = "zenquant")]
#[test]
fn zenquant_generates_animation_palettes_from_rgba() {
    use zencodec::animation::FrameDuration;
    use zencodec::encode::{AnimationFrameEncoder, EncodeJob, EncoderConfig};
    use zengif::{GifEncoderConfig, QuantizerBackend};
    use zenpixels::PixelView;

    let format = &zenpixels::formats::RGBA8_SRGB;
    let frames = [
        [255, 0, 0, 255, 0, 255, 0, 255],
        [0, 0, 255, 255, 255, 240, 0, 255],
    ];
    let duration = FrameDuration::new(7, 100).unwrap();
    for shared in [false, true] {
        let mut encoder = GifEncoderConfig::new()
            .with_quantizer(QuantizerBackend::Zenquant)
            .with_dithering(0.0)
            .with_quality(100)
            .with_shared_palette(shared)
            .with_max_buffer_frames(1)
            .with_palette_error_threshold(Some(0.5))
            .with_transparency(false)
            .job()
            .animation_frame_encoder()
            .unwrap();
        encoder.begin(2, 1, format.clone(), Some(2)).unwrap();
        for rgba in &frames {
            let view = PixelView::from_bytes(rgba, 2, 1, format).unwrap();
            encoder.push_frame_exact(view, duration, None).unwrap();
        }
        let output = encoder.finish(None).unwrap();

        let mut options = gif::DecodeOptions::new();
        options.set_color_output(gif::ColorOutput::RGBA);
        let mut decoded = options.read_info(output.data()).unwrap();
        if shared {
            assert!(decoded.global_palette().is_some());
        }
        for expected in &frames {
            let frame = decoded.read_next_frame().unwrap().unwrap();
            assert_eq!(frame.delay, 7);
            assert_eq!(frame.buffer.as_ref(), expected, "shared palette: {shared}");
        }
        assert!(decoded.read_next_frame().unwrap().is_none());
    }
}

#[test]
fn incremental_limits_apply_across_input_boundaries() {
    use zengif::{DecodeEvent, GifError, IncrementalDecoder, Limits};

    let data = corpus("interlaced.gif");
    let mut decoder = IncrementalDecoder::new(Limits::default().with_max_file_size(20));
    for byte in &data[..20] {
        let outcome = decoder.push(core::slice::from_ref(byte), None).unwrap();
        assert_eq!(outcome.consumed(), 1);
        assert!(matches!(
            outcome.event(),
            DecodeEvent::NeedInput | DecodeEvent::Header
        ));
    }
    let error = decoder.push(&data[20..], None).unwrap_err();
    assert!(matches!(
        error.error(),
        GifError::FileTooLarge { size: 21, max: 20 }
    ));
}
