//! GIF encoding: wire-level [`RawEncoder`] and high-level quantizing [`Encoder`].

use alloc::vec::Vec;
use how_far::Pulse;
use whereat::at;

use crate::error::{GifError, Result};
use crate::types::{DisposalMethod, EncodedGif, FrameInput, Palette, is_gif_transparent};

mod config;
mod encoder;
mod fingerprint;
#[cfg(feature = "__expert")]
pub mod internal_params;
mod palette;
mod raw;
mod request;

pub use config::{EncoderConfig, GifEncoderConfig};
pub use encoder::Encoder;
#[cfg(feature = "std")]
pub(crate) use fingerprint::resolved_fingerprint;
pub(crate) use fingerprint::{normalized_float_bits, quantizer_uses_dithering};
#[cfg(feature = "__expert")]
pub use internal_params::InternalParams;
pub use raw::{RawEncoder, RawEncoderConfig, encode_raw_gif};
pub use request::EncodeRequest;

/// Internal prepared frame ready for disposal adjustment and emission via [`RawEncoder`].
pub(crate) struct PreparedFrame {
    pub(crate) left: u16,
    pub(crate) top: u16,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) delay: u16,
    pub(crate) disposal: DisposalMethod,
    pub(crate) transparent: Option<u8>,
    pub(crate) local_palette: Option<Palette>,
    pub(crate) indices: Vec<u8>,
}

