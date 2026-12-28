//! Resource estimation heuristics for GIF encoding and decoding operations.
//!
//! Uses checked arithmetic and returns `Option<...>` on overflow (matching `zenpng::heuristics`).

use crate::quantize::QuantizerBackend;

const DECODE_FIXED_OVERHEAD: u64 = 50_000;
const DECODE_THROUGHPUT_MAX_MPIXELS: f64 = 300.0;
const DECODE_THROUGHPUT_TYP_MPIXELS: f64 = 230.0;
const DECODE_THROUGHPUT_MIN_MPIXELS: f64 = 75.0;

const ENCODE_BASE_BYTES_PER_PIXEL: f64 = 5.0;
const ENCODE_FIXED_OVERHEAD: u64 = 100_000;

const IMAGEQUANT_BYTES_PER_PIXEL: f64 = 30.0;
const IMAGEQUANT_FIXED_OVERHEAD: u64 = 1_700_000;
const IMAGEQUANT_THROUGHPUT_MAX: f64 = 20.0;
const IMAGEQUANT_THROUGHPUT_TYP: f64 = 5.0;
const IMAGEQUANT_THROUGHPUT_MIN: f64 = 1.5;

const QUANTIZR_BYTES_PER_PIXEL: f64 = 8.0;
const QUANTIZR_FIXED_OVERHEAD: u64 = 1_700_000;
const QUANTIZR_THROUGHPUT_MAX: f64 = 60.0;
const QUANTIZR_THROUGHPUT_TYP: f64 = 5.0;
const QUANTIZR_THROUGHPUT_MIN: f64 = 1.0;

const COLOR_QUANT_BYTES_PER_PIXEL: f64 = 5.0;
const COLOR_QUANT_FIXED_OVERHEAD: u64 = 4_000;
const COLOR_QUANT_THROUGHPUT_MAX: f64 = 2.1;
const COLOR_QUANT_THROUGHPUT_TYP: f64 = 2.0;
const COLOR_QUANT_THROUGHPUT_MIN: f64 = 1.9;

const NO_QUANT_BYTES_PER_PIXEL: f64 = 5.0;
const NO_QUANT_FIXED_OVERHEAD: u64 = 50_000;
const NO_QUANT_THROUGHPUT_MAX: f64 = 200.0;
const NO_QUANT_THROUGHPUT_TYP: f64 = 100.0;
const NO_QUANT_THROUGHPUT_MIN: f64 = 50.0;

#[derive(Clone, Copy)]
enum ResourceProfile {
    None,
    Perceptual,
    Quantizr,
    ColorQuant,
}

impl ResourceProfile {
    fn from_backend(backend: Option<QuantizerBackend>) -> Self {
        match backend {
            None => Self::None,
            Some(QuantizerBackend::Zenquant | QuantizerBackend::Imagequant) => Self::Perceptual,
            #[cfg(feature = "__quantette")]
            Some(QuantizerBackend::Quantette) => Self::Perceptual,
            Some(QuantizerBackend::Quantizr) => Self::Quantizr,
            Some(QuantizerBackend::ColorQuant) => Self::ColorQuant,
        }
    }

    fn bytes_per_pixel(self) -> f64 {
        match self {
            Self::None => NO_QUANT_BYTES_PER_PIXEL,
            Self::Perceptual => IMAGEQUANT_BYTES_PER_PIXEL,
            Self::Quantizr => QUANTIZR_BYTES_PER_PIXEL,
            Self::ColorQuant => COLOR_QUANT_BYTES_PER_PIXEL,
        }
    }

    fn fixed_overhead(self) -> u64 {
        match self {
            Self::None => NO_QUANT_FIXED_OVERHEAD,
            Self::Perceptual => IMAGEQUANT_FIXED_OVERHEAD,
            Self::Quantizr => QUANTIZR_FIXED_OVERHEAD,
            Self::ColorQuant => COLOR_QUANT_FIXED_OVERHEAD,
        }
    }

    fn throughputs(self) -> (f64, f64, f64) {
        match self {
            Self::None => (
                NO_QUANT_THROUGHPUT_MAX,
                NO_QUANT_THROUGHPUT_TYP,
                NO_QUANT_THROUGHPUT_MIN,
            ),
            Self::Perceptual => (
                IMAGEQUANT_THROUGHPUT_MAX,
                IMAGEQUANT_THROUGHPUT_TYP,
                IMAGEQUANT_THROUGHPUT_MIN,
            ),
            Self::Quantizr => (
                QUANTIZR_THROUGHPUT_MAX,
                QUANTIZR_THROUGHPUT_TYP,
                QUANTIZR_THROUGHPUT_MIN,
            ),
            Self::ColorQuant => (
                COLOR_QUANT_THROUGHPUT_MAX,
                COLOR_QUANT_THROUGHPUT_TYP,
                COLOR_QUANT_THROUGHPUT_MIN,
            ),
        }
    }
}

