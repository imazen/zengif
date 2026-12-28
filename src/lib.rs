//! # zengif
//!
//! Pure safe-Rust GIF codec with zero-trust resource limits, streaming decode/encode,
//! wire-level pre-indexed encoding (`RawEncoder`), full animation transparency support,
//! and `no_std + alloc` compatibility.
//!
//! ## Quick Start
//!
//! ### Decoding
//!
//! ```rust,no_run
//! use zengif::{DecodeEvent, IncrementalDecoder, Limits};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let data = std::fs::read("animation.gif")?;
//! let mut decoder = IncrementalDecoder::new(Limits::default());
//! let mut remaining = data.as_slice();
//! loop {
//!     let outcome = decoder.push(remaining, None)?;
//!     remaining = &remaining[outcome.consumed()..];
//!     match outcome.event() {
//!         DecodeEvent::Frame { delay, .. } => {
//!             let frame = decoder.frame().expect("frame event provides pixels");
//!             println!("{}×{} for {} cs", frame.width(), frame.height(), delay);
//!         }
//!         DecodeEvent::NeedInput => {
//!             decoder.finish(None)?;
//!             break;
//!         }
//!         DecodeEvent::Done => break,
//!         _ => {}
//!     }
//! }
//! # Ok(())
//! # }
//! ```
//!
//! ### Pre-Indexed Encoding (`RawEncoder`)
//!
//! ```rust,no_run
//! use zengif::{DisposalMethod, Palette, RawEncoder, RawEncoderConfig, RawFrameRef, Repeat};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let palette = Palette::new(vec![[255, 0, 0], [0, 255, 0]])?;
//! let config = RawEncoderConfig::new(2, 2)?
//!     .with_global_palette(palette)
//!     .with_repeat(Repeat::Infinite);
//! let mut encoder = RawEncoder::new(config)?;
//! let indices = [0u8, 1, 1, 0];
//! let frame = RawFrameRef::new(2, 2, &indices)?
//!     .with_delay(10)
//!     .with_disposal(DisposalMethod::Background);
//! encoder.add_frame(frame, None)?;
//! let encoded = encoder.finish(None)?;
//! std::fs::write("output.gif", encoded.data())?;
//! # Ok(())
//! # }
//! ```
//!
//! ### High-Level Quantizing Encoding (`Encoder` / `EncodeRequest`)
//!
//! ```rust,no_run
//! use zengif::{EncodeRequest, FrameInput, GifEncoderConfig, Palette, Repeat, Rgba};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let config = GifEncoderConfig::new().with_repeat(Repeat::Infinite);
//! let pixels = vec![Rgba::rgb(255, 0, 0); 100 * 100];
//! let palette = Palette::from_rgb_bytes(&[255, 0, 0, 0, 0, 0])?;
//! let frame = FrameInput::from_rgba(100, 100, 10, &pixels)?
//!     .with_remap_palette(palette.as_ref());
//! let encoded = EncodeRequest::new(&config).encode_frame(frame)?;
//! std::fs::write("output.gif", encoded.data())?;
//! # Ok(())
//! # }
//! ```

#![cfg_attr(not(feature = "std"), no_std)]
#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![warn(clippy::all)]

#[macro_use]
extern crate alloc;

// Crate info for whereat error tracing
whereat::define_at_crate_info!();

// Internal modules
mod alloc_util;
mod codec;
mod decode;
/// GIF source analysis and re-encoding recommendations.
pub mod detect;
mod disposal;
mod encode;
mod error;
mod gif;
pub mod heuristics;
#[cfg(feature = "inventory")]
mod inventory;
mod limits;
mod quantize;
mod screen;
#[doc(hidden)]
pub use screen::__bench_expand;
mod stats;
mod stop;
mod types;

/// Sweep-plan construction over the encoder knob space.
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
pub mod sweep;

// Public API — Decode
pub use decode::{
    DecodeEvent, DecodeRequest, IncrementalDecoder, PushOutcome, decode_gif, decode_gif_with,
};
#[cfg(feature = "std")]
pub use decode::{Decoder, FrameIterator};

// Public API — Encode
#[cfg(all(feature = "std", feature = "__expert"))]
pub use encode::InternalParams;
pub use encode::{
    EncodeRequest, Encoder, EncoderConfig, GifEncoderConfig, RawEncoder, RawEncoderConfig,
    encode_gif, encode_raw_gif,
};

// Public API — Errors & Limits
pub use error::{DecodeError, EncodeError, GifError, Result};
pub use limits::{FrameBounds, Limits};

// Public API — Quantization
#[cfg(feature = "color_quant")]
pub use quantize::ColorQuantQuantizer;
#[cfg(feature = "imagequant")]
pub use quantize::ImagequantQuantizer;
#[cfg(feature = "__quantette")]
#[doc(hidden)]
pub use quantize::QuantetteQuantizer;
#[cfg(feature = "quantizr")]
pub use quantize::QuantizrQuantizer;
#[cfg(feature = "zenquant")]
pub use quantize::ZenquantQuantizer;
pub use quantize::{
    QuantizeConfig, QuantizedFrame, Quantizer, QuantizerBackend, SharedPaletteRemapper,
};

// Public API — Compositing Screen
pub use screen::{Screen, ScreenBuilder};

// Public API — Core Types
pub use types::{
    ComposedFrame, ComposedFrameRef, DisposalMethod, EncodedGif, EncodedGifInfo, FrameInput,
    FrameStep, GifDecodeOutput, Metadata, Palette, PaletteRef, RawFrame, RawFrameRef, Repeat, Rgba,
};

// Public API — zencodec Implementations
pub use codec::{
    DecoderConfig, GifAnimationFrameDecoder, GifAnimationFrameEncoder, GifCustomParams,
    GifDecodeJob, GifDecoder, GifDecoderConfig, GifEncodeJob, GifEncoder, GifStreamingDecoder,
};
