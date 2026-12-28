//! zencodec trait implementations for zengif.
//!
//! Implements [`zencodec::encode::EncoderConfig`] directly on [`crate::GifEncoderConfig`]
//! and [`zencodec::decode::DecoderConfig`] directly on [`GifDecoderConfig`].

extern crate alloc;

use alloc::boxed::Box;
use alloc::string::ToString;
use how_far::Pulse;
use whereat::{At, at};
use zencodec::decode::SinkError;
use zencodec::{CodecError, Metadata, ResourceLimits};
use zenpixels::{ColorSpace, PixelBuf, PixelFormat};

use crate::{GifError, Limits, Repeat};

mod decode;
mod encode;
mod incremental;
mod operating_point;
#[cfg(test)]
mod tests;

pub use decode::{
    DecoderConfig, GifAnimationFrameDecoder, GifDecodeJob, GifDecoder, GifDecoderConfig,
    GifStreamingDecoder,
};
pub use encode::{GifAnimationFrameEncoder, GifEncodeJob, GifEncoder};
pub use operating_point::GifCustomParams;

// ── Supported descriptors ────────────────────────────────────────────

pub(super) static ENCODE_DESCRIPTORS: &[PixelFormat] = &[
    PixelFormat::RGBA8_SRGB,
    PixelFormat::RGB8_SRGB,
    PixelFormat::GRAY8_SRGB,
    PixelFormat::BGRA8_SRGB,
    PixelFormat::RGBX8_SRGB,
    PixelFormat::BGRX8_SRGB,
    PixelFormat::RGBF32_LINEAR,
    PixelFormat::RGBAF32_LINEAR,
    PixelFormat::GRAYF32_LINEAR,
];

pub(super) static DECODE_DESCRIPTORS: &[PixelFormat] = &[
    PixelFormat::RGBA8_SRGB,
    PixelFormat::RGB8_SRGB,
    PixelFormat::BGRA8_SRGB,
];

// ── Capabilities ─────────────────────────────────────────────────────

#[cfg(any(
    feature = "zenquant",
    feature = "__quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
pub(super) static GIF_ENCODE_CAPS: zencodec::encode::EncodeCapabilities = {
    let caps = zencodec::encode::EncodeCapabilities::new()
        .with_stop(true)
        .with_animation(true)
        .with_animation_timing(true)
        .with_lossless(true)
        .with_lossy(true)
        .with_native_alpha(true)
        .with_native_gray(true)
        .with_native_f32(true)
        .with_enforces_max_pixels(true)
        .with_enforces_max_memory(true)
        .with_quality_range(0.0, 100.0);
    if cfg!(feature = "zenquant") {
        let [min, max] = operating_point::SAMPLE_RANGE;
        caps.with_effort_range(min, max)
    } else {
        caps
    }
};

#[cfg(not(any(
    feature = "zenquant",
    feature = "__quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
)))]
pub(super) static GIF_ENCODE_CAPS: zencodec::encode::EncodeCapabilities =
    zencodec::encode::EncodeCapabilities::new()
        .with_stop(true)
        .with_animation(true)
        .with_animation_timing(true)
        .with_lossless(true)
        .with_lossy(true)
        .with_native_alpha(true)
        .with_native_gray(true)
        .with_native_f32(true)
        .with_enforces_max_pixels(true)
        .with_enforces_max_memory(true);

pub(super) static GIF_DECODE_CAPS: zencodec::decode::DecodeCapabilities =
    zencodec::decode::DecodeCapabilities::new()
        .with_stop(true)
        .with_incremental(true)
        .with_animation(true)
        .with_cheap_probe(false)
        .with_native_alpha(true)
        .with_inventory(cfg!(feature = "inventory"))
        .with_enforces_max_pixels(true)
        .with_enforces_max_memory(true)
        .with_enforces_max_input_bytes(true);

// ── Shared helpers ───────────────────────────────────────────────────

