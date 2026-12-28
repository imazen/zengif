//! Internal-params bundle for cross-codec uniformity (`__expert` feature).

#![cfg(feature = "__expert")]

#[cfg(not(feature = "std"))]
use alloc::vec::Vec;

use crate::encode::GifEncoderConfig;
use crate::quantize::QuantizerBackend;

/// Bundle of advanced encoder tuning knobs (`__expert`-gated).
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct InternalParams {
    /// Quantizer backend preference series.
    pub quantizer_preference: Option<Vec<QuantizerBackend>>,
    /// Quantizer quality 1–100.
    pub quality: Option<u8>,
    /// Dithering level 0.0–1.0.
    pub dithering: Option<f32>,
    /// Toggle transparency optimization for unchanged pixels.
    pub use_transparency: Option<bool>,
}

impl GifEncoderConfig {
    /// Apply an [`InternalParams`] bundle via partial merge.
    #[must_use]
    pub fn with_internal_params(mut self, params: InternalParams) -> Self {
        if let Some(series) = params.quantizer_preference {
            self = self.with_quantizer_preference(series);
        }
        if let Some(q) = params.quality {
            self = self.with_quality(q);
        }
        if let Some(d) = params.dithering {
            self = self.with_dithering(d);
        }
        if let Some(t) = params.use_transparency {
            self = self.with_transparency(t);
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_internal_params_is_noop() {
        let cfg = GifEncoderConfig::new();
        let cfg2 = GifEncoderConfig::new().with_internal_params(InternalParams::default());
        assert_eq!(format!("{cfg:?}"), format!("{cfg2:?}"));
    }

    #[test]
    fn internal_params_apply_and_clamp() {
        let cfg = GifEncoderConfig::new().with_internal_params(InternalParams {
            quantizer_preference: Some(vec![QuantizerBackend::Quantizr]),
            quality: Some(200),
            dithering: Some(5.0),
            use_transparency: Some(false),
        });
        assert_eq!(cfg.quality(), 100);
        assert!((cfg.dithering() - 1.0).abs() < 1e-6);
        assert!(!cfg.use_transparency());
        assert_eq!(
            cfg.quantizer_preference(),
            Some([QuantizerBackend::Quantizr].as_slice())
        );
    }
}
