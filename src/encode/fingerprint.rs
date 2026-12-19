//! Fingerprint the native settings for a fixed input and encode job.

#[cfg(feature = "std")]
use core::hash::{Hash, Hasher};
#[cfg(feature = "std")]
use std::collections::hash_map::DefaultHasher;

use crate::QuantizerBackend;
#[cfg(feature = "std")]
use crate::{EncoderConfig, Repeat};

pub(crate) fn normalized_float_bits(value: f32) -> u32 {
    if value == 0.0 { 0 } else { value.to_bits() }
}

pub(crate) fn quantizer_uses_dithering(backend: QuantizerBackend) -> bool {
    backend != QuantizerBackend::ColorQuant
}

/// Hash settings after backend selection and image-dependent effort resolution.
///
/// The caller compares points for the same input and job. Canvas geometry,
/// pixel format, frame timing, and job limits belong to that scope. Resource
/// scheduling and the portable decode aliases select no GIF bitstream tools.
/// Keep frame-difference tolerance whenever transparency optimization is
/// enabled so this digest also works for native configs reused for animation.
#[cfg(feature = "std")]
pub(crate) fn resolved_fingerprint(
    config: &EncoderConfig,
    backend: Option<QuantizerBackend>,
) -> u64 {
    let mut hash = DefaultHasher::new();
    match config.repeat {
        Repeat::Once | Repeat::Count(0) => Some(0u16),
        Repeat::Count(n) => Some(n),
        Repeat::Infinite => None,
    }
    .hash(&mut hash);
    // Only RGB reaches the global table. Keep the presence of an explicit
    // table: it also affects when the native encoder initializes its writer.
    config.global_palette.as_ref().map(Vec::len).hash(&mut hash);
    if let Some(palette) = &config.global_palette {
        for color in palette {
            [color.r, color.g, color.b].hash(&mut hash);
        }
    }
    config.use_transparency.hash(&mut hash);
    if config.use_transparency {
        config.lossy_tolerance.hash(&mut hash);
    }
    backend.map(|backend| backend as u8).hash(&mut hash);
    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    {
        // Hash the quality controls the backend actually reads. All backends
        // also share the native q100 exact-grayscale path when enabled.
        let quality = config.quality;
        config.allows_exact_gray().hash(&mut hash);
        match backend {
            #[cfg(feature = "zenquant")]
            Some(QuantizerBackend::Zenquant) => {
                let preset = crate::quantize::zenquant_quality(quality);
                (preset as u8).hash(&mut hash);
                config.zenquant_max_colors.hash(&mut hash);
                // Fast uses histogram-only refinement. The sample cap applies
                // to the pixel k-means passes in Balanced and Best.
                if preset != zenquant::Quality::Fast {
                    config
                        .zenquant_sample_cap
                        .unwrap_or(crate::quantize::ZENQUANT_DEFAULT_SAMPLE_CAP)
                        .hash(&mut hash);
                }
            }
            Some(QuantizerBackend::Imagequant) => quality.hash(&mut hash),
            #[cfg(feature = "color_quant")]
            Some(QuantizerBackend::ColorQuant) => {
                crate::quantize::color_quant_sample_factor(quality).hash(&mut hash);
            }
            _ => {}
        }
        if backend.is_some_and(quantizer_uses_dithering) {
            normalized_float_bits(config.dithering).hash(&mut hash);
        }
        config.shared_palette.hash(&mut hash);
        if config.shared_palette {
            config.max_buffer_frames.hash(&mut hash);
            config.max_buffer_bytes.hash(&mut hash);
            config
                .palette_error_threshold
                .map(normalized_float_bits)
                .hash(&mut hash);
        }
    }
    hash.finish()
}