pub(super) fn optional_probe(
    data: &[u8],
    limits: &Limits,
    pulse: Option<&dyn Pulse>,
) -> Result<Option<crate::detect::GifProbe>, At<CodecError>> {
    match crate::detect::probe_with(data, limits, pulse) {
        Ok(probe) => Ok(Some(probe)),
        Err(err) => {
            if let crate::detect::ProbeError::Cancelled(reason) = *err.error() {
                Err(GifError::Cancelled(reason).into())
            } else {
                Ok(None)
            }
        }
    }
}

pub(super) fn wrap_sink(e: SinkError) -> At<CodecError> {
    GifError::SinkWrite {
        message: e.to_string(),
    }
    .into()
}

pub(super) fn alloc_pref_from_zencodec(
    pref: zencodec::resources::AllocPreference,
) -> crate::alloc_util::AllocPref {
    use crate::alloc_util::AllocPref;
    match pref {
        zencodec::resources::AllocPreference::Fallible => AllocPref::Fallible,
        zencodec::resources::AllocPreference::Infallible => AllocPref::Infallible,
        _ => AllocPref::CodecDefault,
    }
}

pub(super) fn gif_input_cicp(spec: &PixelFormat) -> Option<zenpixels::Cicp> {
    match *spec.color() {
        ColorSpace::Gray {
            transfer, range, ..
        } => Some(zenpixels::Cicp::new(
            1,
            transfer.to_cicp()?,
            0,
            range == zenpixels::SignalRange::Full,
        )),
        _ => spec.color().project_cicp().ok(),
    }
}

pub(super) fn validate_gif_output_color(
    metadata: Option<&Metadata>,
    policy: Option<&zencodec::encode::EncodePolicy>,
) -> Result<(), At<CodecError>> {
    if metadata.is_some_and(|meta| {
        meta.icc_profile.is_some()
            || meta.cicp.is_some_and(|c| {
                !ENCODE_DESCRIPTORS
                    .iter()
                    .any(|spec| gif_input_cicp(spec) == Some(c))
            })
    }) {
        return Err(GifError::InvalidEncoderState {
            message: "GIF cannot retain ICC or CICP outside sRGB / linear BT.709; convert pixels to sRGB and explicitly drop the source metadata",
        }
        .into());
    }
    let color_policy = policy
        .map(|p| p.resolve_color(zencodec::ColorEmitPolicy::Balanced))
        .unwrap_or(zencodec::ColorEmitPolicy::Balanced);
    let mut source = zencodec::SourceColor::default().with_channel_count(3);
    if let Some(cicp) = metadata.and_then(|meta| meta.cicp) {
        source = source
            .with_cicp(cicp)
            .with_color_authority(zencodec::decode::ColorAuthority::Cicp);
    }

    zencodec::color::resolve_color_emit(&source, &ColorSpace::SRGB, &GIF_ENCODE_CAPS, color_policy)
        .map(|_| ())
        .map_err(|error| {
            at!(CodecError::from_parts(
                Some("zengif"),
                zencodec::ErrorCategory::Request(zencodec::errors::RequestError::Unsupported(
                    zencodec::UnsupportedOperation::PixelFormat,
                )),
                Box::new(error),
            ))
        })
}

pub(super) fn effective_max_total_pixels(
    base: &ResourceLimits,
    job: Option<&ResourceLimits>,
) -> Option<u64> {
    job.and_then(|l| l.max_total_pixels)
        .or(base.max_total_pixels)
}

pub(super) fn check_cumulative_pixels(
    cumulative: u64,
    frame_pixels: u64,
    max_total_pixels: Option<u64>,
) -> Result<u64, At<CodecError>> {
    let projected = cumulative.saturating_add(frame_pixels);
    if let Some(max) = max_total_pixels
        && projected > max
    {
        return Err(at!(CodecError::from_parts(
            Some("zengif"),
            zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
                zencodec::errors::LimitKind::TotalPixels,
            )),
            Box::new(zencodec::LimitExceeded::TotalPixels {
                actual: projected,
                max,
            }),
        )));
    }
    Ok(projected)
}

