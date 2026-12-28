//! Round-trip tests: encode -> decode -> verify (including wire-level `RawEncoder` and `DisposalMethod`).

use zengif::{
    DecodeEvent, DisposalMethod, Encoder, EncoderConfig, FrameInput, GifDecoderConfig, GifError,
    IncrementalDecoder, Limits, Palette, PaletteRef, RawEncoder, RawEncoderConfig, RawFrameRef,
    Repeat, Rgba, decode_gif, decode_gif_with, encode_raw_gif,
};

#[cfg(any(
    feature = "zenquant",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
mod quantizing_round_trip {
    use super::*;
    #[cfg(feature = "std")]
    use zengif::Decoder;
    use zengif::{EncodeRequest, encode_gif};

    fn solid_pixels(width: u16, height: u16, color: Rgba) -> Vec<Rgba> {
        vec![color; usize::from(width) * usize::from(height)]
    }

    fn checkerboard_pixels(width: u16, height: u16, c1: Rgba, c2: Rgba) -> Vec<Rgba> {
        let mut pixels = Vec::with_capacity(usize::from(width) * usize::from(height));
        for y in 0..height {
            for x in 0..width {
                pixels.push(if (x + y) % 2 == 0 { c1 } else { c2 });
            }
        }
        pixels
    }

    #[test]
    fn round_trip_single_frame() {
        let (width, height) = (4, 4);
        let px = solid_pixels(width, height, Rgba::rgb(255, 0, 0));
        let frame = FrameInput::from_rgba(width, height, 10, &px).unwrap();

        let config = EncoderConfig::new().with_repeat(Repeat::Once);
        let encoded = EncodeRequest::new(&config).encode_frame(frame).unwrap();

        let decoded = decode_gif(encoded.data()).unwrap();
        assert_eq!(decoded.metadata().width(), width);
        assert_eq!(decoded.metadata().height(), height);
        assert_eq!(decoded.frames().len(), 1);
        assert_eq!(decoded.frames()[0].width(), width);
        assert_eq!(decoded.frames()[0].height(), height);

        let first_pixel = decoded.frames()[0].as_rgba()[0];
        assert!(
            first_pixel.r > 200,
            "Expected mostly red, got {first_pixel:?}"
        );
    }

    #[test]
    fn round_trip_multiple_frames() {
        let (width, height) = (4, 4);
        let p0 = solid_pixels(width, height, Rgba::rgb(255, 0, 0));
        let p1 = solid_pixels(width, height, Rgba::rgb(0, 255, 0));
        let p2 = solid_pixels(width, height, Rgba::rgb(0, 0, 255));
        let frames_in = [
            FrameInput::from_rgba(width, height, 10, &p0).unwrap(),
            FrameInput::from_rgba(width, height, 20, &p1).unwrap(),
            FrameInput::from_rgba(width, height, 30, &p2).unwrap(),
        ];

        let config = EncoderConfig::new().with_repeat(Repeat::Infinite);
        let encoded = EncodeRequest::new(&config)
            .encode_frames(&frames_in)
            .unwrap();

        let decoded = decode_gif(encoded.data()).unwrap();
        assert_eq!(decoded.metadata().width(), width);
        assert_eq!(decoded.metadata().height(), height);
        assert_eq!(decoded.frames().len(), 3);
        assert_eq!(decoded.frames()[0].delay(), 10);
        assert_eq!(decoded.frames()[1].delay(), 20);
        assert_eq!(decoded.frames()[2].delay(), 30);
    }

    #[test]
    fn round_trip_with_transparency() {
        let (width, height) = (4, 4);
        let mut pixels = vec![Rgba::rgb(255, 0, 0); usize::from(width) * usize::from(height)];
        pixels[0] = Rgba::TRANSPARENT;
        pixels[5] = Rgba::TRANSPARENT;

        let frame = FrameInput::from_rgba(width, height, 10, &pixels).unwrap();
        let encoded = encode_gif(&[frame]).unwrap();
        let decoded = decode_gif(encoded.data()).unwrap();

        assert_eq!(decoded.frames().len(), 1);
        let pixel_0 = decoded.frames()[0].as_rgba()[0];
        assert_eq!(pixel_0.a, 0);
    }

    #[test]
    fn round_trip_checkerboard() {
        let (width, height) = (8, 8);
        let px = checkerboard_pixels(width, height, Rgba::WHITE, Rgba::BLACK);
        let frame = FrameInput::from_rgba(width, height, 10, &px).unwrap();

        let encoded = encode_gif(&[frame]).unwrap();
        let decoded = decode_gif(encoded.data()).unwrap();

        assert_eq!(decoded.frames().len(), 1);
        assert_eq!(decoded.frames()[0].pixel_count(), 64);
    }

    #[test]
    fn round_trip_preserves_metadata() {
        let (width, height) = (4, 4);
        let px = solid_pixels(width, height, Rgba::rgb(128, 128, 128));
        let frame = FrameInput::from_rgba(width, height, 50, &px).unwrap();

        let config = EncoderConfig::new().with_repeat(Repeat::Infinite);
        let encoded = EncodeRequest::new(&config).encode_frame(frame).unwrap();
        let decoded = decode_gif(encoded.data()).unwrap();

        assert_eq!(decoded.metadata().width(), width);
        assert_eq!(decoded.metadata().height(), height);
        assert_eq!(decoded.frames().len(), 1);
        assert_eq!(decoded.frames()[0].delay(), 50);
    }

    #[cfg(feature = "std")]
    #[test]
    fn streaming_decode_matches_batch() {
        let (width, height) = (4, 4);
        let p0 = solid_pixels(width, height, Rgba::rgb(255, 0, 0));
        let p1 = solid_pixels(width, height, Rgba::rgb(0, 255, 0));
        let frames_in = [
            FrameInput::from_rgba(width, height, 10, &p0).unwrap(),
            FrameInput::from_rgba(width, height, 20, &p1).unwrap(),
        ];

        let encoded = encode_gif(&frames_in).unwrap();
        let batch = decode_gif(encoded.data()).unwrap();

        let cursor = std::io::Cursor::new(encoded.data());
        let mut decoder = Decoder::new(cursor, Limits::default(), None).unwrap();
        let mut streaming_frames = Vec::new();
        while let Some(frame) = decoder.next_frame(None).unwrap() {
            streaming_frames.push(frame);
        }

        assert_eq!(batch.frames().len(), streaming_frames.len());
        for (b, s) in batch.frames().iter().zip(streaming_frames.iter()) {
            assert_eq!(b.width(), s.width());
            assert_eq!(b.height(), s.height());
            assert_eq!(b.delay(), s.delay());
            assert_eq!(b.as_rgba(), s.as_rgba());
        }
    }

    fn vflip(pixels: &mut [Rgba], width: usize, height: usize) {
        for y in 0..height / 2 {
            let top = y * width;
            let bottom = (height - 1 - y) * width;
            for x in 0..width {
                pixels.swap(top + x, bottom + x);
            }
        }
    }

