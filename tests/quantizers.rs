//! Consolidated multi-backend quantizer comparison and quality tests for zengif.
#![cfg(any(feature = "imagequant", feature = "quantizr", feature = "color_quant"))]

#[path = "quantizers/palette_hybrid_test.rs"]
mod palette_hybrid_test;

#[allow(dead_code)]
#[path = "quantizers/palette_mode_comparison.rs"]
mod palette_mode_comparison;

#[allow(dead_code)]
#[path = "quantizers/palette_quality_comparison.rs"]
mod palette_quality_comparison;

#[path = "quantizers/quantizer_quality.rs"]
mod quantizer_quality;
