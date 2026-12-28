//! One-shot GIF encode request (`EncodeRequest<'a>`).
//!
//! Strictly one-shot: accepts an optional [`Pulse`] and consumes `self` immediately.
//! For multi-call streaming without stored pulses, construct [`Encoder::new`] or [`crate::RawEncoder::new`] directly.

use how_far::Pulse;
use whereat::at;

use super::encoder::EncoderCore;
use super::{Encoder, GifEncoderConfig};
use crate::error::{GifError, Result};
use crate::limits::Limits;
use crate::quantize::Quantizer;
use crate::types::{EncodedGif, FrameInput};

/// One-shot GIF encode request bound to a [`GifEncoderConfig`].
pub struct EncodeRequest<'a> {
    config: &'a GifEncoderConfig,
    limits: Option<&'a Limits>,
    pulse: Option<&'a dyn Pulse>,
    quantizer: Option<&'a dyn Quantizer>,
}

impl<'a> EncodeRequest<'a> {
    /// Create a one-shot encode request from a [`GifEncoderConfig`].
    #[must_use]
    pub const fn new(config: &'a GifEncoderConfig) -> Self {
        Self {
            config,
            limits: None,
            pulse: None,
            quantizer: None,
        }
    }

    /// Override limits for this encode request.
    #[must_use]
    pub const fn with_limits(mut self, limits: &'a Limits) -> Self {
        self.limits = Some(limits);
        self
    }

    /// Attach a cooperative cancellation / progress pulse for this request.
    #[must_use]
    pub const fn with_pulse(mut self, pulse: &'a dyn Pulse) -> Self {
        self.pulse = Some(pulse);
        self
    }

    /// Supply a custom stateless [`Quantizer`] implementation for this request.
    #[must_use]
    pub const fn with_quantizer(mut self, quantizer: &'a dyn Quantizer) -> Self {
        self.quantizer = Some(quantizer);
        self
    }

    /// One-shot encode a single frame.
    pub fn encode_frame(self, frame: FrameInput<'_>) -> Result<EncodedGif> {
        self.encode_frames(core::slice::from_ref(&frame))
    }

    /// One-shot encode a slice of animation frames.
    pub fn encode_frames(self, frames: &[FrameInput<'_>]) -> Result<EncodedGif> {
        let Some(first) = frames.first() else {
            return Err(at!(GifError::InvalidEncoderState {
                message: "cannot encode a GIF with no frames",
            }));
        };
        let mut cfg = self.config.clone();
        if let Some(limits) = self.limits {
            cfg = cfg.with_limits(limits.clone());
        }
        if let Some(q) = self.quantizer {
            let mut encoder =
                EncoderCore::with_borrowed_quantizer(first.width(), first.height(), cfg, q)?;
            for frame in frames {
                encoder.add_frame(frame.clone(), self.pulse)?;
            }
            encoder.finish(self.pulse)
        } else {
            let mut encoder = Encoder::new(first.width(), first.height(), cfg)?;
            for frame in frames {
                encoder.add_frame(frame.clone(), self.pulse)?;
            }
            encoder.finish(self.pulse)
        }
    }
}