    #[test]
    fn round_trip_vflip_with_palette_passthrough() {
        let (width, height) = (4u16, 4u16);
        let raw_bufs: Vec<Vec<Rgba>> = (0..3u32)
            .map(|i| {
                let mut pixels = Vec::with_capacity(usize::from(width) * usize::from(height));
                for y in 0..height {
                    for x in 0..width {
                        let r = ((x as u32 * 60 + i * 30) % 256) as u8;
                        let g = ((y as u32 * 60 + i * 20) % 256) as u8;
                        let b = (((x + y) as u32 * 40 + i * 40) % 256) as u8;
                        pixels.push(Rgba::rgb(r, g, b));
                    }
                }
                pixels
            })
            .collect();
        let original_frames: Vec<FrameInput<'_>> = raw_bufs
            .iter()
            .map(|px| FrameInput::from_rgba(width, height, 10, px).unwrap())
            .collect();

        let config = EncoderConfig::new().with_repeat(Repeat::Infinite);
        let encoded1 = EncodeRequest::new(&config)
            .encode_frames(&original_frames)
            .expect("Initial encode failed");

        let decoded1 = decode_gif(encoded1.data()).expect("First decode failed");
        assert_eq!(decoded1.frames().len(), 3);
        for (i, frame) in decoded1.frames().iter().enumerate() {
            assert!(frame.palette().is_some(), "Frame {i} should expose palette");
        }

        let flipped_bufs: Vec<Vec<Rgba>> = decoded1
            .frames()
            .iter()
            .map(|f| {
                let mut px = f.as_rgba().to_vec();
                vflip(&mut px, usize::from(f.width()), usize::from(f.height()));
                px
            })
            .collect();
        let flipped_frames: Vec<FrameInput<'_>> = decoded1
            .frames()
            .iter()
            .zip(&flipped_bufs)
            .map(|(f, px)| {
                let mut input =
                    FrameInput::from_rgba(f.width(), f.height(), f.delay(), px).unwrap();
                if let Some(pal) = f.palette() {
                    input = input.with_remap_palette(pal);
                }
                input
            })
            .collect();

        let config2 = EncoderConfig::new().with_repeat(decoded1.metadata().repeat());
        let encoded2 = EncodeRequest::new(&config2)
            .encode_frames(&flipped_frames)
            .expect("Flipped encode failed");
        let decoded2 = decode_gif(encoded2.data()).expect("Second decode failed");
        assert_eq!(decoded2.frames().len(), 3);

        let reflipped_bufs: Vec<Vec<Rgba>> = decoded2
            .frames()
            .iter()
            .map(|f| {
                let mut px = f.as_rgba().to_vec();
                vflip(&mut px, usize::from(f.width()), usize::from(f.height()));
                px
            })
            .collect();
        let reflipped_frames: Vec<FrameInput<'_>> = decoded2
            .frames()
            .iter()
            .zip(&reflipped_bufs)
            .map(|(f, px)| {
                let mut input =
                    FrameInput::from_rgba(f.width(), f.height(), f.delay(), px).unwrap();
                if let Some(pal) = f.palette() {
                    input = input.with_remap_palette(pal);
                }
                input
            })
            .collect();

        let encoded3 = EncodeRequest::new(&config2)
            .encode_frames(&reflipped_frames)
            .expect("Re-flipped encode failed");
        let decoded3 = decode_gif(encoded3.data()).expect("Final decode failed");
        assert_eq!(decoded3.frames().len(), 3);

        for (i, (orig, fin)) in decoded1
            .frames()
            .iter()
            .zip(decoded3.frames().iter())
            .enumerate()
        {
            assert_eq!(orig.width(), fin.width());
            assert_eq!(orig.height(), fin.height());
            assert_eq!(orig.delay(), fin.delay());
            assert_eq!(orig.as_rgba().len(), fin.as_rgba().len());

            let close_count = orig
                .as_rgba()
                .iter()
                .zip(fin.as_rgba())
                .filter(|(a, b)| {
                    (i32::from(a.r) - i32::from(b.r)).abs() <= 32
                        && (i32::from(a.g) - i32::from(b.g)).abs() <= 32
                        && (i32::from(a.b) - i32::from(b.b)).abs() <= 32
                })
                .count();
            let ratio = close_count as f64 / orig.as_rgba().len() as f64;
            assert!(ratio >= 0.8, "Frame {i}: close ratio {ratio:.3} < 0.8");
        }
    }
}

/// Independent `gif = "0.14.2"` verification of `RawEncoder`, per-frame `DisposalMethod`,
/// omitted GCT, 4-pass interlacing, comments, `IncrementalDecoder::new_raw`, limits, and cancellation.
mod raw_and_disposal_round_trip {
    use super::*;

    fn decode_indexed_gif_crate(data: &[u8]) -> (gif::Decoder<&[u8]>, Vec<gif::Frame<'static>>) {
        let mut opts = gif::DecodeOptions::new();
        opts.set_color_output(gif::ColorOutput::Indexed);
        let mut dec = opts.read_info(data).expect("gif crate read_info");
        let mut frames = Vec::new();
        while let Some(fr) = dec.read_next_frame().expect("gif crate read_next_frame") {
            frames.push(fr.clone());
        }
        (dec, frames)
    }

    #[test]
    fn raw_encoder_preserves_all_four_disposals_duplicates_and_transparent_index() {
        // Deliberately include duplicate RGB [10, 20, 30] at indices 0 and 2.
        let palette = Palette::new(vec![
            [10, 20, 30], // 0
            [40, 50, 60], // 1
            [10, 20, 30], // 2 (duplicate of 0!)
            [90, 91, 92], // 3 (used as transparent index)
        ])
        .unwrap();

        let cfg = RawEncoderConfig::new(2, 2)
            .unwrap()
            .with_global_palette(palette.clone())
            .with_background_color_index(1)
            .with_pixel_aspect_ratio(49)
            .with_repeat(Repeat::Count(5))
            .with_comment("zengif-raw-test");

        let disposals = [
            DisposalMethod::Unspecified,
            DisposalMethod::Keep,
            DisposalMethod::Background,
            DisposalMethod::Previous,
        ];
        let idx_bufs = [
            [0u8, 2, 1, 3],
            [2u8, 0, 3, 1],
            [1u8, 3, 2, 0],
            [3u8, 1, 0, 2],
        ];
        let raw_frames: Vec<RawFrameRef<'_>> = disposals
            .iter()
            .zip(&idx_bufs)
            .enumerate()
            .map(|(i, (&d, buf))| {
                RawFrameRef::new(2, 2, buf)
                    .unwrap()
                    .with_delay((i as u16 + 1) * 5)
                    .with_disposal(d)
                    .with_transparent_index(Some(3))
            })
            .collect();

        let encoded = encode_raw_gif(&cfg, &raw_frames, None).unwrap();
        assert_eq!(encoded.info().frame_count(), 4);
        assert_eq!(encoded.info().total_duration_cs(), 5 + 10 + 15 + 20);
        assert!(encoded.info().has_global_palette());
        assert_eq!(encoded.info().repeat(), Repeat::Count(5));

        // Verify LSD header bytes directly: bg_index = 1, PAR = 49, GCT flag set.
        assert_eq!(&encoded.data()[0..6], b"GIF89a");
        assert_ne!(encoded.data()[10] & 0x80, 0);
        assert_eq!(encoded.data()[11], 1);
        assert_eq!(encoded.data()[12], 49);

        // Verify via independent `gif` crate decoder!
        let (dec, frames) = decode_indexed_gif_crate(encoded.data());
        assert_eq!(dec.global_palette().unwrap(), palette.as_rgb_bytes());
        assert_eq!(dec.bg_color(), Some(1));
        assert_eq!(frames.len(), 4);

        let expected_gif_disposals = [
            gif::DisposalMethod::Any,
            gif::DisposalMethod::Keep,
            gif::DisposalMethod::Background,
            gif::DisposalMethod::Previous,
        ];
        for i in 0..4 {
            assert_eq!(frames[i].dispose, expected_gif_disposals[i]);
            assert_eq!(frames[i].delay, (i as u16 + 1) * 5);
            assert_eq!(frames[i].transparent, Some(3));
            assert_eq!(frames[i].buffer.as_ref(), &idx_bufs[i]);
            assert!(frames[i].palette.is_none());
        }

        // Verify Comment + Metadata via zengif decoder as well.
        let decoded = decode_gif(encoded.data()).unwrap();
        assert_eq!(decoded.metadata().comments(), &["zengif-raw-test"]);
        assert_eq!(decoded.metadata().background_color_index(), Some(1));
        assert_eq!(decoded.metadata().pixel_aspect_ratio_raw(), 49);
        assert_eq!(decoded.metadata().repeat(), Repeat::Count(5));
    }

