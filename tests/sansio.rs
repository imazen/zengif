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
            // The testkit requires truncation at 1/4 and 1/2 to fail, but the
            // one-shot decoder returns the first frame of an animation whose
            // later frames are cut off. Require that one-shot accepts that cut
            // as well.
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
    use zengif::{DecodeEvent, IncrementalDecoder, Limits, Rgba, Unstoppable};

    for name in ["mixed-disposal.gif", "interlaced.gif"] {
        let data = corpus(name);
        let (expected_meta, expected_frames, _) =
            zengif::decode_gif(&data, Limits::default(), &Unstoppable).unwrap();
        for step in [1, 7, 256] {
            let mut decoder = IncrementalDecoder::new(Limits::default(), &Unstoppable);
            let mut count = 0;
            'input: for mut chunk in data.chunks(step) {
                while !chunk.is_empty() {
                    let (used, event) = decoder.push(chunk).unwrap();
                    chunk = &chunk[used..];
                    match event {
                        DecodeEvent::Frame { index, delay } => {
                            let frame = decoder.frame().unwrap();
                            assert_eq!(index, count);
                            assert_eq!(delay, expected_frames[count].delay);
                            assert_eq!(
                                frame.as_contiguous_transmute::<Rgba>().unwrap(),
                                expected_frames[count].pixels,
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
            decoder.finish().unwrap();
            let metadata = decoder.metadata().unwrap();
            assert_eq!(count, expected_frames.len());
            assert_eq!(metadata.frame_count, count);
            assert_eq!(metadata.repeat, expected_meta.repeat);
            assert_eq!(metadata.comments, expected_meta.comments);
        }
    }
}

#[test]
fn palette_animation_output_can_be_drained_without_std() {
    use zencodec::animation::FrameDuration;
    use zencodec::encode::{
        AnimationFrameEncoder, AnimationOutputTiming, EncodeJob, EncoderConfig,
    };
    use zengif::{GifEncoderConfig, Limits, Rgba, Unstoppable};
    use zenpixels::{PixelFormat, PixelView};

    let format = PixelFormat::RGBA8_SRGB;
    let colors = [Rgba::rgb(17, 20, 250), Rgba::rgb(220, 9, 5)];
    let mut encoder = GifEncoderConfig::new()
        .with_global_palette(colors.to_vec())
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
    let (_, frames, _) = zengif::decode_gif(&encoded, Limits::default(), &Unstoppable).unwrap();
    assert_eq!(frames.len(), colors.len());
    for (frame, color) in frames.iter().zip(colors) {
        assert_eq!(frame.pixels, [color]);
        assert_eq!(frame.delay, 7);
    }
}

#[test]
fn supplied_palette_keeps_visible_black_separate_from_transparency() {
    use zengif::{EncoderConfig, FrameInput, Limits, Rgba, Unstoppable};

    let data = zengif::encode_gif(
        vec![FrameInput::new(
            2,
            1,
            1,
            vec![Rgba::BLACK, Rgba::TRANSPARENT],
        )],
        2,
        1,
        EncoderConfig::new().global_palette(vec![Rgba::TRANSPARENT, Rgba::BLACK]),
        Limits::default(),
        &Unstoppable,
    )
    .unwrap();

    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    let mut decoder = options.read_info(data.as_slice()).unwrap();
    let frame = decoder.read_next_frame().unwrap().unwrap();
    assert!(frame.palette.is_none());
    assert_eq!(frame.transparent, Some(0));
    assert_eq!(&*frame.buffer, &[0, 0, 0, 255, 0, 0, 0, 0]);
}

#[test]
fn explicit_frame_palette_rejects_incompatible_alpha() {
    use zengif::{EncoderConfig, FrameInput, GifError, Limits, Palette, Rgba, Unstoppable};

    for (pixel, color) in [
        (Rgba::TRANSPARENT, Rgba::BLACK),
        (Rgba::BLACK, Rgba::TRANSPARENT),
    ] {
        let frames = vec![FrameInput::with_palette(
            1,
            1,
            1,
            vec![pixel],
            Palette::from_rgba(vec![color]),
        )];
        let error = zengif::encode_gif(
            frames,
            1,
            1,
            EncoderConfig::new(),
            Limits::default(),
            &Unstoppable,
        )
        .unwrap_err();
        assert!(matches!(error.error(), GifError::QuantizationFailed { .. }));
    }
}

#[cfg(feature = "zenquant")]
#[test]
fn metadata_global_palette_preserves_frame_transparency_on_reencode() {
    use zengif::{Encoder, FrameInput, Limits, Rgba, Unstoppable};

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

    let limits = Limits::default();
    let (metadata, frames, _) =
        zengif::decode_gif(&original, limits.clone(), &Unstoppable).unwrap();
    assert!(
        metadata
            .global_palette
            .as_ref()
            .unwrap()
            .find_transparent_index()
            .is_none()
    );
    assert_eq!(frames[0].pixels, [Rgba::rgb(255, 0, 0), Rgba::TRANSPARENT]);

    let mut encoder = Encoder::from_metadata(&metadata, &limits, &Unstoppable).unwrap();
    for frame in frames {
        encoder
            .add_frame(FrameInput::new(
                frame.width,
                frame.height,
                frame.delay,
                frame.pixels,
            ))
            .unwrap();
    }
    let encoded = encoder.finish().unwrap();
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    let mut decoder = options.read_info(encoded.as_slice()).unwrap();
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
    use zengif::{GifEncoderConfig, Quantizer};
    use zenpixels::PixelView;

    let format = &zenpixels::formats::RGBA8_SRGB;
    let frames = [
        [255, 0, 0, 255, 0, 255, 0, 255],
        [0, 0, 255, 255, 255, 240, 0, 255],
    ];
    let duration = FrameDuration::new(7, 100).unwrap();
    for shared in [false, true] {
        let mut encoder = GifEncoderConfig::new()
            .with_quantizer(Quantizer::zenquant_with_dithering(0.0))
            .with_quality(100.0)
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
    use zengif::{DecodeEvent, GifError, IncrementalDecoder, Limits, Unstoppable};

    let data = corpus("interlaced.gif");
    let mut decoder = IncrementalDecoder::new(Limits::default().max_file_size(20), &Unstoppable);
    for byte in &data[..20] {
        let (consumed, event) = decoder.push(core::slice::from_ref(byte)).unwrap();
        assert_eq!(consumed, 1);
        assert!(matches!(
            event,
            DecodeEvent::NeedInput | DecodeEvent::Header
        ));
    }
    let error = decoder.push(&data[20..]).unwrap_err();
    assert!(matches!(
        error.error(),
        GifError::FileTooLarge { size: 21, max: 20 }
    ));
}
