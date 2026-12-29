//! Consolidated integration-test entry point for zengif.
//!
//! Grouping suites as submodules under a single entry point compiles and links
//! the test harness once per build configuration instead of once per file.

#[path = "integration/orientation.rs"]
mod orientation;

#[path = "integration/overhanging_frames.rs"]
mod overhanging_frames;

#[path = "integration/round_trip.rs"]
mod round_trip;

#[path = "integration/sansio.rs"]
mod sansio;

#[cfg(feature = "std")]
#[path = "integration/animation_decode_stop.rs"]
mod animation_decode_stop;

#[cfg(feature = "std")]
#[path = "integration/animation_disposal.rs"]
mod animation_disposal;

#[cfg(feature = "std")]
#[path = "integration/cancellation.rs"]
mod cancellation;

#[cfg(feature = "std")]
#[path = "integration/codec_operating_point.rs"]
mod codec_operating_point;

#[cfg(feature = "std")]
#[path = "integration/corpus.rs"]
mod corpus;

#[cfg(feature = "std")]
#[path = "integration/decode_truncation_series.rs"]
mod decode_truncation_series;

#[cfg(feature = "std")]
#[path = "integration/error_variants.rs"]
mod error_variants;

#[cfg(feature = "std")]
#[path = "integration/frame_iteration.rs"]
mod frame_iteration;

#[cfg(feature = "std")]
#[path = "integration/malformed.rs"]
mod malformed;

#[cfg(feature = "std")]
#[path = "integration/probe_parity.rs"]
mod probe_parity;

#[cfg(feature = "std")]
#[path = "integration/shared_contracts.rs"]
mod shared_contracts;

#[cfg(feature = "std")]
#[path = "integration/subscreen_transparency.rs"]
mod subscreen_transparency;

#[cfg(feature = "std")]
#[path = "integration/sweep_regressions.rs"]
mod sweep_regressions;

#[cfg(all(feature = "std", feature = "zenquant"))]
#[path = "integration/encode_color_contract.rs"]
mod encode_color_contract;

#[cfg(any(
    feature = "zenquant",
    feature = "__quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
#[path = "integration/grayscale.rs"]
mod grayscale;

#[cfg(any(
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant",
    feature = "zenquant",
    feature = "__quantette"
))]
#[path = "integration/regression_643_653.rs"]
mod regression_643_653;

#[cfg(all(
    feature = "std",
    any(
        feature = "zenquant",
        feature = "__quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    )
))]
#[path = "integration/animation_streaming.rs"]
mod animation_streaming;

#[cfg(all(
    feature = "std",
    any(
        feature = "zenquant",
        feature = "__quantette",
        feature = "quantizr",
        feature = "imagequant",
        feature = "color_quant"
    )
))]
#[path = "integration/animation_timing.rs"]
mod animation_timing;

#[cfg(all(
    feature = "std",
    any(
        feature = "zenquant",
        feature = "__quantette",
        feature = "quantizr",
        feature = "imagequant",
        feature = "color_quant"
    )
))]
#[path = "integration/pulse.rs"]
mod pulse;

#[cfg(all(
    feature = "std",
    any(
        feature = "zenquant",
        feature = "__quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    )
))]
#[path = "integration/sweep_validate.rs"]
mod sweep_validate;