    #[test]
    fn encoder_with_explicit_disposal_preserves_all_four_and_composites_keep_accurately() {
        let pal = Palette::new(vec![[255, 0, 0], [0, 255, 0], [0, 0, 255]]).unwrap();
        let cfg = EncoderConfig::new()
            .with_repeat(Repeat::Once)
            .with_shared_palette(false);
        let mut enc = Encoder::new(2, 2, cfg).unwrap();

        let red = vec![Rgba::rgb(255, 0, 0); 4];
        let mut green_with_hole = vec![Rgba::rgb(0, 255, 0); 4];
        green_with_hole[0] = Rgba::TRANSPARENT; // lets red[0] show through!
        let blue = vec![Rgba::rgb(0, 0, 255); 4];
        // Frame 4 (auto-diffed) has red at [0] and green at [1..4] — matches the
        // composited Keep result of frame 1 over frame 0 if rendered_canvas preserved red[0]!
        let mut after_keep = vec![Rgba::rgb(0, 255, 0); 4];
        after_keep[0] = Rgba::rgb(255, 0, 0);

        enc.add_frame(
            FrameInput::from_rgba(2, 2, 10, &red)
                .unwrap()
                .with_remap_palette(pal.as_ref())
                .with_disposal(DisposalMethod::Unspecified),
            None,
        )
        .unwrap();
        enc.add_frame(
            FrameInput::from_rgba(2, 2, 10, &green_with_hole)
                .unwrap()
                .with_remap_palette(pal.as_ref())
                .with_disposal(DisposalMethod::Keep),
            None,
        )
        .unwrap();
        enc.add_frame(
            FrameInput::from_rgba(2, 2, 10, &after_keep)
                .unwrap()
                .with_remap_palette(pal.as_ref()),
            None,
        )
        .unwrap();
        enc.add_frame(
            FrameInput::from_rgba(2, 2, 10, &blue)
                .unwrap()
                .with_remap_palette(pal.as_ref())
                .with_disposal(DisposalMethod::Background),
            None,
        )
        .unwrap();
        enc.add_frame(
            FrameInput::from_rgba(2, 2, 10, &red)
                .unwrap()
                .with_remap_palette(pal.as_ref())
                .with_disposal(DisposalMethod::Previous),
            None,
        )
        .unwrap();

        let encoded = enc.finish(None).unwrap();
        let (_, frames) = decode_indexed_gif_crate(encoded.data());
        assert_eq!(frames.len(), 5);
        assert_eq!(frames[0].dispose, gif::DisposalMethod::Any);
        assert_eq!(frames[1].dispose, gif::DisposalMethod::Keep);
        assert_eq!(frames[3].dispose, gif::DisposalMethod::Background);
        assert_eq!(frames[4].dispose, gif::DisposalMethod::Previous);

        // Verify decoded composited pixel [0] of frame 2 (auto-diffed after explicit Keep with hole) is RED!
        let decoded = decode_gif(encoded.data()).unwrap();
        assert_eq!(decoded.frames()[1].as_rgba()[0], Rgba::rgb(255, 0, 0));
        assert_eq!(decoded.frames()[2].as_rgba()[0], Rgba::rgb(255, 0, 0));
        assert_eq!(decoded.frames()[2].as_rgba()[1], Rgba::rgb(0, 255, 0));
    }

