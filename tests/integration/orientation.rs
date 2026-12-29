use std::borrow::Cow;

use zencodec::animation::FrameDuration;
use zencodec::decode::{
    AnimationFrameDecoder, Decode, DecodeJob, DecodeRowSink, DecoderConfig, Event, Input, RowStrip,
    SinkError, StreamingDecode,
};
use zencodec::{Orientation, OrientationHint};
use zengif::{EncodeRequest, EncoderConfig, FrameInput, GifDecoderConfig, Palette, Rgba};
use zenpixels::{PixelBuf, PixelFormat, PixelView, PixelViewMut};

const COLORS: [[u8; 3]; 6] = [
    [11, 22, 33],
    [44, 55, 66],
    [77, 88, 99],
    [101, 102, 103],
    [110, 120, 130],
    [140, 150, 160],
];

// Expected row-major source indices for the asymmetric 3×2 raster:
// 0 1 2
// 3 4 5
const CASES: [(Orientation, (u32, u32), [usize; 6]); 8] = [
    (Orientation::Identity, (3, 2), [0, 1, 2, 3, 4, 5]),
    (Orientation::FlipH, (3, 2), [2, 1, 0, 5, 4, 3]),
    (Orientation::Rotate180, (3, 2), [5, 4, 3, 2, 1, 0]),
    (Orientation::FlipV, (3, 2), [3, 4, 5, 0, 1, 2]),
    (Orientation::Transpose, (2, 3), [0, 3, 1, 4, 2, 5]),
    (Orientation::Rotate90, (2, 3), [3, 0, 4, 1, 5, 2]),
    (Orientation::Transverse, (2, 3), [5, 2, 4, 1, 3, 0]),
    (Orientation::Rotate270, (2, 3), [2, 5, 1, 4, 0, 3]),
];

fn animation() -> Vec<u8> {
    let pixels: Vec<_> = COLORS
        .into_iter()
        .map(|[r, g, b]| Rgba::rgb(r, g, b))
        .collect();
    let palette = Palette::new(COLORS.to_vec()).unwrap();
    let reverse: Vec<_> = pixels.iter().copied().rev().collect();
    let cfg = EncoderConfig::new();
    EncodeRequest::new(&cfg)
        .encode_frames(&[
            FrameInput::from_rgba(3, 2, 7, &pixels)
                .unwrap()
                .with_remap_palette(palette.as_ref()),
            FrameInput::from_rgba(3, 2, 11, &reverse)
                .unwrap()
                .with_remap_palette(palette.as_ref()),
        ])
        .unwrap()
        .into_vec()
}

fn assert_pixels(
    pixels: PixelView<'_>,
    dimensions: (u32, u32),
    format: &PixelFormat,
    order: [usize; 6],
    reverse: bool,
) {
    assert_eq!((pixels.width(), pixels.height()), dimensions);
    assert_eq!(pixels.format(), format);
    let mut expected = Vec::new();
    for index in order {
        let [r, g, b] = COLORS[if reverse { 5 - index } else { index }];
        if *format == PixelFormat::RGB8_SRGB {
            expected.extend([r, g, b]);
        } else if *format == PixelFormat::BGRA8_SRGB {
            expected.extend([b, g, r, 255]);
        } else {
            assert_eq!(*format, PixelFormat::RGBA8_SRGB);
            expected.extend([r, g, b, 255]);
        }
    }
    assert_eq!(pixels.as_contiguous_bytes().unwrap(), expected);
}

#[derive(Default)]
struct CanvasSink(Option<PixelBuf>);

impl DecodeRowSink for CanvasSink {
    fn begin(&mut self, width: u32, height: u32, format: PixelFormat) -> Result<(), SinkError> {
        assert!(self.0.is_none());
        self.0 = Some(PixelBuf::new_raw_zeroed(width, height, format).unwrap());
        Ok(())
    }

    fn provide_next_buffer(
        &mut self,
        strip: RowStrip,
        format: &PixelFormat,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        let buffer = self.0.as_mut().unwrap();
        assert_eq!(
            (strip.y, strip.width, strip.height),
            (0, buffer.width(), buffer.height())
        );
        assert_eq!(format, buffer.format());
        Ok(buffer.as_view_mut())
    }
}