/// Whether the next display can expose pixels retained from this canvas.
pub(crate) fn needs_canvas_clear(
    previous: &[crate::Rgba],
    next: &[crate::Rgba],
    pulse: &dyn Pulse,
) -> Result<bool> {
    for (a, b) in previous.chunks(4096).zip(next.chunks(4096)) {
        pulse.check().map_err(|r| at!(GifError::Cancelled(r)))?;
        if a.iter()
            .zip(b)
            .any(|(old, new)| !is_gif_transparent(old.a) && is_gif_transparent(new.a))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Background disposal is transparent only if this frame declares transparency.
/// Reserve an unused palette index even for an entirely opaque display. When
/// every index is used, merge the least-used color into its nearest RGB entry;
/// GIF cannot express 256 opaque colors plus a transparent disposal index.
pub(crate) fn clear_disposal(
    frame: &mut PreparedFrame,
    global_palette: &[u8],
    pulse: &dyn Pulse,
) -> Result<()> {
    frame.disposal = DisposalMethod::Background;
    if frame.transparent.is_some() {
        return Ok(());
    }
    let palette = frame
        .local_palette
        .as_ref()
        .map_or(global_palette, Palette::as_rgb_bytes);
    if palette.is_empty() || !palette.len().is_multiple_of(3) || palette.len() > 768 {
        return Err(at!(GifError::InvalidEncoderState {
            message: "invalid palette for transparent disposal",
        }));
    }
    let mut used = [0usize; 256];
    for chunk in frame.indices.chunks(4096) {
        pulse.check().map_err(|r| at!(GifError::Cancelled(r)))?;
        for &index in chunk {
            used[usize::from(index)] += 1;
        }
    }
    let slot = if let Some(index) = used.iter().position(|&n| n == 0) {
        index
    } else {
        let index = used.iter().enumerate().min_by_key(|&(_, n)| n).unwrap().0;
        let rgb = &palette[3 * index..3 * index + 3];
        let nearest = palette
            .as_chunks::<3>()
            .0
            .iter()
            .enumerate()
            .filter(|&(i, _)| i != index)
            .min_by_key(|&(_, other)| {
                rgb.iter()
                    .zip(other)
                    .map(|(&a, &b)| {
                        let delta = i32::from(a) - i32::from(b);
                        delta * delta
                    })
                    .sum::<i32>()
            })
            .unwrap()
            .0;
        for chunk in frame.indices.chunks_mut(4096) {
            pulse.check().map_err(|r| at!(GifError::Cancelled(r)))?;
            for value in chunk {
                if usize::from(*value) == index {
                    *value = nearest as u8;
                }
            }
        }
        index
    };
    if slot >= palette.len() / 3 {
        let mut local = palette.to_vec();
        local.resize((slot + 1) * 3, 0);
        frame.local_palette = Some(Palette::from_rgb_bytes(&local)?);
    }
    frame.transparent = Some(slot as u8);
    Ok(())
}

/// Tier-1 one-shot GIF encode shortcut with default configuration and limits.
pub fn encode_gif(frames: &[FrameInput<'_>]) -> Result<EncodedGif> {
    let config = GifEncoderConfig::new();
    EncodeRequest::new(&config).encode_frames(frames)
}

#[cfg(test)]
mod tests {
    use super::config::default_buffer_frames;
    use super::palette::{compute_frame_diff, compute_remap_rmse};
    use super::*;
    #[cfg(any(
        feature = "zenquant",
        feature = "__quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    use crate::limits::Limits;
    use crate::types::{Palette, Repeat, Rgba};

    fn make_red_pixels(width: u16, height: u16) -> Vec<Rgba> {
        vec![Rgba::rgb(255, 0, 0); usize::from(width) * usize::from(height)]
    }

    #[test]
    #[cfg(any(
        feature = "zenquant",
        feature = "__quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    fn encode_single_frame() {
        let config = EncoderConfig::new().with_repeat(Repeat::Once);
        let px = make_red_pixels(2, 2);
        let frame = FrameInput::from_rgba(2, 2, 10, &px).unwrap();
        let mut encoder = Encoder::new(2, 2, config).unwrap();
        encoder.add_frame(frame, None).unwrap();
        let output = encoder.finish(None).unwrap();
        assert!(output.data().len() > 10);
        assert_eq!(&output.data()[0..6], b"GIF89a");
        assert_eq!(output.info().frame_count(), 1);
    }

    #[test]
    #[cfg(any(
        feature = "zenquant",
        feature = "__quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    fn encode_multiple_frames() {
        let config = EncoderConfig::new().with_repeat(Repeat::Infinite);
        let px = make_red_pixels(2, 2);
        let mut encoder = Encoder::new(2, 2, config).unwrap();
        for _ in 0..3 {
            encoder
                .add_frame(FrameInput::from_rgba(2, 2, 10, &px).unwrap(), None)
                .unwrap();
        }
        let output = encoder.finish(None).unwrap();
        assert!(output.data().len() > 50);
        assert_eq!(output.info().frame_count(), 3);
    }

    #[test]
    fn encode_dimension_mismatch() {
        let config = EncoderConfig::new();
        let mut encoder = Encoder::new(4, 4, config).unwrap();
        let px = make_red_pixels(2, 2);
        let frame = FrameInput::from_rgba(2, 2, 10, &px).unwrap();
        assert!(encoder.add_frame(frame, None).is_err());
    }

    #[test]
    #[cfg(any(
        feature = "zenquant",
        feature = "__quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    fn encode_convenience_function() {
        let px = make_red_pixels(2, 2);
        let frames = [
            FrameInput::from_rgba(2, 2, 10, &px).unwrap(),
            FrameInput::from_rgba(2, 2, 10, &px).unwrap(),
        ];
        let output = encode_gif(&frames).unwrap();
        assert!(output.data().len() > 10);
        assert_eq!(&output.data()[0..6], b"GIF89a");
    }

    #[test]
    #[cfg(any(
        feature = "zenquant",
        feature = "__quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    fn encode_with_limits() {
        let config = EncoderConfig::new().with_limits(Limits::default().with_max_frame_count(1));
        let px = make_red_pixels(2, 2);
        let mut encoder = Encoder::new(2, 2, config).unwrap();
        encoder
            .add_frame(FrameInput::from_rgba(2, 2, 10, &px).unwrap(), None)
            .unwrap();
        assert!(
            encoder
                .add_frame(FrameInput::from_rgba(2, 2, 10, &px).unwrap(), None)
                .is_err()
        );
    }

    #[test]
    fn frame_diff_finds_changed_region() {
        let prev = vec![Rgba::rgb(0, 0, 0); 100];
        let mut curr = prev.clone();
        curr[4 * 10 + 3] = Rgba::rgb(255, 0, 0);
        curr[4 * 10 + 4] = Rgba::rgb(255, 0, 0);
        curr[5 * 10 + 3] = Rgba::rgb(255, 0, 0);
        curr[5 * 10 + 4] = Rgba::rgb(255, 0, 0);

        let diff = compute_frame_diff(&curr, &prev, 10, 10).unwrap();
        assert_eq!((diff.left, diff.top, diff.width, diff.height), (3, 4, 2, 2));
        assert_eq!(diff.pixels.len(), 4);
        assert!(diff.pixels.iter().all(|&p| p == Rgba::rgb(255, 0, 0)));
    }

    #[test]
    fn frame_diff_marks_unchanged_as_transparent() {
        let prev = vec![Rgba::rgb(0, 0, 0); 100];
        let mut curr = prev.clone();
        curr[0] = Rgba::rgb(255, 0, 0);
        curr[2] = Rgba::rgb(255, 0, 0);
        curr[20] = Rgba::rgb(255, 0, 0);
        curr[22] = Rgba::rgb(255, 0, 0);

        let diff = compute_frame_diff(&curr, &prev, 10, 10).unwrap();
        assert_eq!((diff.left, diff.top, diff.width, diff.height), (0, 0, 3, 3));
        assert_eq!(diff.pixels[0], Rgba::rgb(255, 0, 0));
        assert_eq!(diff.pixels[1], Rgba::TRANSPARENT);
        assert_eq!(diff.pixels[2], Rgba::rgb(255, 0, 0));
        assert_eq!(diff.pixels[3], Rgba::TRANSPARENT);
        assert_eq!(diff.pixels[4], Rgba::TRANSPARENT);
        assert_eq!(diff.pixels[5], Rgba::TRANSPARENT);
        assert_eq!(diff.pixels[6], Rgba::rgb(255, 0, 0));
        assert_eq!(diff.pixels[7], Rgba::TRANSPARENT);
        assert_eq!(diff.pixels[8], Rgba::rgb(255, 0, 0));
    }

    #[test]
    fn frame_diff_no_changes() {
        let frame = vec![Rgba::rgb(128, 128, 128); 100];
        let diff = compute_frame_diff(&frame, &frame, 10, 10).unwrap();
        assert_eq!((diff.width, diff.height), (1, 1));
        assert_eq!(diff.pixels[0], Rgba::TRANSPARENT);
    }

    #[test]
    fn frame_diff_full_change() {
        let prev = vec![Rgba::rgb(0, 0, 0); 100];
        let curr = vec![Rgba::rgb(255, 255, 255); 100];
        assert!(compute_frame_diff(&curr, &prev, 10, 10).is_none());
    }

    #[test]
    #[cfg(any(
        feature = "zenquant",
        feature = "__quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    fn frame_diff_produces_smaller_output() {
        let px = make_red_pixels(100, 100);
        let frames = [
            FrameInput::from_rgba(100, 100, 10, &px).unwrap(),
            FrameInput::from_rgba(100, 100, 10, &px).unwrap(),
        ];
        let config_with = EncoderConfig::new()
            .with_repeat(Repeat::Once)
            .with_transparency(true);
        let output_with_diff = EncodeRequest::new(&config_with)
            .encode_frames(&frames)
            .unwrap();
        let config_without = config_with.with_transparency(false);
        let output_without_diff = EncodeRequest::new(&config_without)
            .encode_frames(&frames)
            .unwrap();
        assert!(
            output_with_diff.data().len() < output_without_diff.data().len(),
            "Output with diff ({} bytes) should be smaller than without ({} bytes)",
            output_with_diff.data().len(),
            output_without_diff.data().len()
        );
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "__quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[test]
    fn shared_palette_smaller_than_per_frame() {
        let (w, h) = (64u16, 64u16);
        let size = usize::from(w) * usize::from(h);
        let bufs: Vec<Vec<Rgba>> = (0..5)
            .map(|i| vec![Rgba::rgb((i * 40) as u8, 100, 100); size])
            .collect();
        let frames: Vec<FrameInput<'_>> = bufs
            .iter()
            .map(|b| FrameInput::from_rgba(w, h, 10, b).unwrap())
            .collect();

        let cfg_shared = EncoderConfig::new()
            .with_repeat(Repeat::Once)
            .with_dithering(0.0)
            .with_shared_palette(true);
        let cfg_perframe = EncoderConfig::new()
            .with_repeat(Repeat::Once)
            .with_dithering(0.0)
            .with_shared_palette(false);

        let out_shared = EncodeRequest::new(&cfg_shared)
            .encode_frames(&frames)
            .unwrap();
        let out_perframe = EncodeRequest::new(&cfg_perframe)
            .encode_frames(&frames)
            .unwrap();

        assert!(
            out_shared.data().len() <= out_perframe.data().len(),
            "Shared palette ({} bytes) should be <= per-frame ({} bytes)",
            out_shared.data().len(),
            out_perframe.data().len()
        );
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "__quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[test]
    fn low_dithering_smaller_than_high_dithering() {
        let (w, h) = (64u16, 64u16);
        let pixels: Vec<Rgba> = (0..(usize::from(w) * usize::from(h)))
            .map(|i| {
                let x = (i % usize::from(w)) as u8;
                let y = (i / usize::from(w)) as u8;
                Rgba::rgb(x * 4, y * 4, 128)
            })
            .collect();
        let frame = FrameInput::from_rgba(w, h, 10, &pixels).unwrap();

        let cfg_low = EncoderConfig::new()
            .with_repeat(Repeat::Once)
            .with_dithering(0.0);
        let cfg_high = EncoderConfig::new()
            .with_repeat(Repeat::Once)
            .with_dithering(1.0);

        let out_low = EncodeRequest::new(&cfg_low)
            .encode_frame(frame.clone())
            .unwrap();
        let out_high = EncodeRequest::new(&cfg_high).encode_frame(frame).unwrap();

        assert!(
            out_low.data().len() < out_high.data().len(),
            "Low dithering ({} bytes) should be smaller than high dithering ({} bytes)",
            out_low.data().len(),
            out_high.data().len()
        );
    }

    #[test]
    fn for_round_trip_config() {
        let config = EncoderConfig::new().for_round_trip();
        assert_eq!(config.dithering(), 0.0);
        assert!(config.shared_palette());
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "__quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[test]
    fn buffered_streaming_shared_palette() {
        let config = EncoderConfig::new()
            .with_repeat(Repeat::Infinite)
            .with_shared_palette(true)
            .with_max_buffer_frames(3);
        let mut encoder = Encoder::new(4, 4, config).unwrap();
        for i in 0..5 {
            let color = ((i * 50) % 256) as u8;
            let pixels = vec![Rgba::rgb(color, color, color); 16];
            encoder
                .add_frame(FrameInput::from_rgba(4, 4, 10, &pixels).unwrap(), None)
                .unwrap();
        }
        let output = encoder.finish(None).unwrap();
        assert!(output.data().len() > 50);
        assert_eq!(&output.data()[0..6], b"GIF89a");
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "__quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[test]
    fn buffered_streaming_flushes_on_finish() {
        let config = EncoderConfig::new()
            .with_repeat(Repeat::Once)
            .with_shared_palette(true)
            .with_max_buffer_frames(10);
        let px = make_red_pixels(4, 4);
        let mut encoder = Encoder::new(4, 4, config).unwrap();
        for _ in 0..2 {
            encoder
                .add_frame(FrameInput::from_rgba(4, 4, 10, &px).unwrap(), None)
                .unwrap();
        }
        let output = encoder.finish(None).unwrap();
        assert!(output.data().len() > 50);
        assert_eq!(&output.data()[0..6], b"GIF89a");
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "__quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[test]
    fn buffered_streaming_memory_limit() {
        let config = EncoderConfig::new()
            .with_repeat(Repeat::Once)
            .with_shared_palette(true)
            .with_max_buffer_frames(1000)
            .with_max_buffer_bytes(100);
        let px = make_red_pixels(4, 4);
        let mut encoder = Encoder::new(4, 4, config).unwrap();
        for _ in 0..5 {
            encoder
                .add_frame(FrameInput::from_rgba(4, 4, 10, &px).unwrap(), None)
                .unwrap();
        }
        let output = encoder.finish(None).unwrap();
        assert!(output.data().len() > 50);
        assert_eq!(&output.data()[0..6], b"GIF89a");
    }

    #[test]
    fn palette_passthrough_encoding() {
        let palette = Palette::new(vec![[255, 0, 0], [0, 255, 0], [0, 0, 255]]).unwrap();
        let pixels = vec![
            Rgba::rgb(255, 0, 0),
            Rgba::rgb(0, 255, 0),
            Rgba::rgb(0, 0, 255),
            Rgba::new(0, 0, 0, 0),
        ];
        let frame = FrameInput::from_rgba(2, 2, 10, &pixels)
            .unwrap()
            .with_remap_palette(palette.as_ref());
        let config = EncoderConfig::new().with_repeat(Repeat::Once);
        let mut encoder = Encoder::new(2, 2, config).unwrap();
        encoder.add_frame(frame, None).unwrap();
        let output = encoder.finish(None).unwrap();
        assert!(output.data().len() > 10);
        assert_eq!(&output.data()[0..6], b"GIF89a");
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "__quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[test]
    fn hybrid_palette_outlier_gets_local_table() {
        let (w, h) = (4u16, 4u16);
        let red: Vec<Rgba> = (0..16)
            .map(|i| Rgba::rgb(200 + (i % 56) as u8, 10, 10))
            .collect();
        let blue: Vec<Rgba> = (0..16)
            .map(|i| Rgba::rgb(10, 10, 200 + (i % 56) as u8))
            .collect();

        let config = EncoderConfig::new()
            .with_shared_palette(true)
            .with_palette_error_threshold(Some(5.0))
            .with_limits(Limits::none());
        let mut encoder = Encoder::new(w, h, config).unwrap();
        encoder
            .add_frame(FrameInput::from_rgba(w, h, 10, &red).unwrap(), None)
            .unwrap();
        encoder
            .add_frame(FrameInput::from_rgba(w, h, 10, &red).unwrap(), None)
            .unwrap();
        encoder
            .add_frame(FrameInput::from_rgba(w, h, 10, &blue).unwrap(), None)
            .unwrap();
        encoder
            .add_frame(FrameInput::from_rgba(w, h, 10, &red).unwrap(), None)
            .unwrap();
        let output = encoder.finish(None).unwrap();

        let dec_cfg = crate::GifDecoderConfig::new().with_limits(Limits::none());
        let decoded = crate::decode::decode_gif_with(output.data(), &dec_cfg, None).unwrap();
        assert_eq!(decoded.metadata().frame_count(), 4);
        assert_eq!(decoded.frames().len(), 4);

        let blue_frame = &decoded.frames()[2];
        let avg_b: u32 = blue_frame
            .as_rgba()
            .iter()
            .map(|p| u32::from(p.b))
            .sum::<u32>()
            / blue_frame.as_rgba().len() as u32;
        let avg_r: u32 = blue_frame
            .as_rgba()
            .iter()
            .map(|p| u32::from(p.r))
            .sum::<u32>()
            / blue_frame.as_rgba().len() as u32;
        assert!(
            avg_b > 150,
            "blue frame should be blue-ish, got avg B={avg_b}"
        );
        assert!(
            avg_r < 80,
            "blue frame should not be red-ish, got avg R={avg_r}"
        );
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "__quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[test]
    fn hybrid_palette_none_threshold_always_shared() {
        let red = vec![Rgba::rgb(255, 0, 0); 16];
        let blue = vec![Rgba::rgb(0, 0, 255); 16];
        let config = EncoderConfig::new()
            .with_shared_palette(true)
            .with_palette_error_threshold(None)
            .with_limits(Limits::none());
        let mut encoder = Encoder::new(4, 4, config).unwrap();
        encoder
            .add_frame(FrameInput::from_rgba(4, 4, 10, &red).unwrap(), None)
            .unwrap();
        encoder
            .add_frame(FrameInput::from_rgba(4, 4, 10, &blue).unwrap(), None)
            .unwrap();
        let output = encoder.finish(None).unwrap();
        assert!(output.data().len() > 10);
        assert_eq!(&output.data()[0..6], b"GIF89a");
    }

    #[test]
    fn default_buffer_frames_scales_with_dimensions() {
        assert_eq!(default_buffer_frames(100, 100), 32);
        assert_eq!(default_buffer_frames(256, 256), 30);
        assert_eq!(default_buffer_frames(512, 512), 7);
        assert_eq!(default_buffer_frames(1920, 1080), 4);
        assert_eq!(default_buffer_frames(3840, 2160), 4);
        assert_eq!(default_buffer_frames(0, 100), 32);
    }

    #[test]
    fn compute_remap_rmse_perfect_match() {
        let pixels = vec![Rgba::rgb(255, 0, 0), Rgba::rgb(0, 255, 0)];
        let indices = vec![0u8, 1u8];
        let palette = vec![255, 0, 0, 0, 255, 0];
        let rmse = compute_remap_rmse(&pixels, &indices, &palette);
        assert!(rmse < 0.01, "perfect match should have ~0 RMSE, got {rmse}");
    }

    #[test]
    fn compute_remap_rmse_skips_transparent() {
        let pixels = vec![Rgba::rgb(255, 0, 0), Rgba::new(0, 0, 0, 0)];
        let indices = vec![0u8, 0u8];
        let palette = vec![255, 0, 0];
        let rmse = compute_remap_rmse(&pixels, &indices, &palette);
        assert!(
            rmse < 0.01,
            "transparent pixels should be skipped, got RMSE={rmse}"
        );
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "__quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    #[test]
    fn buffered_frames_respect_max_memory_limit() {
        let (width, height) = (64u16, 64u16);
        let pixels_per_frame = usize::from(width) * usize::from(height);
        let bytes_per_frame = pixels_per_frame * core::mem::size_of::<Rgba>();
        let limits = Limits::default().with_max_memory(bytes_per_frame as u64);
        let config = EncoderConfig::new()
            .with_repeat(Repeat::Once)
            .with_shared_palette(true)
            .with_limits(limits);

        let mut encoder = Encoder::new(width, height, config).unwrap();
        let f1 = vec![Rgba::rgb(255, 0, 0); pixels_per_frame];
        let f2 = vec![Rgba::rgb(0, 255, 0); pixels_per_frame];
        encoder
            .add_frame(FrameInput::from_rgba(width, height, 10, &f1).unwrap(), None)
            .expect("first frame fits");
        let err = encoder
            .add_frame(FrameInput::from_rgba(width, height, 10, &f2).unwrap(), None)
            .expect_err("second frame should exceed max_memory");
        assert!(
            matches!(err.error(), GifError::MemoryLimitExceeded { .. }),
            "expected MemoryLimitExceeded, got {:?}",
            err.error()
        );
    }

    #[test]
    fn frame_diff_opposite_corners_keeps_interior_transparency() {
        let prev = vec![Rgba::rgb(20, 40, 60); 100];
        let mut curr = prev.clone();
        curr[0] = Rgba::rgb(255, 0, 0);
        curr[99] = Rgba::rgb(0, 255, 0);

        let diff = compute_frame_diff(&curr, &prev, 10, 10).unwrap();
        assert_eq!(
            (diff.left, diff.top, diff.width, diff.height),
            (0, 0, 10, 10)
        );
        assert_eq!(diff.pixels[0], Rgba::rgb(255, 0, 0));
        assert_eq!(diff.pixels[99], Rgba::rgb(0, 255, 0));
        assert_eq!(diff.pixels.iter().filter(|p| p.a == 0).count(), 98);
    }

    #[cfg(feature = "zenquant")]
    #[test]
    fn post_quant_canvas_diff_prevents_slow_fade_drift() {
        let (w, h) = (16u16, 16u16);
        let config = EncoderConfig::new()
            .with_shared_palette(true)
            .with_palette_error_threshold(None)
            .with_dithering(0.0)
            .with_lossy_tolerance(6)
            .with_limits(Limits::none());
        let mut enc = Encoder::new(w, h, config).unwrap();
        for step in 0..8u8 {
            let v = step * 4;
            let px = vec![Rgba::rgb(v, v, v); 256];
            enc.add_frame(FrameInput::from_rgba(w, h, 4, &px).unwrap(), None)
                .unwrap();
        }
        let gif = enc.finish(None).unwrap();
        let dec_cfg = crate::GifDecoderConfig::new().with_limits(Limits::none());
        let decoded = crate::decode::decode_gif_with(gif.data(), &dec_cfg, None).unwrap();
        let last_avg: u32 = decoded
            .frames()
            .last()
            .unwrap()
            .as_rgba()
            .iter()
            .map(|p| u32::from(p.r))
            .sum::<u32>()
            / 256;
        assert!(
            last_avg >= 22,
            "slow fade must not freeze with lossy_tolerance=6; final avg was {last_avg}"
        );
    }

    #[cfg(all(feature = "std", feature = "zenquant"))]
    #[test]
    fn shared_palette_baseline_rmse_avoids_spurious_per_frame_fallback() {
        let (w, h) = (48u16, 48u16);
        let config = EncoderConfig::new().with_limits(Limits::none());
        let mut enc = Encoder::new(w, h, config).unwrap();
        for f in 0..6u8 {
            let mut px = Vec::with_capacity(usize::from(w) * usize::from(h));
            for y in 0..h {
                for x in 0..w {
                    let r = ((x as u32 * 5 + y as u32 * 3 + f as u32 * 2) % 256) as u8;
                    let g = ((x as u32 * 7 + y as u32 * 11 + f as u32) % 256) as u8;
                    let b = ((x as u32 * 13 + y as u32 * 2) % 256) as u8;
                    px.push(Rgba::rgb(r, g, b));
                }
            }
            enc.add_frame(FrameInput::from_rgba(w, h, 4, &px).unwrap(), None)
                .unwrap();
        }
        let gif = enc.finish(None).unwrap();

        let mut opts = ::gif::DecodeOptions::new();
        opts.set_color_output(::gif::ColorOutput::Indexed);
        let mut dec = opts.read_info(gif.data()).unwrap();
        let mut lct_count = 0usize;
        while let Some(fr) = dec.read_next_frame().unwrap() {
            if fr.palette.is_some() {
                lct_count += 1;
            }
        }
        assert_eq!(lct_count, 0);
    }

    #[cfg(feature = "imagequant")]
    #[test]
    fn imagequant_shared_palette_emits_transparent_runs() {
        let (w, h) = (32u16, 32u16);
        let mut f0 = vec![Rgba::rgb(40, 80, 160); usize::from(w) * usize::from(h)];
        for (i, px) in f0.iter_mut().enumerate().take(64) {
            *px = Rgba::rgb((i * 4) as u8, 100, 200);
        }
        let mut f1 = f0.clone();
        f1[0] = Rgba::rgb(255, 20, 20);
        f1[usize::from(w) * usize::from(h) - 1] = Rgba::rgb(20, 255, 20);

        let config = EncoderConfig::new()
            .with_quantizer(crate::QuantizerBackend::Imagequant)
            .with_palette_error_threshold(None)
            .with_limits(Limits::none());
        let mut enc = Encoder::new(w, h, config).unwrap();
        enc.add_frame(FrameInput::from_rgba(w, h, 4, &f0).unwrap(), None)
            .unwrap();
        enc.add_frame(FrameInput::from_rgba(w, h, 4, &f1).unwrap(), None)
            .unwrap();
        let gif = enc.finish(None).unwrap();

        let mut opts = ::gif::DecodeOptions::new();
        opts.set_color_output(::gif::ColorOutput::Indexed);
        let mut dec = opts.read_info(gif.data()).unwrap();
        let _ = dec.read_next_frame().unwrap().unwrap();
        let fr1 = dec.read_next_frame().unwrap().unwrap();
        assert!(fr1.palette.is_none());
        let ti = fr1
            .transparent
            .expect("imagequant shared palette must reserve a transparent index");
        let trans_count = fr1.buffer.iter().filter(|&&b| b == ti).count();
        assert!(trans_count > 900);
    }

    #[cfg(all(feature = "std", feature = "zenquant"))]
    #[test]
    fn zenquant_shared_palette_emits_transparent_runs_on_opposite_corners() {
        let (w, h) = (32u16, 32u16);
        let mut f0 = vec![Rgba::rgb(40, 80, 160); usize::from(w) * usize::from(h)];
        for (i, px) in f0.iter_mut().enumerate().take(64) {
            *px = Rgba::rgb((i * 4) as u8, 100, 200);
        }
        let mut f1 = f0.clone();
        f1[0] = Rgba::rgb(255, 20, 20);
        f1[usize::from(w) * usize::from(h) - 1] = Rgba::rgb(20, 255, 20);

        let config = EncoderConfig::new().with_limits(Limits::none());
        let mut enc = Encoder::new(w, h, config).unwrap();
        enc.add_frame(FrameInput::from_rgba(w, h, 4, &f0).unwrap(), None)
            .unwrap();
        enc.add_frame(FrameInput::from_rgba(w, h, 4, &f1).unwrap(), None)
            .unwrap();
        let gif = enc.finish(None).unwrap();

        let mut opts = ::gif::DecodeOptions::new();
        opts.set_color_output(::gif::ColorOutput::Indexed);
        let mut dec = opts.read_info(gif.data()).unwrap();
        let fr0 = dec.read_next_frame().unwrap().unwrap();
        assert_eq!(fr0.transparent, None);
        let fr1 = dec.read_next_frame().unwrap().unwrap();
        assert!(fr1.palette.is_none());
        let ti = fr1
            .transparent
            .expect("zenquant shared palette must expose reserved transparent index");
        let trans_count = fr1.buffer.iter().filter(|&&b| b == ti).count();
        assert!(trans_count > 900);
    }

    #[cfg(all(feature = "std", feature = "zenquant"))]
    #[test]
    fn scene_cut_builds_shared_scene_palette_across_streaming_boundary() {
        let (w, h) = (64u16, 48u16);
        let make_scene = |cool: bool, step: u8| -> Vec<Rgba> {
            let mut px = Vec::with_capacity(usize::from(w) * usize::from(h));
            for y in 0..h {
                for x in 0..w {
                    let gx = ((x as u32 * 3 + step as u32) % 200) as u8;
                    let gy = ((y as u32 * 4) % 200) as u8;
                    if cool {
                        px.push(Rgba::rgb(10 + (gx / 8), 80 + (gy / 2), 160 + (gx / 3)));
                    } else {
                        px.push(Rgba::rgb(180 + (gx / 3), 50 + (gy / 2), 15 + (gx / 8)));
                    }
                }
            }
            px
        };

        let config = EncoderConfig::new()
            .with_max_buffer_frames(4)
            .with_limits(Limits::none());
        let mut enc = Encoder::new(w, h, config).unwrap();
        for i in 0..6u8 {
            let px = make_scene(false, i);
            enc.add_frame(FrameInput::from_rgba(w, h, 4, &px).unwrap(), None)
                .unwrap();
        }
        for i in 0..6u8 {
            let px = make_scene(true, i);
            enc.add_frame(FrameInput::from_rgba(w, h, 4, &px).unwrap(), None)
                .unwrap();
        }
        let gif = enc.finish(None).unwrap();

        let mut opts = ::gif::DecodeOptions::new();
        opts.set_color_output(::gif::ColorOutput::Indexed);
        let mut dec = opts.read_info(gif.data()).unwrap();
        let mut local_palettes: Vec<Option<Vec<u8>>> = Vec::new();
        while let Some(fr) = dec.read_next_frame().unwrap() {
            local_palettes.push(fr.palette.clone());
        }
        assert_eq!(local_palettes.len(), 12);
        assert!(local_palettes[..6].iter().all(Option::is_none));
        let scene2_pal = local_palettes[6]
            .as_ref()
            .expect("Scene 2 cut frame must get a local scene palette");
        assert!(
            local_palettes[6..]
                .iter()
                .all(|p| p.as_ref() == Some(scene2_pal))
        );
    }

    #[test]
    fn exact_gray_fast_path_only_engages_at_quality_100() {
        assert!(EncoderConfig::new().with_quality(100).allows_exact_gray());
        assert!(!EncoderConfig::new().with_quality(99).allows_exact_gray());
        assert!(!EncoderConfig::new().with_quality(80).allows_exact_gray());
    }
}