    #[test]
    fn raw_encoder_omitted_gct_has_clear_flag_and_no_dummy_bytes() {
        let lct = Palette::new(vec![[10, 20, 30], [200, 210, 220]]).unwrap();
        let cfg = RawEncoderConfig::new(2, 1)
            .unwrap()
            .with_repeat(Repeat::Once);
        let frame = RawFrameRef::new(2, 1, &[0, 1])
            .unwrap()
            .with_local_palette(lct.as_ref());
        let encoded = encode_raw_gif(&cfg, &[frame], None).unwrap();

        assert!(!encoded.info().has_global_palette());
        // LSD packed byte (offset 10) bit 7 MUST be 0 (no GCT).
        assert_eq!(encoded.data()[10] & 0x80, 0);
        // Byte 13 immediately starts the first block (0x21 GCE or 0x2C image descriptor),
        // NOT 6 dummy zero bytes from a fake 2-color GCT!
        assert!(
            encoded.data()[13] == 0x21 || encoded.data()[13] == 0x2C,
            "byte 13 was {:#04x}, expected block introducer",
            encoded.data()[13]
        );

        let (dec, frames) = decode_indexed_gif_crate(encoded.data());
        assert!(dec.global_palette().is_none());
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].palette.as_deref(), Some(lct.as_rgb_bytes()));
        assert_eq!(frames[0].buffer.as_ref(), &[0, 1]);
    }

    #[test]
    fn raw_encoder_subframe_offset_and_interlaced_round_trip() {
        let pal = Palette::new(vec![[1, 2, 3], [4, 5, 6], [7, 8, 9], [10, 11, 12]]).unwrap();
        // 5x11 sub-frame at offset (2, 3) on a 10x16 canvas, interlaced (exercises all 4 GIF passes!).
        let (fw, fh) = (5u16, 11u16);
        let indices: Vec<u8> = (0..(usize::from(fw) * usize::from(fh)))
            .map(|i| (i % 4) as u8)
            .collect();
        let cfg = RawEncoderConfig::new(10, 16)
            .unwrap()
            .with_global_palette(pal)
            .with_repeat(Repeat::Once);
        let frame = RawFrameRef::new(fw, fh, &indices)
            .unwrap()
            .with_offset(2, 3)
            .with_interlaced(true)
            .with_delay(12);
        let encoded = encode_raw_gif(&cfg, &[frame], None).unwrap();

        // Wire header must have interlace bit set; independent `gif` crate deinterlaces
        // the 4-pass row order back to exact row-major `indices`!
        assert!(
            zengif::detect::probe(encoded.data())
                .unwrap()
                .has_interlacing
        );
        let (_, frames) = decode_indexed_gif_crate(encoded.data());
        assert_eq!(frames.len(), 1);
        assert_eq!(
            (
                frames[0].left,
                frames[0].top,
                frames[0].width,
                frames[0].height
            ),
            (2, 3, fw, fh)
        );
        assert_eq!(frames[0].buffer.as_ref(), indices.as_slice());

        // Also round-trip through IncrementalDecoder::new_raw + raw_frame().
        let mut inc = IncrementalDecoder::new_raw(Limits::default());
        let mut rem = encoded.data();
        let mut saw_frame = false;
        while !rem.is_empty() {
            let out = inc.push(rem, None).unwrap();
            rem = &rem[out.consumed()..];
            if let DecodeEvent::Frame { index, delay } = out.event() {
                assert_eq!((index, delay), (0, 12));
                assert!(inc.frame().is_none(), "new_raw skips RGBA Screen");
                let raw = inc.raw_frame().expect("raw_frame available");
                assert_eq!(
                    (raw.left(), raw.top(), raw.width(), raw.height()),
                    (2, 3, fw, fh)
                );
                assert!(raw.interlaced());
                assert_eq!(raw.indices(), indices.as_slice());
                saw_frame = true;
            }
        }
        inc.finish(None).unwrap();
        assert!(saw_frame);
    }

    #[test]
    fn raw_encoder_rejects_invalid_inputs_and_remains_usable_after_admission_error() {
        // Palette rejections
        assert!(matches!(
            Palette::new(vec![]).unwrap_err().error(),
            GifError::InvalidPalette { .. }
        ));
        assert!(matches!(
            Palette::new(vec![[0, 0, 0]; 257]).unwrap_err().error(),
            GifError::InvalidPalette { .. }
        ));
        assert!(matches!(
            PaletteRef::from_rgb_bytes(&[1, 2, 3, 4])
                .unwrap_err()
                .error(),
            GifError::InvalidPalette { .. }
        ));

        // Invalid bg_index (no GCT or out of range)
        let bad_bg = RawEncoderConfig::new(2, 2)
            .unwrap()
            .with_background_color_index(1);
        assert!(matches!(
            RawEncoder::new(bad_bg).unwrap_err().error(),
            GifError::InvalidBackgroundIndex {
                index: 1,
                palette_len: 0
            }
        ));
        let pal2 = Palette::new(vec![[10, 20, 30], [40, 50, 60]]).unwrap();
        let bad_bg2 = RawEncoderConfig::new(2, 2)
            .unwrap()
            .with_global_palette(pal2.clone())
            .with_background_color_index(2);
        assert!(matches!(
            RawEncoder::new(bad_bg2).unwrap_err().error(),
            GifError::InvalidBackgroundIndex {
                index: 2,
                palette_len: 2
            }
        ));

        // FrameBufferLength mismatch
        assert!(matches!(
            RawFrameRef::new(2, 2, &[0, 1, 2]).unwrap_err().error(),
            GifError::FrameBufferLength {
                expected: 4,
                actual: 3
            }
        ));

        // Missing palette, out-of-bounds offset, out-of-bounds pixel index, out-of-bounds transparent index
        let cfg = RawEncoderConfig::new(4, 4).unwrap();
        let mut enc = RawEncoder::new(cfg).unwrap();

        // 1. Missing palette -> admission error (must NOT poison encoder!)
        let f_no_pal = RawFrameRef::new(2, 2, &[0, 0, 0, 0]).unwrap();
        assert!(matches!(
            enc.add_frame(f_no_pal, None).unwrap_err().error(),
            GifError::MissingPalette { frame_index: 0 }
        ));

        // 2. Frame out of bounds -> admission error
        let f_oob = RawFrameRef::new(2, 2, &[0, 0, 0, 0])
            .unwrap()
            .with_offset(3, 3)
            .with_local_palette(pal2.as_ref());
        assert!(matches!(
            enc.add_frame(f_oob, None).unwrap_err().error(),
            GifError::FrameOutOfBounds { .. }
        ));

        // 3. Pixel index out of bounds -> admission error
        let f_bad_idx = RawFrameRef::new(2, 2, &[0, 1, 2, 0])
            .unwrap()
            .with_local_palette(pal2.as_ref());
        assert!(matches!(
            enc.add_frame(f_bad_idx, None).unwrap_err().error(),
            GifError::PaletteIndexOutOfBounds {
                index: 2,
                palette_len: 2
            }
        ));

        // 4. Transparent index out of bounds -> admission error
        let f_bad_ti = RawFrameRef::new(2, 2, &[0, 1, 0, 1])
            .unwrap()
            .with_local_palette(pal2.as_ref())
            .with_transparent_index(Some(5));
        assert!(matches!(
            enc.add_frame(f_bad_ti, None).unwrap_err().error(),
            GifError::PaletteIndexOutOfBounds {
                index: 5,
                palette_len: 2
            }
        ));

        // Encoder must STILL accept a valid frame and finish cleanly!
        let f_ok = RawFrameRef::new(2, 2, &[0, 1, 1, 0])
            .unwrap()
            .with_local_palette(pal2.as_ref());
        enc.add_frame(f_ok, None).unwrap();
        let encoded = enc.finish(None).unwrap();
        assert_eq!(encoded.info().frame_count(), 1);
    }

    #[test]
    fn raw_encoder_enforces_max_output_bytes_and_mid_lzw_cancellation() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 1. Per-frame max_output_bytes cap trips during LZW encoding of incompressible noise.
        let pal = Palette::new((0..=255u8).map(|i| [i, i, i]).collect()).unwrap();
        let mut noise = Vec::with_capacity(256 * 256);
        let mut x = 0x1234_5678u32;
        for _ in 0..(256 * 256) {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            noise.push(x as u8);
        }
        let cfg = RawEncoderConfig::new(256, 256)
            .unwrap()
            .with_global_palette(pal.clone())
            .with_limits(Limits::default().with_max_output_bytes(2048));
        let mut enc = RawEncoder::new(cfg).unwrap();
        let frame = RawFrameRef::new(256, 256, &noise).unwrap();
        let err = enc.add_frame(frame, None).unwrap_err();
        assert!(
            matches!(err.error(), GifError::OutputTooLarge { .. }),
            "expected OutputTooLarge, got {:?}",
            err.error()
        );

        // 2. Mid-LZW cancellation via Pulse.
        struct CancelAfter {
            polls: AtomicUsize,
            limit: usize,
        }
        impl enough::Stop for CancelAfter {
            fn check(&self) -> Result<(), enough::StopReason> {
                if self.polls.fetch_add(1, Ordering::Relaxed) >= self.limit {
                    Err(enough::StopReason::Cancelled)
                } else {
                    Ok(())
                }
            }
        }
        let stopper = CancelAfter {
            polls: AtomicUsize::new(0),
            limit: 3,
        };
        let pulse = how_far::StopOnly::borrowed(&stopper);
        let cfg2 = RawEncoderConfig::new(256, 256)
            .unwrap()
            .with_global_palette(pal);
        let mut enc2 = RawEncoder::new(cfg2).unwrap();
        let err = enc2.add_frame(frame, Some(&pulse)).unwrap_err();
        assert!(
            matches!(err.error(), GifError::Cancelled(_)),
            "expected Cancelled, got {:?}",
            err.error()
        );
        assert!(stopper.polls.load(Ordering::Relaxed) >= 3);
    }

    #[test]
    fn decode_gif_with_config_and_limits() {
        let pal = Palette::new(vec![[255, 0, 0], [0, 0, 0]]).unwrap();
        let cfg = RawEncoderConfig::new(2, 2)
            .unwrap()
            .with_global_palette(pal);
        let frame = RawFrameRef::new(2, 2, &[0, 1, 1, 0]).unwrap();
        let encoded = encode_raw_gif(&cfg, &[frame], None).unwrap();

        let dec_cfg = GifDecoderConfig::new().with_limits(Limits::default());
        let out = decode_gif_with(encoded.data(), &dec_cfg, None).unwrap();
        assert_eq!(out.frames().len(), 1);
        assert_eq!(out.frames()[0].as_rgba()[0], Rgba::rgb(255, 0, 0));
    }
}