#[cfg(test)]
pub(super) fn limits_from_resource(rl: &ResourceLimits) -> Limits {
    merge_resource_limits(&Limits::default(), rl)
}

pub(super) fn merge_resource_limits(base: &Limits, rl: &ResourceLimits) -> Limits {
    let mut limits = base.clone();
    limits.alloc_pref = alloc_pref_from_zencodec(rl.prefer_fallible_allocations);
    if let Some(px) = rl.max_pixels {
        limits.max_total_pixels = Some(px);
    }
    if let Some(mem) = rl.max_memory_bytes {
        limits.max_memory = Some(mem);
    }
    if let Some(w) = rl.max_width {
        limits.max_width = Some(w.min(u16::MAX as u32) as u16);
    }
    if let Some(h) = rl.max_height {
        limits.max_height = Some(h.min(u16::MAX as u32) as u16);
    }
    if let Some(fs) = rl.max_input_bytes {
        limits.max_file_size = Some(fs);
    }
    if let Some(f) = rl.max_frames {
        limits.max_frame_count = Some(f as u64);
    }
    if let Some(ms) = rl.max_animation_ms {
        limits.max_animation_ms = Some(ms);
    }
    if let Some(ob) = rl.max_output_bytes {
        limits.max_output_bytes = Some(ob);
    }
    limits
}

pub(super) fn resolve_orientation(hint: zencodec::OrientationHint) -> zencodec::Orientation {
    match hint {
        zencodec::OrientationHint::Preserve | zencodec::OrientationHint::Correct => {
            zencodec::Orientation::Identity
        }
        zencodec::OrientationHint::ExactTransform(t)
        | zencodec::OrientationHint::CorrectAndTransform(t) => t,
        _ => zencodec::Orientation::Identity,
    }
}

pub(super) fn orient_pixel_buf(
    buf: PixelBuf,
    orientation: zencodec::Orientation,
    stop: &dyn enough::Stop,
) -> Result<PixelBuf, At<CodecError>> {
    if orientation.is_identity() {
        return Ok(buf);
    }
    let w = buf.width();
    let h = buf.height();
    let (ow, oh) = orientation.output_dimensions(w, h);
    let format = buf.format().clone();
    let bpp = format.layout().bytes_per_pixel();
    let requested = u64::from(ow)
        .saturating_mul(u64::from(oh))
        .saturating_mul(bpp as u64);
    let mut dst = PixelBuf::new_raw_zeroed(ow, oh, format)
        .map_err(|_| GifError::AllocationFailed { requested })?;
    let src_view = buf.as_view();
    let (src_bytes, src_stride) = src_view.as_strided().expect("packed GIF input buffer");
    let mut dst_view = dst.as_view_mut();
    let (dst_bytes, dst_stride) = dst_view.as_strided_mut().expect("packed GIF output buffer");
    for sy in 0..h {
        if sy & 63 == 0 {
            stop.check().map_err(GifError::Cancelled)?;
        }
        let src_row_start = sy as usize * src_stride;
        for sx in 0..w {
            let (dx, dy) = orientation.map_pixel_coordinates((sx, sy), (w, h));
            let s = src_row_start + sx as usize * bpp;
            let d = dy as usize * dst_stride + dx as usize * bpp;
            dst_bytes[d..d + bpp].copy_from_slice(&src_bytes[s..s + bpp]);
        }
    }
    Ok(dst)
}

/// Convert GIF [`Repeat`] to zencodec total plays (`0` = infinite, `1` = play once, `n+1` = play n+1 times).
pub(super) const fn gif_total_plays(repeat: Repeat) -> u32 {
    match repeat {
        Repeat::Once | Repeat::Count(0) => 1,
        Repeat::Infinite => 0,
        Repeat::Count(n) => n as u32 + 1,
    }
}