/// Resource estimation for decode operations.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct DecodeEstimate {
    /// Minimum expected peak memory in bytes.
    pub peak_memory_bytes_min: u64,
    /// Typical peak memory in bytes during decoding.
    pub peak_memory_bytes: u64,
    /// Maximum expected peak memory in bytes.
    pub peak_memory_bytes_max: u64,
    /// Estimated heap allocations during decoding.
    pub allocations: u32,
    /// Decode time in milliseconds (best case).
    pub time_ms_min: f32,
    /// Decode time in milliseconds (typical).
    pub time_ms: f32,
    /// Decode time in milliseconds (worst case).
    pub time_ms_max: f32,
    /// Output buffer size in bytes (all frames uncompressed RGBA).
    pub output_bytes: u64,
    /// Canvas size in bytes (`width * height * 4`).
    pub canvas_bytes: u64,
}

/// Resource estimation for encode operations.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct EncodeEstimate {
    /// Minimum expected peak memory in bytes.
    pub peak_memory_bytes_min: u64,
    /// Typical peak memory in bytes during encoding.
    pub peak_memory_bytes: u64,
    /// Maximum expected peak memory in bytes.
    pub peak_memory_bytes_max: u64,
    /// Estimated heap allocations.
    pub allocations: u32,
    /// Encode time in milliseconds (best case).
    pub time_ms_min: f32,
    /// Encode time in milliseconds (typical).
    pub time_ms: f32,
    /// Encode time in milliseconds (worst case).
    pub time_ms_max: f32,
    /// Estimated output size in bytes.
    pub output_bytes: u64,
    /// Input size in bytes (all frames uncompressed RGBA).
    pub input_bytes: u64,
}

/// Estimate resources for decoding a GIF animation using `decode_all()`.
///
/// Returns `None` on arithmetic overflow.
#[must_use]
pub fn estimate_decode(width: u32, height: u32, frame_count: u32) -> Option<DecodeEstimate> {
    let pixels = u64::from(width).checked_mul(u64::from(height))?;
    let total_pixels = pixels.checked_mul(u64::from(frame_count))?;
    let canvas_bytes = pixels.checked_mul(4)?;
    let output_frames_bytes = total_pixels.checked_mul(4)?;

    let base_memory = DECODE_FIXED_OVERHEAD
        .checked_add(canvas_bytes)?
        .checked_add(pixels)?;
    let peak_with_disposal = base_memory.checked_add(canvas_bytes)?;
    let peak_with_all_frames = peak_with_disposal.checked_add(output_frames_bytes)?;

    let total_pixels_f = total_pixels as f64;
    Some(DecodeEstimate {
        peak_memory_bytes_min: peak_with_all_frames,
        peak_memory_bytes: peak_with_all_frames,
        peak_memory_bytes_max: (peak_with_all_frames as f64 * 1.1) as u64,
        allocations: 5u32.saturating_add(frame_count.saturating_mul(2)),
        time_ms_min: (total_pixels_f / (DECODE_THROUGHPUT_MAX_MPIXELS * 1000.0)) as f32,
        time_ms: (total_pixels_f / (DECODE_THROUGHPUT_TYP_MPIXELS * 1000.0)) as f32,
        time_ms_max: (total_pixels_f / (DECODE_THROUGHPUT_MIN_MPIXELS * 1000.0)) as f32,
        output_bytes: output_frames_bytes,
        canvas_bytes,
    })
}