mod api_v2_coverage {
    use super::*;
    use zengif::{
        EncodeRequest, GifEncoderConfig, QuantizeConfig, QuantizedFrame, Quantizer,
        QuantizerBackend, Screen, ScreenBuilder, heuristics,
    };

    #[test]
    fn rgba_palette_and_raw_frame_surface() {
        // Rgba helpers
        assert!(Rgba::TRANSPARENT.is_transparent());
        assert!(!Rgba::TRANSPARENT.is_opaque());
        assert!(Rgba::BLACK.is_opaque());
        assert!(!Rgba::WHITE.is_transparent());
        let px = Rgba::from_bytes([10, 20, 30, 40]);
        assert_eq!(px.to_bytes(), [10, 20, 30, 40]);
        assert!(!px.is_opaque());
        assert!(!px.is_transparent());

        // Palette & PaletteRef validation and boundaries
        assert!(Palette::new(vec![]).is_err());
        assert!(Palette::new(vec![[0, 0, 0]; 257]).is_err());
        assert!(Palette::from_rgb(&[]).is_err());
        assert!(Palette::from_rgb_bytes(&[1, 2]).is_err());
        assert!(Palette::from_rgb_bytes(&[]).is_err());
        assert!(PaletteRef::new(&[]).is_err());
        assert!(PaletteRef::new(&[[0, 0, 0]; 257]).is_err());
        assert!(PaletteRef::from_rgb_bytes(&[1, 2, 3, 4]).is_err());

        for (count, expected_bits) in [
            (1usize, 1u8),
            (2, 1),
            (3, 2),
            (4, 2),
            (5, 4),
            (16, 4),
            (17, 8),
            (256, 8),
        ] {
            let entries = vec![[1, 2, 3]; count];
            let pal = Palette::from_rgb(&entries).unwrap();
            assert_eq!(pal.len(), count);
            assert_eq!(pal.min_bit_depth(), expected_bits);
            assert_eq!(pal.as_ref().min_bit_depth(), expected_bits);
            assert_eq!(pal.as_rgb_bytes().len(), count * 3);
            assert_eq!(pal.as_ref().as_rgb_bytes().len(), count * 3);
            assert_eq!(pal.entries().len(), count);
            assert_eq!(pal.as_ref().entries().len(), count);
            assert_eq!(pal.get(0), Some([1, 2, 3]));
            assert_eq!(pal.as_ref().get(0), Some([1, 2, 3]));
            if count < 256 {
                assert_eq!(pal.get(count as u8), None);
                assert_eq!(pal.as_ref().get(count as u8), None);
            }
            let raw_bytes = pal.as_rgb_bytes().to_vec();
            let from_bytes = Palette::from_rgb_bytes(&raw_bytes).unwrap();
            assert_eq!(from_bytes, pal);
            let pref = PaletteRef::from_rgb_bytes(&raw_bytes).unwrap();
            assert_eq!(pref.to_owned(), pal);
        }

        // RawFrameRef & RawFrame getters, builders, conversions, and validation
        assert!(RawFrameRef::new(0, 2, &[]).is_err());
        assert!(RawFrameRef::new(2, 0, &[]).is_err());
        assert!(RawFrameRef::new(2, 2, &[0, 1, 2]).is_err());

        let lpal = Palette::new(vec![[10, 20, 30], [40, 50, 60]]).unwrap();
        let raw_ref = RawFrameRef::new(2, 2, &[0, 1, 1, 0])
            .unwrap()
            .with_offset(1, 2)
            .with_delay(15)
            .with_disposal(DisposalMethod::Previous)
            .with_transparent_index(Some(1))
            .with_needs_user_input(true)
            .with_interlaced(true)
            .with_local_palette(lpal.as_ref());
        assert_eq!(raw_ref.index(), 0);
        assert_eq!(raw_ref.left(), 1);
        assert_eq!(raw_ref.top(), 2);
        assert_eq!(raw_ref.width(), 2);
        assert_eq!(raw_ref.height(), 2);
        assert_eq!(raw_ref.delay(), 15);
        assert_eq!(raw_ref.disposal(), DisposalMethod::Previous);
        assert_eq!(raw_ref.transparent_index(), Some(1));
        assert!(raw_ref.needs_user_input());
        assert!(raw_ref.interlaced());
        assert_eq!(raw_ref.local_palette(), Some(lpal.as_ref()));
        assert_eq!(raw_ref.indices(), &[0, 1, 1, 0]);

        let owned = raw_ref.to_owned();
        assert_eq!(owned.index(), 0);
        assert_eq!(owned.left(), 1);
        assert_eq!(owned.top(), 2);
        assert_eq!(owned.width(), 2);
        assert_eq!(owned.height(), 2);
        assert_eq!(owned.delay(), 15);
        assert_eq!(owned.disposal(), DisposalMethod::Previous);
        assert_eq!(owned.transparent_index(), Some(1));
        assert!(owned.needs_user_input());
        assert!(owned.interlaced());
        assert_eq!(owned.local_palette(), Some(lpal.as_ref()));
        assert_eq!(owned.indices(), &[0, 1, 1, 0]);
        let round_ref = owned.as_ref();
        assert_eq!(round_ref.left(), 1);
        assert_eq!(round_ref.top(), 2);
        assert_eq!(round_ref.disposal(), DisposalMethod::Previous);
        assert_eq!(round_ref.transparent_index(), Some(1));
        assert_eq!(owned.into_indices(), vec![0, 1, 1, 0]);

        // DisposalMethod raw conversions
        for raw in 0u8..=7 {
            let dm = DisposalMethod::from_raw(raw);
            let _ = dm.to_raw();
        }
    }

