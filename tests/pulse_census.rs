//! Poll census: how often each zencodec operation polls the job's
//! cancellation, and which of those polls, timing out once, end the operation
//! with the timeout. One line per operation, for comparing revisions
//! (`just pulse-census`). It asserts only that the operations that must poll
//! do.
#![cfg(all(
    feature = "std",
    any(
        feature = "zenquant",
        feature = "__quantette",
        feature = "quantizr",
        feature = "imagequant",
        feature = "color_quant"
    )
))]
use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use enough::{Stop, StopReason};
use zencodec::animation::FrameDuration;
use zencodec::decode::{AnimationFrameDecoder, Decode, DecodeJob, DecodeRowSink, DecoderConfig};
use zencodec::encode::{AnimationFrameEncoder, EncodeJob, Encoder, EncoderConfig};
use zencodec::how_far::StopOnly;
use zencodec::{At, CodecError, ErrorCategory, SharedPulse};
use zengif::{GifDecoderConfig, GifEncoderConfig};
use zenpixels::{PixelBuf, PixelFormat, PixelViewMut};

/// Three 17x13 frames.
fn animation() -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut encoder = gif::Encoder::new(&mut bytes, 17, 13, &[0, 0, 0, 255, 255, 255]).unwrap();
        for value in [0, 1, 0] {
            let frame = gif::Frame {
                width: 17,
                height: 13,
                delay: 1,
                buffer: Cow::Owned(vec![value; 17 * 13]),
                ..gif::Frame::default()
            };
            encoder.write_frame(&frame).unwrap();
        }
    }
    bytes
}

/// Opaque 16x16 RGBA with enough colors to quantize.
fn frame() -> PixelBuf {
    let bytes = (0..16 * 16u32)
        .flat_map(|i| [(i * 37) as u8, (i * 113 + i / 5) as u8, (i * 67) as u8, 255])
        .collect();
    PixelBuf::from_bytes(bytes, 16, 16, PixelFormat::RGBA8_SRGB).unwrap()
}

/// Counts its polls; poll number `at` reports a timeout, once.
struct Polls {
    seen: Arc<AtomicUsize>,
    at: usize,
}

impl Stop for Polls {
    fn check(&self) -> Result<(), StopReason> {
        if self.seen.fetch_add(1, Ordering::Relaxed) == self.at {
            Err(StopReason::TimedOut)
        } else {
            Ok(())
        }
    }
}

/// Collects decoded rows.
#[derive(Default)]
struct Rows {
    buf: Vec<u8>,
}

impl DecodeRowSink for Rows {
    fn provide_next_buffer(
        &mut self,
        strip: zencodec::decode::RowStrip,
        pixel_format: &PixelFormat,
    ) -> Result<PixelViewMut<'_>, zencodec::decode::SinkError> {
        let stride = strip.width as usize * pixel_format.layout().bytes_per_pixel();
        self.buf.resize(strip.height as usize * stride, 0);
        Ok(PixelViewMut::new(
            &mut self.buf,
            strip.width,
            strip.height,
            stride,
            pixel_format.clone(),
        )
        .unwrap())
    }
}

type Run<'a> = &'a dyn Fn(SharedPulse) -> Result<(), At<CodecError>>;