/// Estimate resources for encoding a GIF animation.
///
/// Pass `None` for pre-indexed / passthrough encoding (`RawEncoder`), or `Some(backend)`.
/// Returns `None` on arithmetic overflow.
#[must_use]
pub fn estimate_encode(
    width: u32,
    height: u32,
    frame_count: u32,
    quantizer: Option<QuantizerBackend>,
) -> Option<EncodeEstimate> {
    let profile = ResourceProfile::from_backend(quantizer);
    let pixels = u64::from(width).checked_mul(u64::from(height))?;
    let total_pixels = pixels.checked_mul(u64::from(frame_count))?;
    let frame_bytes = pixels.checked_mul(4)?;
    let input_bytes = frame_bytes.checked_mul(u64::from(frame_count))?;

    let base_memory =
        ENCODE_FIXED_OVERHEAD.checked_add((pixels as f64 * ENCODE_BASE_BYTES_PER_PIXEL) as u64)?;
    let quant_memory = profile
        .fixed_overhead()
        .checked_add((pixels as f64 * profile.bytes_per_pixel()) as u64)?;
    let peak_memory = base_memory.checked_add(quant_memory)?;

    let (min_mult, typ_mult, max_mult) = match profile {
        ResourceProfile::None => (0.8, 1.0, 1.2),
        ResourceProfile::Perceptual => (0.8, 1.3, 1.4),
        ResourceProfile::Quantizr => (0.9, 1.1, 1.4),
        ResourceProfile::ColorQuant => (0.9, 1.1, 1.3),
    };

    let total_pixels_f = total_pixels as f64;
    let (throughput_max, throughput_typ, throughput_min) = profile.throughputs();

    Some(EncodeEstimate {
        peak_memory_bytes_min: (peak_memory as f64 * min_mult) as u64,
        peak_memory_bytes: (peak_memory as f64 * typ_mult) as u64,
        peak_memory_bytes_max: (peak_memory as f64 * max_mult) as u64,
        allocations: 10u32.saturating_add(frame_count.saturating_mul(5)),
        time_ms_min: (total_pixels_f / (throughput_max * 1000.0)) as f32,
        time_ms: (total_pixels_f / (throughput_typ * 1000.0)) as f32,
        time_ms_max: (total_pixels_f / (throughput_min * 1000.0)) as f32,
        output_bytes: (total_pixels as f64 * 4.0 * 0.15) as u64,
        input_bytes,
    })
}

/// Estimate resources for encoding with shared palette mode.
///
/// Returns `None` on arithmetic overflow.
#[must_use]
pub fn estimate_encode_shared_palette(
    width: u32,
    height: u32,
    frame_count: u32,
    quantizer: Option<QuantizerBackend>,
) -> Option<EncodeEstimate> {
    let mut est = estimate_encode(width, height, frame_count, quantizer)?;
    let buffer_bytes = est.input_bytes;
    est.peak_memory_bytes_min = est.peak_memory_bytes_min.checked_add(buffer_bytes)?;
    est.peak_memory_bytes = est.peak_memory_bytes.checked_add(buffer_bytes)?;
    est.peak_memory_bytes_max = est.peak_memory_bytes_max.checked_add(buffer_bytes)?;
    est.allocations = est.allocations.saturating_add(frame_count);
    Some(est)
}

/// Estimate resources for streaming decode (one frame at a time).
#[must_use]
pub fn estimate_decode_streaming(width: u32, height: u32) -> Option<DecodeEstimate> {
    estimate_decode(width, height, 1)
}

/// Estimate resources for streaming encode (one frame at a time).
#[must_use]
pub fn estimate_encode_streaming(
    width: u32,
    height: u32,
    quantizer: Option<QuantizerBackend>,
) -> Option<EncodeEstimate> {
    estimate_encode(width, height, 1, quantizer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_estimate_scales_with_size() {
        let small = estimate_decode(256, 256, 1).unwrap();
        let large = estimate_decode(512, 512, 1).unwrap();
        let ratio = large.peak_memory_bytes as f64 / small.peak_memory_bytes as f64;
        assert!(ratio > 3.0 && ratio < 5.0, "Ratio was {ratio}");
    }

    #[test]
    fn encode_estimate_quantizer_impact() {
        let none = estimate_encode(512, 512, 1, None).unwrap();
        let zq = estimate_encode(512, 512, 1, Some(QuantizerBackend::Zenquant)).unwrap();
        let qz = estimate_encode(512, 512, 1, Some(QuantizerBackend::Quantizr)).unwrap();
        let cq = estimate_encode(512, 512, 1, Some(QuantizerBackend::ColorQuant)).unwrap();
        assert!(zq.peak_memory_bytes > none.peak_memory_bytes);
        assert!(zq.peak_memory_bytes > qz.peak_memory_bytes);
        assert!(qz.time_ms < cq.time_ms);
    }

    #[test]
    fn overflow_returns_none() {
        assert!(estimate_decode(u32::MAX, u32::MAX, u32::MAX).is_none());
        assert!(
            estimate_encode(
                u32::MAX,
                u32::MAX,
                u32::MAX,
                Some(QuantizerBackend::Zenquant)
            )
            .is_none()
        );
    }
}