    #[test]
    fn frame_input_metadata_screen_and_encoded_gif_surface() {
        let pal = Palette::new(vec![[255, 0, 0], [0, 255, 0], [0, 0, 255]]).unwrap();

        // FrameInput constructors + errors + builders
        assert!(FrameInput::from_rgba(2, 2, 5, &[Rgba::BLACK; 3]).is_err());
        assert!(FrameInput::from_rgba_bytes(2, 2, 5, &[0u8; 12]).is_err());
        assert!(FrameInput::from_rgb_bytes(2, 2, 5, &[0u8; 9]).is_err());

        let rgba_bytes = [
            255u8, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 0, 0, 0, 255,
        ];
        let f_rgba = FrameInput::from_rgba_bytes(2, 2, 8, &rgba_bytes)
            .unwrap()
            .with_disposal(DisposalMethod::Background)
            .with_remap_palette(pal.as_ref());
        assert_eq!(f_rgba.width(), 2);
        assert_eq!(f_rgba.height(), 2);
        assert_eq!(f_rgba.delay(), 8);
        assert_eq!(f_rgba.disposal(), Some(DisposalMethod::Background));
        assert_eq!(f_rgba.remap_palette(), Some(pal.as_ref()));
        assert_eq!(f_rgba.pixels().width(), 2);

        let rgb_bytes = [255u8, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255];
        let f_rgb = FrameInput::from_rgb_bytes(2, 2, 6, &rgb_bytes).unwrap();
        assert_eq!(f_rgb.width(), 2);
        assert_eq!(f_rgb.height(), 2);
        assert_eq!(f_rgb.delay(), 6);
        assert_eq!(f_rgb.disposal(), None);
        assert_eq!(f_rgb.remap_palette(), None);

        // RawEncoderConfig getters + errors + RawEncoder Debug/streaming/error paths
        assert!(RawEncoderConfig::new(0, 2).is_err());
        assert!(RawEncoderConfig::new(2, 0).is_err());
        let raw_cfg = RawEncoderConfig::new(4, 4)
            .unwrap()
            .with_global_palette(pal.clone())
            .with_background_color_index(1)
            .with_pixel_aspect_ratio(49)
            .with_repeat(Repeat::Count(3))
            .with_comment("first")
            .with_comments(vec!["a".into(), "b".into()])
            .with_limits(Limits::default().with_max_frame_count(5));
        assert_eq!(raw_cfg.width(), 4);
        assert_eq!(raw_cfg.height(), 4);
        assert_eq!(raw_cfg.global_palette(), Some(pal.as_ref()));
        assert_eq!(raw_cfg.background_color_index(), 1);
        assert_eq!(raw_cfg.pixel_aspect_ratio(), 49);
        assert_eq!(raw_cfg.repeat(), Repeat::Count(3));
        assert_eq!(raw_cfg.comments().len(), 2);
        assert_eq!(raw_cfg.limits().max_frame_count(), Some(5));

        // 0-frame finish + Debug impl + cancelled finish
        let raw_enc_empty = RawEncoder::new(raw_cfg.clone()).unwrap();
        assert!(format!("{raw_enc_empty:?}").contains("RawEncoder"));
        assert_eq!(raw_enc_empty.frame_count(), 0);
        assert_eq!(raw_enc_empty.handed_out(), 0);
        let empty_gif = raw_enc_empty.finish(None).unwrap();
        assert_eq!(empty_gif.info().frame_count(), 0);

        struct AlwaysCancel;
        impl enough::Stop for AlwaysCancel {
            fn check(&self) -> Result<(), enough::StopReason> {
                Err(enough::StopReason::Cancelled)
            }
        }
        let cancelled = how_far::StopOnly::borrowed(&AlwaysCancel);
        let raw_enc_cancel = RawEncoder::new(raw_cfg.clone()).unwrap();
        assert!(matches!(
            raw_enc_cancel.finish(Some(&cancelled)).unwrap_err().error(),
            GifError::Cancelled(_)
        ));

        // Validation errors on RawEncoder::add_frame
        let mut raw_enc = RawEncoder::new(raw_cfg.clone()).unwrap();
        // Out of bounds offset
        let oob = RawFrameRef::new(4, 4, &[0u8; 16])
            .unwrap()
            .with_offset(2, 0);
        assert!(raw_enc.add_frame(oob, None).is_err());
        // Out of palette index
        let bad_idx = RawFrameRef::new(4, 4, &[5u8; 16]).unwrap();
        assert!(raw_enc.add_frame(bad_idx, None).is_err());
        // Out of palette transparent index
        let bad_tr = RawFrameRef::new(4, 4, &[0u8; 16])
            .unwrap()
            .with_transparent_index(Some(9));
        assert!(raw_enc.add_frame(bad_tr, None).is_err());
        // Missing palette when no GCT and no LCT
        let mut no_pal_enc = RawEncoder::new(RawEncoderConfig::new(2, 2).unwrap()).unwrap();
        let no_pal_frame = RawFrameRef::new(2, 2, &[0u8; 4]).unwrap();
        assert!(no_pal_enc.add_frame(no_pal_frame, None).is_err());

        // Streaming consume_output + pending_output + handed_out + EncodedGif/Metadata getters
        let good_frame = RawFrameRef::new(4, 4, &[0u8; 16]).unwrap().with_delay(10);
        raw_enc.add_frame(good_frame, None).unwrap();
        assert_eq!(raw_enc.frame_count(), 1);
        let pending_len = raw_enc.pending_output().len();
        assert!(pending_len > 0);
        let mut drained = Vec::new();
        raw_enc.take_output(&mut drained);
        assert_eq!(drained.len(), pending_len);
        assert_eq!(raw_enc.handed_out(), pending_len as u64);
        raw_enc.add_frame(good_frame, None).unwrap();
        let half = raw_enc.pending_output().len() / 2;
        raw_enc.consume_output(half);
        assert!(raw_enc.handed_out() >= pending_len as u64 + half as u64);

        // Full one-shot encode + decode to inspect EncodedGif, EncodedGifInfo, Metadata, ComposedFrame
        let encoded = encode_raw_gif(&raw_cfg, &[good_frame], None).unwrap();
        let info = encoded.info();
        assert_eq!(info.width(), 4);
        assert_eq!(info.height(), 4);
        assert_eq!(info.frame_count(), 1);
        assert!(info.has_global_palette());
        assert_eq!(info.repeat(), Repeat::Count(3));
        assert_eq!(info.total_duration_cs(), 10);
        let as_slice: &[u8] = encoded.as_ref();
        assert_eq!(as_slice, encoded.data());
        let bytes = encoded.into_vec();

        let decoded = decode_gif(&bytes).unwrap();
        let meta = decoded.metadata();
        assert_eq!(meta.width(), 4);
        assert_eq!(meta.height(), 4);
        assert_eq!(meta.frame_count(), 1);
        assert_eq!(meta.repeat(), Repeat::Count(3));
        assert_eq!(meta.background_color_index(), Some(1));
        assert_eq!(meta.background_color(), Some([0, 255, 0]));
        assert_eq!(meta.pixel_aspect_ratio_raw(), 49);
        assert!(meta.pixel_aspect_ratio().is_some());
        assert_eq!(meta.comments().len(), 2);
        assert!(meta.global_palette().is_some());

        let f0 = &decoded.frames()[0];
        assert_eq!(f0.index(), 0);
        assert_eq!(f0.width(), 4);
        assert_eq!(f0.height(), 4);
        assert_eq!(f0.delay(), 10);
        assert_eq!(f0.pixel_count(), 16);
        assert_eq!(f0.as_bytes().len(), 64);
        assert_eq!(f0.get_pixel(0, 0), Some(Rgba::rgb(255, 0, 0)));
        assert_eq!(f0.get_pixel(99, 0), None);
        assert!(f0.palette().is_some());
        let frames_owned = decoded.into_frames();
        assert_eq!(frames_owned.len(), 1);
        let pbuf = frames_owned.into_iter().next().unwrap().into_pixels();
        assert_eq!(pbuf.width(), 4);

        // GifEncoderConfig::from_metadata + all builders/getters
        let ecfg = GifEncoderConfig::from_metadata(&decode_gif(&bytes).unwrap().metadata().clone())
            .for_round_trip()
            .with_comment("extra")
            .with_comments(vec!["c1".into()])
            .with_background_color_index(2)
            .with_pixel_aspect_ratio(15)
            .with_repeat(Repeat::Infinite)
            .with_transparency(false)
            .with_quality(80)
            .with_dithering(0.25)
            .with_shared_palette(false)
            .with_max_buffer_frames(8)
            .with_max_buffer_bytes(64 * 1024)
            .with_palette_error_threshold(Some(12.0))
            .with_lossy_tolerance(4)
            .with_quantizer(QuantizerBackend::Zenquant)
            .with_quantizer_preference(vec![QuantizerBackend::Zenquant])
            .with_limits(Limits::default());
        assert_eq!(ecfg.repeat(), Repeat::Infinite);
        assert!(ecfg.global_palette().is_some());
        assert_eq!(ecfg.background_color_index(), 2);
        assert_eq!(ecfg.pixel_aspect_ratio(), 15);
        assert_eq!(ecfg.comments(), &["c1"]);
        assert!(!ecfg.use_transparency());
        assert_eq!(ecfg.quality(), 80);
        assert!((ecfg.dithering() - 0.25).abs() < 1e-6);
        assert!(!ecfg.shared_palette());
        assert_eq!(ecfg.max_buffer_frames(), 8);
        assert_eq!(ecfg.max_buffer_bytes(), 64 * 1024);
        assert_eq!(ecfg.quantizer(), Some(QuantizerBackend::Zenquant));
        assert_eq!(
            ecfg.quantizer_preference(),
            Some(&[QuantizerBackend::Zenquant][..])
        );
        assert_eq!(ecfg.palette_error_threshold(), Some(12.0));
        assert_eq!(ecfg.lossy_tolerance(), 4);
        let _ = ecfg.limits();
        let _ = GifEncoderConfig::default();

        // ScreenBuilder & Screen methods
        let mut screen = ScreenBuilder::new(4, 4)
            .with_global_palette(pal.clone())
            .with_background_index(1)
            .build(&Limits::default())
            .unwrap();
        assert_eq!(screen.width(), 4);
        assert_eq!(screen.height(), 4);
        assert_eq!(screen.background(), Rgba::TRANSPARENT);
        assert_eq!(screen.global_palette(), Some(pal.as_ref()));
        assert!(screen.memory_usage() >= 64);
        assert!(!screen.is_canvas_taken());
        assert_eq!(screen.pixels().len(), 16);
        let step = screen
            .process_frame_in_place(good_frame, &Limits::default())
            .unwrap();
        assert_eq!(step.index(), 0);
        assert_eq!(step.delay(), 10);
        screen.reset();
        let taken = screen
            .process_frame_take(good_frame, &Limits::default())
            .unwrap();
        assert_eq!(taken.width(), 4);
        assert!(screen.is_canvas_taken());
        assert!(matches!(
            screen
                .process_frame(good_frame, &Limits::default())
                .unwrap_err()
                .error(),
            GifError::InvalidDecoderState { .. }
        ));

        let _screen_direct = Screen::new(2, 2, Some(pal), Some(0), &Limits::default()).unwrap();

        // Limits max_animation_ms & max_frame_count enforcement on RawEncoder
        let lim_frames = RawEncoderConfig::new(2, 2)
            .unwrap()
            .with_global_palette(Palette::new(vec![[0, 0, 0], [255, 255, 255]]).unwrap())
            .with_limits(Limits::default().with_max_frame_count(1));
        let mut enc_lf = RawEncoder::new(lim_frames).unwrap();
        let f2 = RawFrameRef::new(2, 2, &[0, 1, 1, 0])
            .unwrap()
            .with_delay(10);
        enc_lf.add_frame(f2, None).unwrap();
        assert!(matches!(
            enc_lf.add_frame(f2, None).unwrap_err().error(),
            GifError::TooManyFrames { .. }
        ));

        let lim_anim = RawEncoderConfig::new(2, 2)
            .unwrap()
            .with_global_palette(Palette::new(vec![[0, 0, 0], [255, 255, 255]]).unwrap())
            .with_limits(Limits::default().with_max_animation_ms(50));
        let mut enc_la = RawEncoder::new(lim_anim).unwrap();
        let f_long = RawFrameRef::new(2, 2, &[0, 1, 1, 0])
            .unwrap()
            .with_delay(10);
        assert!(matches!(
            enc_la.add_frame(f_long, None).unwrap_err().error(),
            GifError::AnimationTooLong { .. }
        ));
    }