#[test]
fn still_orientation_agrees_across_probe_decode_and_row_paths() {
    let data = animation();
    let format = PixelFormat::RGBA8_SRGB;
    for (orientation, dimensions, order) in CASES {
        let job = || {
            GifDecoderConfig::new()
                .job()
                .with_orientation(OrientationHint::ExactTransform(orientation))
        };
        let probe = job().probe(&data).unwrap();
        assert_eq!((probe.width, probe.height), dimensions);
        let probe_full = job().probe_full(&data).unwrap();
        assert_eq!((probe_full.width, probe_full.height), dimensions);
        let info = job().output_info(&data).unwrap();
        assert_eq!((info.width, info.height), dimensions);
        assert_eq!(info.orientation_applied, orientation);

        let decoded = job()
            .decoder(Cow::Borrowed(&data), &[])
            .unwrap()
            .decode()
            .unwrap();
        assert_eq!(decoded.info().orientation, Orientation::Identity);
        assert_pixels(decoded.pixels(), dimensions, &format, order, false);

        let mut rows = GifDecoderConfig::new()
            .job()
            .with_orientation(OrientationHint::CorrectAndTransform(orientation))
            .streaming_decoder(Cow::Borrowed(&data), &[])
            .unwrap();
        let (y, pixels) = rows.next_batch().unwrap().unwrap();
        assert_eq!(y, 0);
        assert_pixels(pixels, dimensions, &format, order, false);
        assert!(rows.next_batch().unwrap().is_none());

        let mut incremental = job().dyn_incremental_decoder(&[]).unwrap();
        let mut sink = CanvasSink::default();
        let mut offset = 0;
        let mut done = None;
        for _ in 0..data.len() + 4 {
            let end = (offset + 3).min(data.len());
            let input =
                Input::new(offset as u64, &data[offset..end]).with_total_len(data.len() as u64);
            let progress = incremental.step(input, &mut sink, None).unwrap();
            offset += progress.consumed;
            if let Event::Metadata(_) = progress.event {
                let header = incremental.info().unwrap();
                assert_eq!((header.width, header.height), dimensions);
            }
            if let Event::Done(output) = progress.event {
                done = Some(output);
                break;
            }
        }
        let done = done.expect("incremental decode finishes");
        assert_eq!((done.width, done.height), dimensions);
        assert_eq!(done.orientation_applied, orientation);
        assert_pixels(sink.0.unwrap().as_view(), dimensions, &format, order, false);
    }
}

#[test]
fn animation_orientation_agrees_on_successive_borrowed_owned_and_sink_frames() {
    let data = animation();
    for (orientation, dimensions, order) in CASES {
        for format in [
            PixelFormat::RGBA8_SRGB,
            PixelFormat::RGB8_SRGB,
            PixelFormat::BGRA8_SRGB,
        ] {
            let decoder = || {
                GifDecoderConfig::new()
                    .job()
                    .with_orientation(OrientationHint::ExactTransform(orientation))
                    .animation_frame_decoder(Cow::Borrowed(&data), core::slice::from_ref(&format))
                    .unwrap()
            };
            let mut borrowed = decoder();
            let mut owned = decoder();
            let mut pushed = decoder();
            assert_eq!((borrowed.info().width, borrowed.info().height), dimensions);
            for (index, delay) in [70, 110].into_iter().enumerate() {
                let duration = FrameDuration::from_millis(delay);
                let borrowed = borrowed.render_next_frame(None).unwrap().unwrap();
                let owned = owned.render_next_frame_owned(None).unwrap().unwrap();
                assert_eq!(
                    (borrowed.frame_index(), borrowed.duration()),
                    (index as u32, duration)
                );
                assert_eq!(
                    (owned.frame_index(), owned.duration()),
                    (index as u32, duration)
                );
                assert_pixels(
                    borrowed.pixels().clone(),
                    dimensions,
                    &format,
                    order,
                    index == 1,
                );
                assert_pixels(owned.pixels(), dimensions, &format, order, index == 1);

                let mut sink = CanvasSink::default();
                let output = pushed
                    .render_next_frame_to_sink(None, &mut sink)
                    .unwrap()
                    .unwrap();
                assert_eq!((output.width, output.height), dimensions);
                assert_eq!(output.orientation_applied, orientation);
                let frame = output.frame.unwrap();
                assert_eq!(
                    (frame.frame_index, frame.duration),
                    (index as u32, duration)
                );
                assert_pixels(
                    sink.0.unwrap().as_view(),
                    dimensions,
                    &format,
                    order,
                    index == 1,
                );
            }
            assert!(borrowed.render_next_frame(None).unwrap().is_none());
            assert!(owned.render_next_frame_owned(None).unwrap().is_none());
            assert!(
                pushed
                    .render_next_frame_to_sink(None, &mut CanvasSink::default())
                    .unwrap()
                    .is_none()
            );
        }
    }
}