/// Print one census line per operation: its polls, and for each poll that
/// did not end the operation with the timeout, what happened instead.
fn census(ops: &[(&str, bool, Run<'_>)]) {
    for (what, must_poll, run) in ops {
        let seen = Arc::new(AtomicUsize::new(0));
        let pulse = |at| {
            SharedPulse::new(StopOnly::new(Polls {
                seen: seen.clone(),
                at,
            }))
        };
        run(pulse(usize::MAX)).unwrap_or_else(|error| panic!("{what}: {error}"));
        let polls = seen.load(Ordering::Relaxed);
        let mut missed = Vec::new();
        for at in 0..polls {
            seen.store(0, Ordering::Relaxed);
            match run(pulse(at)) {
                Err(error)
                    if error.error().category() == ErrorCategory::Stopped(StopReason::TimedOut) => {
                }
                Err(error) => missed.push(format!("{at}:{:?}", error.error().category())),
                Ok(()) => missed.push(format!("{at}:ok")),
            }
        }
        println!(
            "census\t{what}\tpolls={polls}\tsurfaced={}\tmissed=[{}]",
            polls - missed.len(),
            missed.join(" ")
        );
        assert!(!must_poll || polls > 0, "{what}: never polled");
    }
}

#[test]
fn decode_poll_census() {
    let data = animation();
    let job = |pulse| GifDecoderConfig::new().job().with_pulse(pulse);
    census(&[
        ("probe", true, &|t| job(t).probe(&data).map(drop)),
        ("probe_full", true, &|t| job(t).probe_full(&data).map(drop)),
        ("output_info", true, &|t| {
            job(t).output_info(&data).map(drop)
        }),
        ("decode", true, &|t| {
            job(t)
                .decoder(Cow::Borrowed(&data), &[])?
                .decode()
                .map(drop)
        }),
        ("push_decoder", true, &|t| {
            job(t)
                .push_decoder(Cow::Borrowed(&data), &mut Rows::default(), &[])
                .map(drop)
        }),
        ("streaming_decoder", true, &|t| {
            job(t)
                .streaming_decoder(Cow::Borrowed(&data), &[])
                .map(drop)
        }),
        ("render_next_frame", true, &|t| {
            let mut decoder = job(t).animation_frame_decoder(Cow::Borrowed(&data), &[])?;
            while decoder.render_next_frame(None)?.is_some() {}
            Ok(())
        }),
        ("render_next_frame_owned", true, &|t| {
            let mut decoder = job(t).animation_frame_decoder(Cow::Borrowed(&data), &[])?;
            while decoder.render_next_frame_owned(None)?.is_some() {}
            Ok(())
        }),
        ("render_next_frame_to_sink", true, &|t| {
            let mut decoder = job(t).animation_frame_decoder(Cow::Borrowed(&data), &[])?;
            while decoder
                .render_next_frame_to_sink(None, &mut Rows::default())?
                .is_some()
            {}
            Ok(())
        }),
        #[cfg(feature = "inventory")]
        ("inventory", true, &|t| job(t).inventory(&data).map(drop)),
    ]);
}

#[test]
fn output_info_keeps_a_one_shot_timeout() {
    let data = animation();
    let stop = Polls {
        seen: Arc::new(AtomicUsize::new(0)),
        at: 0,
    };
    let error = GifDecoderConfig::new()
        .job()
        .with_pulse(SharedPulse::new(StopOnly::new(stop)))
        .output_info(&data)
        .unwrap_err();
    assert_eq!(
        error.error().category(),
        ErrorCategory::Stopped(StopReason::TimedOut)
    );
}

#[test]
fn encode_poll_census() {
    let frame = frame();
    let job = |pulse, shared| {
        GifEncoderConfig::new()
            .with_shared_palette(shared)
            .job()
            .with_pulse(pulse)
    };
    let animate = |token, shared| -> Result<(), At<CodecError>> {
        let mut encoder = job(token, shared).animation_frame_encoder()?;
        encoder.push_frame(
            frame.as_view(),
            zencodec::animation::FrameDuration::from_millis(10),
            None,
        )?;
        encoder.push_frame_exact(frame.as_view(), FrameDuration::new(2, 100).unwrap(), None)?;
        encoder.push_frame(frame.as_view(), FrameDuration::new(1, 30).unwrap(), None)?;
        encoder.finish(None).map(drop)
    };
    census(&[
        ("still encode", true, &|t| {
            job(t, false).encoder()?.encode(frame.as_view()).map(drop)
        }),
        ("animation", true, &|t| animate(t, false)),
        ("shared-palette animation", true, &|t| animate(t, true)),
    ]);
}