    #[cfg(feature = "std")]
    #[test]
    fn decoder_with_next_frame_ref() {
        use std::io::Cursor;
        use zengif::Decoder;

        let pal = Palette::new(vec![[255, 0, 0], [0, 0, 255]]).unwrap();
        let cfg = RawEncoderConfig::new(2, 2)
            .unwrap()
            .with_global_palette(pal);
        let f = RawFrameRef::new(2, 2, &[0, 1, 1, 0]).unwrap().with_delay(7);
        let gif = encode_raw_gif(&cfg, &[f], None).unwrap();

        let mut dec = Decoder::new(Cursor::new(gif.data()), Limits::default(), None).unwrap();
        let seen = dec
            .with_next_frame(None, |frame_ref| {
                assert_eq!(frame_ref.index(), 0);
                assert_eq!(frame_ref.width(), 2);
                assert_eq!(frame_ref.height(), 2);
                assert_eq!(frame_ref.delay(), 7);
                assert_eq!(frame_ref.as_rgba().len(), 4);
                assert_eq!(frame_ref.as_bytes().len(), 16);
                assert_eq!(frame_ref.pixels().width(), 2);
                frame_ref.as_rgba()[0]
            })
            .unwrap();
        assert_eq!(seen, Some(Rgba::rgb(255, 0, 0)));
    }

    #[test]
    fn quantize_and_heuristics_surface() {
        let pal = Palette::new(vec![[255, 0, 0], [0, 0, 255]]).unwrap();

        // QuantizedFrame validation & getters
        assert!(QuantizedFrame::new(pal.clone(), vec![0, 1], Some(2)).is_err());
        let qf = QuantizedFrame::new(pal.clone(), vec![0, 1, 1, 0], Some(1)).unwrap();
        assert_eq!(qf.palette(), pal.as_ref());
        assert_eq!(qf.indices(), &[0, 1, 1, 0]);
        assert_eq!(qf.transparent_index(), Some(1));
        assert_eq!(qf.into_palette(), pal);

        // QuantizeConfig builders & getters
        let qcfg_def = QuantizeConfig::default();
        let qcfg_rt = QuantizeConfig::for_round_trip();
        assert_eq!(qcfg_rt.dithering(), 0.0);
        let qcfg = QuantizeConfig::new()
            .with_quality(90)
            .with_dithering(0.4)
            .with_background(false)
            .with_max_palette_frames(Some(4));
        assert_eq!(qcfg.quality(), 90);
        assert!((qcfg.dithering() - 0.4).abs() < 1e-6);
        assert!(!qcfg.use_background());
        assert_eq!(qcfg.max_palette_frames(), Some(4));
        let _ = qcfg_def.quality();

        // QuantizerBackend queries
        let all = [
            QuantizerBackend::Zenquant,
            QuantizerBackend::Imagequant,
            QuantizerBackend::Quantizr,
            QuantizerBackend::ColorQuant,
        ];
        for b in all {
            assert_eq!(b.create_quantizer().is_some(), b.is_available());
        }
        assert_eq!(QuantizerBackend::first_available(&[]), None);
        let _ = QuantizerBackend::first_available(&all);

        // Custom minimal Quantizer exercises default build_shared_palette, reset_temporal,
        // quantize_with_background, EncodeRequest::with_quantizer, and RGB8 view conversion.
        struct StubQuantizer;
        impl Quantizer for StubQuantizer {
            fn name(&self) -> &str {
                "stub"
            }

            fn quantize(
                &self,
                view: zenpixels::PixelView<'_>,
                _config: &QuantizeConfig,
                _pulse: Option<&dyn how_far::Pulse>,
            ) -> zengif::Result<QuantizedFrame> {
                let n = view.width() as usize * view.height() as usize;
                let pal = Palette::new(vec![[255, 0, 0], [0, 255, 0]]).unwrap();
                QuantizedFrame::new(pal, vec![0u8; n], None)
            }
        }

        let stub = StubQuantizer;
        assert_eq!(stub.name(), "stub");
        let rgb_bytes = [255u8, 0, 0, 0, 255, 0, 255, 0, 0, 0, 255, 0];
        let f_rgb = FrameInput::from_rgb_bytes(2, 2, 10, &rgb_bytes).unwrap();
        assert!(
            stub.build_shared_palette(&[f_rgb.pixels()], &qcfg, None)
                .is_err()
        );
        let qbg = stub
            .quantize_with_background(f_rgb.pixels(), Some(f_rgb.pixels()), &qcfg, None)
            .unwrap();
        assert_eq!(qbg.indices().len(), 4);

        let ecfg = GifEncoderConfig::new().with_shared_palette(false);
        let out_single = ecfg
            .encode_request()
            .with_quantizer(&stub)
            .encode_frame(f_rgb.clone())
            .unwrap();
        assert_eq!(out_single.info().frame_count(), 1);
        let out_multi = EncodeRequest::new(&ecfg)
            .with_limits(&Limits::default())
            .with_quantizer(&stub)
            .encode_frames(&[f_rgb.clone(), f_rgb])
            .unwrap();
        assert_eq!(out_multi.info().frame_count(), 2);
        assert!(
            EncodeRequest::new(&ecfg)
                .with_quantizer(&stub)
                .encode_frames(&[])
                .is_err()
        );

        // Heuristics coverage
        assert!(heuristics::estimate_decode(64, 64, 10).is_some());
        assert!(heuristics::estimate_decode_streaming(64, 64).is_some());
        assert!(heuristics::estimate_decode_streaming(u32::MAX, u32::MAX).is_none());
        assert!(
            heuristics::estimate_encode(64, 64, 10, Some(QuantizerBackend::Zenquant)).is_some()
        );
        assert!(
            heuristics::estimate_encode_shared_palette(
                64,
                64,
                10,
                Some(QuantizerBackend::Zenquant)
            )
            .is_some()
        );
        assert!(heuristics::estimate_encode_shared_palette(u32::MAX, u32::MAX, 10, None).is_none());
        assert!(
            heuristics::estimate_encode_streaming(64, 64, Some(QuantizerBackend::Zenquant))
                .is_some()
        );
        assert!(heuristics::estimate_encode_streaming(u32::MAX, u32::MAX, None).is_none());
    }

    #[cfg(feature = "zenquant")]
    #[test]
    fn zenquant_quantizer_surface_and_binary_alpha() {
        use zengif::ZenquantQuantizer;

        let zq_def = ZenquantQuantizer::default();
        assert_eq!(zq_def.name(), "zenquant");
        let zq = ZenquantQuantizer::new()
            .with_max_colors(16)
            .with_sample_cap(Some(256));
        assert_eq!(zq.name(), "zenquant");

        // Semi-transparent pixels exercise binary alpha snapping & shared-palette remapper
        let mut px1 = vec![Rgba::new(200, 40, 20, 255); 16];
        px1[0] = Rgba::new(10, 20, 30, 50); // snaps transparent
        px1[1] = Rgba::new(10, 200, 30, 200); // snaps opaque
        let mut px2 = px1.clone();
        px2[2] = Rgba::new(30, 40, 220, 255);

        let f1 = FrameInput::from_rgba(4, 4, 10, &px1).unwrap();
        let f2 = FrameInput::from_rgba(4, 4, 10, &px2).unwrap();
        let qcfg = QuantizeConfig::new().with_quality(80);

        let q1 = zq.quantize(f1.pixels(), &qcfg, None).unwrap();
        assert!(q1.transparent_index().is_some());
        assert_eq!(q1.indices().len(), 16);

        let mut remapper = zq
            .build_shared_palette(&[f1.pixels(), f2.pixels()], &qcfg, None)
            .unwrap();
        assert!(remapper.transparent_index().is_some());
        let r1 = remapper.remap(f1.pixels(), None, &qcfg, None).unwrap();
        let r2 = remapper
            .remap(f2.pixels(), Some(f1.pixels()), &qcfg, None)
            .unwrap();
        remapper.reset_temporal();
        let r3 = remapper.remap(f2.pixels(), None, &qcfg, None).unwrap();
        assert_eq!(r1.indices().len(), 16);
        assert_eq!(r2.indices().len(), 16);
        assert_eq!(r3.indices().len(), 16);
    }
}
