//! Streaming GIF encoder.

#[cfg(all(feature = "zenquant", not(feature = "std")))]
use alloc::boxed::Box;
use alloc::vec::Vec;

#[cfg(any(
    feature = "zenquant",
    feature = "quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
use super::config::default_buffer_frames;
#[cfg(any(
    feature = "zenquant",
    feature = "quantette",
    feature = "imagequant",
    feature = "quantizr",
    feature = "color_quant"
))]
use super::palette::compute_remap_rmse;
use super::palette::{ScratchBuffer, compute_frame_diff_pooled};
use super::{EncodeRequest, EncoderConfig};
use crate::gif;
use crate::stop::AnimationStops;
use crate::{
    GifError, Limits, Result, Stats,
    types::{FrameInput, Metadata, Repeat, Rgba},
};
use alloc::borrow::Cow;
use enough::Stop;
use whereat::at;

fn rgba(buf: &zenpixels::PixelBuf) -> &[Rgba] {
    buf.as_contiguous_transmute()
        .expect("packed RGBA encode canvas")
}

struct PackedFrame {
    pixels: zenpixels::PixelBuf,
    width: u16,
    height: u16,
    delay: u16,
    palette: Option<crate::Palette>,
}

/// Streaming GIF encoder.
///
/// Created via [`EncodeRequest::build()`]. Add frames progressively with [`add_frame()`](Self::add_frame),
/// then call [`finish()`](Self::finish) to get the encoded GIF bytes.
///
/// The encoder handles:
/// - Progressive frame encoding (no need to buffer all frames)
/// - Memory tracking and limits
/// - Cancellation support
/// - Frame differencing for smaller output
/// - Optional shared palette computation
///
/// # Example
///
/// ```no_run
/// use zengif::{EncodeRequest, EncoderConfig, FrameInput, Limits, Rgba};
/// use enough::Unstoppable;
///
/// let config = EncoderConfig::new();
/// let limits = Limits::default();
///
/// let mut encoder = EncodeRequest::new(&config, 100, 100)
///     .limits(&limits)
///     .stop(&Unstoppable)
///     .build()?;
///
/// // Add frames one at a time
/// for i in 0..10 {
///     let pixels = vec![Rgba::rgb((i * 25) as u8, 0, 0); 10000];
///     encoder.add_frame(FrameInput::new(100, 100, 10, pixels))?;
/// }
///
/// let output = encoder.finish()?;
/// # Ok::<(), whereat::At<zengif::GifError>>(())
/// ```
pub struct Encoder<'a> {
    /// Underlying gif encoder writing to internal buffer.
    /// Created lazily when shared_palette is true.
    encoder: Option<gif::Encoder<Vec<u8>>>,

    /// Internal buffer for GIF output.
    /// The gif::Encoder writes to this, or we hold it until encoder is created.
    buffer: Vec<u8>,

    /// Canvas width.
    width: u16,

    /// Canvas height.
    height: u16,

    /// Whether the encoder was created with a non-empty global color table.
    /// When true, frames with the same palette can use `palette: None`.
    has_global_palette: bool,

    /// Configuration (borrowed or owned).
    config: Cow<'a, EncoderConfig>,

    /// Previous frame for transparency optimization.
    previous_frame: Option<zenpixels::PixelBuf>,

    /// One full display canvas of lookahead: GIF erasure is specified on
    /// the preceding frame, before the next frame's transparent pixels draw.
    pending_frame: Option<PackedFrame>,
    first_frame_has_alpha: Option<bool>,

    /// Frame index.
    frame_index: usize,

    /// Limits configuration (borrowed or owned).
    limits: Cow<'a, Limits>,

    /// Stats tracker.
    stats: Stats,

    /// Cancellation checker (borrowed from request).
    stop: &'a dyn Stop,

    /// Whether the repeat extension has been written.
    repeat_written: bool,

    /// Output bytes already handed out through
    /// [`consume_output`](Self::consume_output) or
    /// [`take_output`](Self::take_output), for the output-size limit.
    handed_out: u64,

    /// Buffered frames for shared palette mode.
    /// Frames are buffered until limits are reached, then palette is built.
    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    buffered_frames: Vec<PackedFrame>,

    /// Current buffered memory in bytes.
    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    buffered_bytes: usize,

    /// Shared palette (computed once buffer limits are reached).
    /// Once set, all subsequent frames use this palette.
    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    computed_palette: Option<Vec<u8>>,

    /// Quantizer instance for shared palette mode.
    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    quantizer: Box<dyn crate::quantize::QuantizerTrait>,

    /// Exact grayscale palette, set when the stream is detected as grayscale.
    ///
    /// When `Some`, frames are remapped against this exact palette instead of
    /// running the general RGBA quantizer (see `quantize::grayscale`). In
    /// shared-palette mode it is the global gray table; the configured
    /// `quantizer` stays intact for the hybrid per-frame fallback path used by
    /// any non-gray outlier frame.
    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    gray_mode: Option<crate::quantize::grayscale::GrayPalette>,

    /// Reusable scratch buffer to avoid per-frame allocations.
    scratch: ScratchBuffer,

    /// Cumulative animation duration in milliseconds (for max_animation_ms enforcement).
    cumulative_duration_ms: u64,

    /// A failed encode may have emitted a partial frame; it cannot be resumed.
    failed: bool,
}

impl<'a> Encoder<'a> {
    /// Create encoder from request (internal constructor).
    pub(crate) fn from_request(req: EncodeRequest<'a>) -> Result<Self> {
        Self::build_encoder(
            Cow::Borrowed(req.config),
            req.width,
            req.height,
            Cow::Borrowed(req.limits),
            req.stop,
        )
    }

    /// Core constructor shared by `from_request` and `from_metadata`.
    ///
    /// Accepts `Cow` for config and limits so callers can pass either
    /// borrowed references (normal path) or owned values (round-trip path)
    /// without leaking memory.
    pub(crate) fn build_encoder(
        config: Cow<'a, EncoderConfig>,
        width: u16,
        height: u16,
        limits: Cow<'a, Limits>,
        stop: &'a dyn Stop,
    ) -> Result<Self> {
        // Check cancellation
        stop.check().map_err(|r| at!(GifError::Cancelled(r)))?;

        // Validate dimensions
        limits.check_dimensions(width, height)?;

        let stats = Stats::new();

        // Determine if we should defer encoder creation.
        #[cfg(any(
            feature = "zenquant",
            feature = "quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        ))]
        let defer_encoder = config.shared_palette && config.global_palette.is_none();
        #[cfg(not(any(
            feature = "zenquant",
            feature = "quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        )))]
        let defer_encoder = false;

        let (encoder, buffer, has_global_palette) = if defer_encoder {
            // Defer encoder creation until palette is computed
            (None, Vec::new(), false)
        } else {
            // Create encoder immediately
            let global_pal_bytes = config
                .global_palette
                .as_ref()
                .map(|p| p.iter().flat_map(|c| [c.r, c.g, c.b]).collect::<Vec<u8>>())
                .unwrap_or_default();

            let has_global = !global_pal_bytes.is_empty();

            let mut enc = gif::Encoder::new(Vec::new(), width, height, &global_pal_bytes)
                .map_err(|e| at!(GifError::from_gif_encode(e)))?;

            enc.set_repeat(match config.repeat {
                Repeat::Once => gif::Repeat::Finite(0),
                Repeat::Infinite => gif::Repeat::Infinite,
                Repeat::Count(n) => gif::Repeat::Finite(n),
            })
            .map_err(|e| at!(GifError::from_gif_encode(e)))?;

            (Some(enc), Vec::new(), has_global)
        };

        let backend = config.resolve_quantizer_backend()?;
        #[cfg(any(
            feature = "zenquant",
            feature = "quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        ))]
        let quantizer = match backend {
            #[cfg(feature = "zenquant")]
            Some(crate::quantize::QuantizerBackend::Zenquant) => {
                Box::new(crate::quantize::ZenquantQuantizer::with_settings(
                    config.zenquant_sample_cap,
                    config.zenquant_max_colors,
                )) as Box<dyn crate::quantize::QuantizerTrait>
            }
            other => other
                .and_then(|backend| backend.create_quantizer())
                .expect("quantizer resolution selects a compiled backend"),
        };
        #[cfg(not(any(
            feature = "zenquant",
            feature = "quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        )))]
        let _ = backend;

        Ok(Self {
            encoder,
            buffer,
            width,
            height,
            has_global_palette,
            config,
            previous_frame: None,
            pending_frame: None,
            first_frame_has_alpha: None,
            frame_index: 0,
            limits,
            stats,
            stop,
            repeat_written: false,
            handed_out: 0,
            #[cfg(any(
                feature = "zenquant",
                feature = "quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            ))]
            buffered_frames: Vec::new(),
            #[cfg(any(
                feature = "zenquant",
                feature = "quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            ))]
            buffered_bytes: 0,
            #[cfg(any(
                feature = "zenquant",
                feature = "quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            ))]
            computed_palette: None,
            #[cfg(any(
                feature = "zenquant",
                feature = "quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            ))]
            quantizer,
            #[cfg(any(
                feature = "zenquant",
                feature = "quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            ))]
            gray_mode: None,
            scratch: ScratchBuffer::default(),
            cumulative_duration_ms: 0,
            failed: false,
        })
    }

    // Check cancellation

    /// Create an encoder from metadata.
    ///
    /// This preserves the original global palette if available, and uses
    /// round-trip optimized settings (zero dithering) to minimize bloat.
    ///
    /// The config is constructed internally and owned by the encoder, so
    /// no external `EncoderConfig` reference is needed.
    #[allow(deprecated)] // quantizer_backend is deprecated
    pub fn from_metadata(
        metadata: &Metadata,
        limits: &'a Limits,
        stop: &'a dyn Stop,
    ) -> Result<Self> {
        let config = EncoderConfig {
            repeat: metadata.repeat,
            quantizer_preference: None,
            global_palette: metadata
                .global_palette
                .as_ref()
                .map(|p| p.colors().to_vec()),
            use_transparency: true,
            #[cfg(any(
                feature = "zenquant",
                feature = "quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            ))]
            quality: 100, // Max quality for round-trip
            #[cfg(any(
                feature = "zenquant",
                feature = "quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            ))]
            dithering: 0.0, // No dithering for round-trip (already dithered)
            #[cfg(any(
                feature = "zenquant",
                feature = "quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            ))]
            shared_palette: false, // Will use global if available
            #[cfg(any(
                feature = "zenquant",
                feature = "quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            ))]
            max_buffer_frames: default_buffer_frames(metadata.width, metadata.height),
            #[cfg(any(
                feature = "zenquant",
                feature = "quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            ))]
            max_buffer_bytes: 64 * 1024 * 1024,
            #[cfg(any(
                feature = "zenquant",
                feature = "quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            ))]
            quantizer_backend: crate::quantize::QuantizerBackend::default(),
            #[cfg(any(
                feature = "zenquant",
                feature = "quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            ))]
            quantizer: None,
            #[cfg(any(
                feature = "zenquant",
                feature = "quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            ))]
            palette_error_threshold: None, // Round-trip: always use global palette

            lossy_tolerance: 0, // Lossless for round-trip
            #[cfg(feature = "zenquant")]
            zenquant_sample_cap: None,
            #[cfg(feature = "zenquant")]
            zenquant_max_colors: 256,
        };

        // Use Cow::Owned so the config is owned by the encoder and
        // dropped when the encoder is dropped -- no memory leak.
        Self::build_encoder(
            Cow::Owned(config),
            metadata.width,
            metadata.height,
            Cow::Borrowed(limits),
            stop,
        )
    }

    /// Get the encoder configuration.
    pub fn config(&self) -> &EncoderConfig {
        &self.config
    }

    /// Get the stats.
    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// Get the current frame index.
    pub fn frame_index(&self) -> usize {
        self.frame_index + usize::from(self.pending_frame.is_some())
    }

    /// Ensure the gif encoder is created, using the given palette as global color table.
    /// If the encoder already exists, this is a no-op.
    fn ensure_encoder_created(&mut self, global_palette: &[u8]) -> Result<()> {
        if self.encoder.is_some() {
            return Ok(());
        }
        let buffer = core::mem::take(&mut self.buffer);

        self.has_global_palette = !global_palette.is_empty();
        let enc = gif::Encoder::new(buffer, self.width, self.height, global_palette)
            .map_err(|e| at!(GifError::from_gif_encode(e)))?;
        self.encoder = Some(enc);
        Ok(())
    }

    /// Get a mutable reference to the gif encoder, creating it if needed.
    fn encoder_mut(&mut self) -> Result<&mut gif::Encoder<Vec<u8>>> {
        if self.encoder.is_none() {
            // Non-deferred path: create with config's global palette or empty
            let global_palette_bytes: Vec<u8> = self
                .config
                .global_palette
                .as_ref()
                .map(|p| p.iter().flat_map(|c| [c.r, c.g, c.b]).collect::<Vec<u8>>())
                .unwrap_or_default();
            self.ensure_encoder_created(&global_palette_bytes)?;
        }
        Ok(self.encoder.as_mut().unwrap())
    }

    /// Write the repeat extension if needed.
    fn ensure_repeat_written(&mut self) -> Result<()> {
        if self.repeat_written {
            return Ok(());
        }

        let repeat = match self.config.repeat {
            Repeat::Once => return Ok(()), // No extension needed
            Repeat::Infinite => gif::Repeat::Infinite,
            Repeat::Count(n) => gif::Repeat::Finite(n),
        };

        self.encoder_mut()?
            .write_extension(gif::ExtensionData::Repetitions(repeat))
            .map_err(|e| at!(GifError::from_gif_encode(e)))?;

        self.repeat_written = true;
        Ok(())
    }

    /// Add a frame to the animation.
    ///
    /// The frame pixels must match the encoder dimensions.
    ///
    /// When `shared_palette` is enabled, frames are buffered until buffer
    /// limits are reached, then the palette is computed and all frames are
    /// encoded with one canvas of lookahead. Subsequent frames retain that
    /// one-canvas delay so transparency can clear the preceding display.
    pub fn add_frame(&mut self, input: FrameInput) -> Result<()> {
        self.add_frame_with_stop(input, &enough::Unstoppable)
    }

    /// Add a frame while also polling a token scoped to this call. Both this
    /// token and the request token reach palette construction and quantization.
    /// Invalid dimensions or limits reject before acceptance. An encode failure
    /// poisons this writer because it may have emitted partial output.
    pub fn add_frame_with_stop(&mut self, input: FrameInput, stop: &dyn Stop) -> Result<()> {
        self.add_prepared_frame(stop, input.width, input.height, input.pixels.len(), || {
            let pixels = zenpixels::PixelBuf::from_pod_bytes(
                input.pixels,
                input.width.into(),
                input.height.into(),
                zenpixels::PixelFormat::RGBA8_SRGB,
            )
            .expect("validated dimensions match the packed RGBA allocation");
            PackedFrame {
                pixels,
                width: input.width,
                height: input.height,
                delay: input.delay,
                palette: input.palette,
            }
        })
    }

    pub(crate) fn add_pixel_frame(
        &mut self,
        pixels: zenpixels::PixelBuf,
        width: u16,
        height: u16,
        delay: u16,
        stop: &dyn Stop,
    ) -> Result<()> {
        let len = rgba(&pixels).len();
        debug_assert_eq!(
            (pixels.width(), pixels.height()),
            (u32::from(width), u32::from(height))
        );
        self.add_prepared_frame(stop, width, height, len, || PackedFrame {
            pixels,
            width,
            height,
            delay,
            palette: None,
        })
    }

    fn add_prepared_frame(
        &mut self,
        stop: &dyn Stop,
        width: u16,
        height: u16,
        len: usize,
        prepare: impl FnOnce() -> PackedFrame,
    ) -> Result<()> {
        let stop = AnimationStops(self.stop, stop);
        let stop: &dyn Stop = &stop;
        if self.failed {
            return Err(at!(GifError::InvalidEncoderState {
                message: "GIF encoder failed during an earlier frame"
            }));
        }
        stop.check().map_err(|r| at!(GifError::Cancelled(r)))?;

        if width != self.width || height != self.height {
            return Err(at!(GifError::FrameDimensionMismatch {
                expected_width: self.width,
                expected_height: self.height,
                actual_width: width,
                actual_height: height,
            }));
        }
        let expected = usize::from(self.width) * usize::from(self.height);
        if len != expected {
            return Err(at!(GifError::FrameBufferLength {
                expected,
                actual: len
            }));
        }
        let input = prepare();

        // Check frame count (including buffered frames)
        // Count total frames including buffered ones
        #[cfg(any(
            feature = "zenquant",
            feature = "quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        ))]
        let total_frames = self.frame_index
            + usize::from(self.pending_frame.is_some())
            + self.buffered_frames.len();
        #[cfg(not(any(
            feature = "zenquant",
            feature = "quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        )))]
        let total_frames = self.frame_index + usize::from(self.pending_frame.is_some());
        self.limits.check_frame_count(total_frames as u64)?;

        // Check cumulative animation duration (delay is in centiseconds)
        let frame_ms = input.delay as u64 * 10;
        let duration = self
            .cumulative_duration_ms
            .checked_add(frame_ms)
            .ok_or_else(|| {
                at!(GifError::InvalidEncoderState {
                    message: "animation duration overflow"
                })
            })?;
        self.limits.check_animation_duration(duration)?;

        let result = self.accept_frame(input, stop);
        if result.is_ok() {
            self.cumulative_duration_ms = duration;
        } else {
            self.failed = true;
        }
        result
    }

    fn accept_frame(&mut self, input: PackedFrame, stop: &dyn Stop) -> Result<()> {
        if self.first_frame_has_alpha.is_none() {
            self.first_frame_has_alpha = Some(rgba(&input.pixels).iter().any(|p| p.a < 255));
        }
        // Handle shared palette buffering mode
        #[cfg(any(
            feature = "zenquant",
            feature = "quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        ))]
        if self.config.shared_palette && self.computed_palette.is_none() {
            return self.buffer_frame(input, stop);
        }

        // Direct encode mode
        self.queue_frame(input, false, stop)
    }

    /// Buffer a frame for later encoding with shared palette.
    ///
    /// # Limits
    ///
    /// Buffered frames are charged against `Limits::max_memory` via
    /// `Stats::try_alloc`. This prevents a malicious caller from forcing
    /// unbounded retained memory by setting `EncoderConfig::shared_palette`,
    /// a large `max_buffer_bytes`, and feeding a long animation; the
    /// per-request memory budget now caps total live buffered pixels too.
    ///
    /// `usize` arithmetic on `frame_bytes` and the running buffered total uses
    /// checked operations so that an attacker-controlled
    /// `width * height * 4 * frame_count` cannot wrap and silently bypass the
    /// cap.
    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    fn buffer_frame(&mut self, input: PackedFrame, stop: &dyn Stop) -> Result<()> {
        // Compute buffered bytes for this frame with checked arithmetic.
        // pixels.len() is bounded by what the decoder/caller passed in, but on
        // 32-bit targets a 4096x4096 frame (16 M pixels × 4) overflows i32 and
        // — combined with a tampered FrameInput — could overflow usize.
        let frame_bytes = rgba(&input.pixels).len().checked_mul(4).ok_or_else(|| {
            at!(GifError::AllocationFailed {
                requested: u64::MAX
            })
        })?;

        // Charge against per-request memory limit BEFORE pushing onto the
        // buffer. try_alloc both enforces `Limits::max_memory` and updates
        // Stats so peak/current reflect retained buffered frames.
        self.stats.try_alloc(frame_bytes, &self.limits)?;

        // Update running total with checked add so a long animation can't
        // wrap buffered_bytes and skip the should_flush trigger.
        let new_total = self
            .buffered_bytes
            .checked_add(frame_bytes)
            .ok_or_else(|| {
                // Undo the stats charge so we don't leak tracking on the
                // overflow path.
                self.stats.track_dealloc(frame_bytes);
                at!(GifError::AllocationFailed {
                    requested: u64::MAX
                })
            })?;
        self.buffered_bytes = new_total;
        self.buffered_frames.push(input);

        // Check if buffer limits reached
        let should_flush = self.buffered_frames.len() >= self.config.max_buffer_frames
            || self.buffered_bytes >= self.config.max_buffer_bytes;

        if should_flush {
            self.flush_buffer(stop)?;
        }

        Ok(())
    }

    /// Build shared palette from buffered frames and encode them all.
    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    fn flush_buffer(&mut self, stop: &dyn Stop) -> Result<()> {
        use crate::quantize::QuantizeConfig;

        if self.buffered_frames.is_empty() {
            return Ok(());
        }

        stop.check().map_err(|r| at!(GifError::Cancelled(r)))?;

        // Build quantize config
        let quant_config = QuantizeConfig {
            quality: self.config.quality,
            dithering: self.config.dithering,
            use_background: self.config.use_transparency,
            max_palette_frames: None, // Use all buffered frames for palette
        };

        // Collect frame pixel references
        let frame_refs: Vec<&[Rgba]> = self
            .buffered_frames
            .iter()
            .map(|f| rgba(&f.pixels))
            .collect();

        // Grayscale fast path: when every buffered frame is grayscale, build an
        // exact gray palette directly and skip the RGBA quantizer's histogram +
        // k-means. Reserve a transparent slot only when MORE THAN ONE frame is
        // buffered (frame differencing between them introduces transparency).
        //
        // A single buffered frame needs no slot — even when it flushes mid-stream
        // because it exceeds `max_buffer_bytes` (a >64 MB single frame). The old
        // `!is_final` guard wrongly reserved a slot there, which pushed a full
        // 256-level grayscale image to 257 entries → `try_build` bailed to the
        // (lossy) quantizer. If more frames *do* arrive after such a flush, the
        // committed palette has no transparent slot, so `prepare_frame_quantized`
        // disables frame differencing for it (encodes full frames, still exact).
        let force_transparent = self.config.use_transparency && frame_refs.len() > 1;
        // The gray fast path is a LOSSLESS optimization, so engage it only for
        // lossless intent (quality 100). At lower quality the user asked for
        // lossy/smaller output, where the configured (rate-aware) quantizer
        // wins — the exact gray palette is byte-identical to the lossless
        // backends but larger than the lossy ones, so overriding them would
        // cost bytes (see benchmarks/grayscale_rd_2026-06-13.md).
        let gray = self
            .config
            .allows_exact_gray()
            .then(|| {
                crate::quantize::grayscale::GrayPalette::try_build(&frame_refs, force_transparent)
            })
            .flatten();
        let palette_bytes = if let Some(gray) = gray {
            let bytes = gray.palette_bytes().to_vec();
            self.gray_mode = Some(gray);
            bytes
        } else {
            // Build shared palette via the configured quantizer.
            self.quantizer.build_shared_palette(
                &frame_refs,
                self.width,
                self.height,
                &quant_config,
                stop,
            )?
        };

        // Create the gif encoder with the shared palette as global color table.
        // This avoids writing redundant local color tables on every frame.
        self.ensure_encoder_created(&palette_bytes)?;

        self.computed_palette = Some(palette_bytes);

        // Keep every buffered canvas charged until ownership is transferred
        // to the pending or previous frame, or the canvas is dropped.
        let frames = core::mem::take(&mut self.buffered_frames);
        self.buffered_bytes = 0;
        for frame_input in frames {
            self.queue_frame(frame_input, true, stop)?;
        }

        Ok(())
    }

    /// Retain one canvas so disposal can account for the next display.
    fn queue_frame(&mut self, input: PackedFrame, tracked: bool, stop: &dyn Stop) -> Result<()> {
        if !tracked {
            self.stats
                .try_alloc(rgba(&input.pixels).len() * 4, &self.limits)?;
        }
        if let Some(previous) = self.pending_frame.take() {
            let clear =
                super::needs_canvas_clear(rgba(&previous.pixels), rgba(&input.pixels), stop)?;
            self.write_pending_frame(previous, clear, stop)?;
        }
        self.pending_frame = Some(input);
        Ok(())
    }

    fn clear_previous(&mut self) {
        if let Some(previous) = self.previous_frame.take() {
            self.stats.track_dealloc(rgba(&previous).len() * 4);
        }
    }

    fn write_pending_frame(
        &mut self,
        input: PackedFrame,
        clear_after: bool,
        stop: &dyn Stop,
    ) -> Result<()> {
        stop.check().map_err(|r| at!(GifError::Cancelled(r)))?;
        self.ensure_repeat_written()?;
        if clear_after {
            // Background disposal only clears the encoded rectangle. Use a
            // full canvas when any later transparency could reveal old pixels.
            // Disabling differencing also disables quantizer background reuse.
            self.clear_previous();
        }
        let mut frame = self.prepare_frame(&input, stop)?;
        if clear_after {
            debug_assert_eq!(
                (frame.left, frame.top, frame.width, frame.height),
                (0, 0, self.width, self.height)
            );
            let configured: Vec<u8> = self
                .config
                .global_palette
                .as_ref()
                .map(|p| p.iter().flat_map(|c| [c.r, c.g, c.b]).collect())
                .unwrap_or_default();
            #[cfg(any(
                feature = "zenquant",
                feature = "quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            ))]
            let global = self.computed_palette.as_deref().unwrap_or(&configured);
            #[cfg(not(any(
                feature = "zenquant",
                feature = "quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            )))]
            let global = configured.as_slice();
            super::clear_disposal(&mut frame, global, stop)?;
        }
        stop.check().map_err(|r| at!(GifError::Cancelled(r)))?;
        self.encoder_mut()?
            .write_frame(&frame)
            .map_err(|e| at!(GifError::from_gif_encode(e)))?;
        stop.check().map_err(|r| at!(GifError::Cancelled(r)))?;
        self.clear_previous();
        if self.config.use_transparency && !clear_after {
            // The pending canvas's existing memory charge follows its owner.
            self.previous_frame = Some(input.pixels);
        } else {
            self.stats.track_dealloc(rgba(&input.pixels).len() * 4);
        }
        self.frame_index += 1;
        Ok(())
    }

    /// Prepare a frame for encoding.
    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    fn prepare_frame(
        &mut self,
        input: &PackedFrame,
        stop: &dyn Stop,
    ) -> Result<gif::Frame<'static>> {
        self.prepare_frame_quantized(input, stop)
    }

    /// Prepare a frame for encoding (no quantizer available).
    ///
    /// This path requires frames to have pre-computed palettes.
    #[cfg(not(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    )))]
    fn prepare_frame(
        &mut self,
        input: &PackedFrame,
        stop: &dyn Stop,
    ) -> Result<gif::Frame<'static>> {
        stop.check().map_err(|r| at!(GifError::Cancelled(r)))?;
        self.prepare_frame_passthrough(input)
    }

    /// Passthrough frame preparation - requires frames to have palettes already.
    ///
    /// Without a quantizer feature enabled, frames must have pre-computed palettes.
    /// This is typically used for round-trip encoding where the palette is preserved.
    #[cfg(not(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    )))]
    fn prepare_frame_passthrough(&mut self, input: &PackedFrame) -> Result<gif::Frame<'static>> {
        let global;
        let palette = match (&input.palette, &self.config.global_palette) {
            (Some(palette), _) => palette,
            (None, Some(colors)) if !colors.is_empty() => {
                global = crate::Palette::from_rgba(colors.clone());
                &global
            }
            _ => {
                return Err(at!(GifError::QuantizationFailed {
                    message: "no quantizer feature enabled and frame has no palette"
                }));
            }
        };

        // Check if we can optimize using frame differencing. Diff markers are
        // encoded as the palette's transparent entry — a caller palette with
        // NO transparent entry cannot represent them: map_pixels would
        // nearest-RGB the (0,0,0,0) markers onto the darkest opaque entry and
        // paint unchanged regions near-black (sweep issue #14). Whole frames
        // only for such palettes.
        let (frame_pixels, frame_left, frame_top, frame_width, frame_height) =
            if self.config.use_transparency && palette.find_transparent_index().is_some() {
                if let Some(ref prev) = self.previous_frame {
                    if let Some(diff) = compute_frame_diff_pooled(
                        rgba(&input.pixels),
                        rgba(prev),
                        input.width,
                        input.height,
                        self.config.lossy_tolerance,
                        &mut self.scratch,
                    ) {
                        (diff.pixels, diff.left, diff.top, diff.width, diff.height)
                    } else {
                        // No optimization - reuse frame_pixels buffer
                        self.scratch.frame_pixels.clear();
                        self.scratch
                            .frame_pixels
                            .extend_from_slice(rgba(&input.pixels));
                        (
                            core::mem::take(&mut self.scratch.frame_pixels),
                            0,
                            0,
                            input.width,
                            input.height,
                        )
                    }
                } else {
                    // First frame - no diff possible
                    self.scratch.frame_pixels.clear();
                    self.scratch
                        .frame_pixels
                        .extend_from_slice(rgba(&input.pixels));
                    (
                        core::mem::take(&mut self.scratch.frame_pixels),
                        0,
                        0,
                        input.width,
                        input.height,
                    )
                }
            } else {
                // Transparency disabled
                self.scratch.frame_pixels.clear();
                self.scratch
                    .frame_pixels
                    .extend_from_slice(rgba(&input.pixels));
                (
                    core::mem::take(&mut self.scratch.frame_pixels),
                    0,
                    0,
                    input.width,
                    input.height,
                )
            };

        let (pixels, transparent_index) = palette.map_pixels(&frame_pixels);

        // Return the frame_pixels buffer to scratch for reuse
        self.scratch.frame_pixels = frame_pixels;

        let frame = gif::Frame {
            left: frame_left,
            top: frame_top,
            width: frame_width,
            height: frame_height,
            delay: input.delay,
            dispose: gif::DisposalMethod::Keep,
            transparent: transparent_index,
            palette: input.palette.as_ref().map(crate::Palette::to_rgb_bytes),
            buffer: Cow::Owned(pixels),
            ..Default::default()
        };

        Ok(frame)
    }

    /// Frame preparation with imagequant quantization.
    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    fn prepare_frame_quantized(
        &mut self,
        input: &PackedFrame,
        stop: &dyn Stop,
    ) -> Result<gif::Frame<'static>> {
        use crate::quantize::QuantizeConfig;

        // Frame differencing marks unchanged pixels `a == 0`. A slot-less gray
        // palette can't represent those, so don't diff such a stream — keep
        // whole frames. (A frame that then still carries transparency, from the
        // source, is deferred to the quantizer below with full content to work
        // from, rather than a degenerate diff region.)
        let allow_diff = self.config.use_transparency
            && self
                .gray_mode
                .as_ref()
                .is_none_or(|g| g.transparent_index().is_some())
            // A caller-supplied pass-through palette without a transparent
            // entry cannot represent diff markers (sweep issue #14; same
            // rule as the gray-mode guard above).
            && input
                .palette
                .as_ref()
                .is_none_or(|p| p.find_transparent_index().is_some());

        // Check if we can optimize using frame differencing
        let (frame_pixels, frame_left, frame_top, frame_width, frame_height) = if allow_diff {
            if let Some(ref prev) = self.previous_frame {
                if let Some(diff) = compute_frame_diff_pooled(
                    rgba(&input.pixels),
                    rgba(prev),
                    input.width,
                    input.height,
                    self.config.lossy_tolerance,
                    &mut self.scratch,
                ) {
                    // Use the optimized diff region
                    (diff.pixels, diff.left, diff.top, diff.width, diff.height)
                } else {
                    // No optimization possible, use full frame with pooled buffer
                    self.scratch.frame_pixels.clear();
                    self.scratch
                        .frame_pixels
                        .extend_from_slice(rgba(&input.pixels));
                    (
                        core::mem::take(&mut self.scratch.frame_pixels),
                        0,
                        0,
                        input.width,
                        input.height,
                    )
                }
            } else {
                // First frame, no diff possible - use pooled buffer
                self.scratch.frame_pixels.clear();
                self.scratch
                    .frame_pixels
                    .extend_from_slice(rgba(&input.pixels));
                (
                    core::mem::take(&mut self.scratch.frame_pixels),
                    0,
                    0,
                    input.width,
                    input.height,
                )
            }
        } else {
            // Transparency optimization disabled - use pooled buffer
            self.scratch.frame_pixels.clear();
            self.scratch
                .frame_pixels
                .extend_from_slice(rgba(&input.pixels));
            (
                core::mem::take(&mut self.scratch.frame_pixels),
                0,
                0,
                input.width,
                input.height,
            )
        };

        // If frame has a palette, use it directly (pass-through mode)
        if let Some(ref palette) = input.palette {
            let (pixels, transparent_index) = palette.map_pixels(&frame_pixels);

            // Return buffer to scratch for reuse
            self.scratch.frame_pixels = frame_pixels;

            let palette_bytes = palette.to_rgb_bytes();

            let frame = gif::Frame {
                left: frame_left,
                top: frame_top,
                width: frame_width,
                height: frame_height,
                delay: input.delay,
                dispose: gif::DisposalMethod::Keep,
                transparent: transparent_index,
                palette: Some(palette_bytes),
                buffer: Cow::Owned(pixels),
                ..Default::default()
            };

            return Ok(frame);
        }

        let quant_config = QuantizeConfig {
            quality: self.config.quality,
            dithering: self.config.dithering,
            use_background: self.config.use_transparency,
            max_palette_frames: None,
        };

        // Use shared palette if available, otherwise per-frame quantization.
        // With hybrid mode (palette_error_threshold is Some), frames that
        // don't fit the shared palette well get their own local color table.
        let (palette_bytes, pixels, transparent_index, use_local_palette) =
            if self.computed_palette.is_some() {
                // Remap against the pre-computed shared palette. A grayscale
                // stream uses the exact gray palette (no color search);
                // everything else the configured quantizer.
                //
                // A gray palette can only represent a frame whose transparency
                // (a == 0, from source OR frame differencing) fits its reserved
                // slot. With no slot it would flatten transparent pixels to an
                // opaque gray, so such a frame is quantized independently
                // instead (`shared = None` → the per-frame fallback below).
                let shared = if let Some(ref gray) = self.gray_mode {
                    let representable = frame_pixels.iter().all(|p| {
                        if p.a == 0 {
                            gray.transparent_index().is_some()
                        } else {
                            p.r == p.g && p.g == p.b
                        }
                    });
                    representable.then(|| gray.remap(&frame_pixels))
                } else {
                    let background = self.previous_frame.as_ref().map(rgba);
                    Some(self.quantizer.quantize_frame_with_palette_with_stop(
                        &frame_pixels,
                        frame_width,
                        frame_height,
                        background,
                        &quant_config,
                        stop,
                    )?)
                };

                // Fall back to an independent per-frame palette when the shared
                // palette can't represent the frame at all, or (hybrid mode)
                // remaps it past the error threshold. For an exact gray remap
                // RMSE is ~0, so the threshold never fires there.
                let needs_per_frame = match &shared {
                    None => true,
                    Some(q) => self.config.palette_error_threshold.is_some_and(|t| {
                        compute_remap_rmse(&frame_pixels, &q.pixels, &q.palette) > t
                    }),
                };

                if needs_per_frame {
                    let background = self.previous_frame.as_ref().map(rgba);
                    let per_frame = self.quantizer.quantize_frame_with_stop(
                        &frame_pixels,
                        frame_width,
                        frame_height,
                        background,
                        &quant_config,
                        stop,
                    )?;
                    (
                        per_frame.palette,
                        per_frame.pixels,
                        per_frame.transparent_index,
                        true,
                    )
                } else {
                    let q = shared.expect("shared is Some when needs_per_frame is false");
                    // A backend can return an independent palette when the
                    // shared one has no visible entries. Never interpret its
                    // indices against the old global table.
                    let local = self.computed_palette.as_deref() != Some(q.palette.as_slice());
                    (q.palette, q.pixels, q.transparent_index, local)
                }
            } else {
                // Per-frame quantization (no shared palette). At lossless intent
                // (quality 100) try the exact gray fast path first; at lower
                // quality the configured (lossy, rate-aware) quantizer is what the
                // user asked for and is smaller, so the gray path stays out of the
                // way (see benchmarks/grayscale_rd_2026-06-13.md).
                let gray = self
                    .config
                    .allows_exact_gray()
                    .then(|| crate::quantize::grayscale::try_quantize_frame(&frame_pixels))
                    .flatten();
                let quantized = if let Some(gray) = gray {
                    gray
                } else {
                    let background = self.previous_frame.as_ref().map(rgba);
                    self.quantizer.quantize_frame_with_stop(
                        &frame_pixels,
                        frame_width,
                        frame_height,
                        background,
                        &quant_config,
                        stop,
                    )?
                };
                (
                    quantized.palette,
                    quantized.pixels,
                    quantized.transparent_index,
                    true,
                )
            };

        // Backend-independent guard (sweep issue #14): transparent pixels in
        // the prepared frame — frame-diff markers (a == 0) or source
        // transparency — MUST come back mapped to a transparent index. If the
        // backend could not represent them (shared palette without a reserved
        // slot), shipping this frame would paint unchanged/transparent regions
        // with an opaque color. Re-encode the FULL frame independently instead.
        let had_transparent = frame_pixels.iter().any(|p| p.a < 128);
        let (palette_bytes, pixels, transparent_index, use_local_palette, geom) =
            if had_transparent && transparent_index.is_none() {
                self.scratch.frame_pixels = frame_pixels;
                let background = self.previous_frame.as_ref().map(rgba);
                let per_frame = self.quantizer.quantize_frame_with_stop(
                    rgba(&input.pixels),
                    input.width,
                    input.height,
                    background,
                    &quant_config,
                    stop,
                )?;
                // The redo may still lack a transparent index if the SOURCE
                // itself had transparency the backend cannot express; that is
                // a hard error rather than silent corruption.
                if rgba(&input.pixels).iter().any(|p| p.a < 128)
                    && per_frame.transparent_index.is_none()
                {
                    return Err(at!(GifError::QuantizationFailed {
                        message: "quantizer produced no transparent index for transparent input"
                    }));
                }
                (
                    per_frame.palette,
                    per_frame.pixels,
                    per_frame.transparent_index,
                    true,
                    (0u16, 0u16, input.width, input.height),
                )
            } else {
                self.scratch.frame_pixels = frame_pixels;
                (
                    palette_bytes,
                    pixels,
                    transparent_index,
                    use_local_palette,
                    (frame_left, frame_top, frame_width, frame_height),
                )
            };
        let (frame_left, frame_top, frame_width, frame_height) = geom;

        // If we're using the global color table and the shared palette was
        // accurate enough, omit the local color table to save ~768 bytes.
        let frame_palette = if self.has_global_palette && !use_local_palette {
            None
        } else {
            Some(palette_bytes)
        };

        let frame = gif::Frame {
            left: frame_left,
            top: frame_top,
            width: frame_width,
            height: frame_height,
            delay: input.delay,
            dispose: gif::DisposalMethod::Keep,
            transparent: transparent_index,
            palette: frame_palette,
            buffer: Cow::Owned(pixels),
            ..Default::default()
        };

        Ok(frame)
    }

    /// Encoded bytes written so far and not yet handed out.
    ///
    /// The encoder can retain a frame for disposal lookahead, or several while
    /// building a shared palette. Drain available bytes with [`consume_output`](Self::consume_output) or
    /// [`take_output`](Self::take_output), and [`finish`](Self::finish)
    /// returns only the rest.
    pub fn pending_output(&self) -> &[u8] {
        match &self.encoder {
            Some(enc) => enc.get_ref(),
            None => &self.buffer,
        }
    }

    /// Mark the first `n` pending bytes as handed out (clamped to what is
    /// pending).
    pub fn consume_output(&mut self, n: usize) {
        let out = match &mut self.encoder {
            Some(enc) => enc.get_mut(),
            None => &mut self.buffer,
        };
        let n = n.min(out.len());
        if n == out.len() {
            out.clear();
        } else {
            out.drain(..n);
        }
        self.handed_out += n as u64;
    }

    /// Append the pending bytes to `into` and mark them handed out. With
    /// `into` empty, the output buffer itself moves into it.
    pub fn take_output(&mut self, into: &mut Vec<u8>) {
        let out = match &mut self.encoder {
            Some(enc) => enc.get_mut(),
            None => &mut self.buffer,
        };
        self.handed_out += out.len() as u64;
        if into.is_empty() {
            core::mem::swap(into, out);
        } else {
            into.extend_from_slice(out);
            out.clear();
        }
    }

    /// Bytes handed out so far.
    pub fn handed_out(&self) -> u64 {
        self.handed_out
    }

    /// The most added frames whose bytes are not yet pending. The newest
    /// input canvas is always retained, because its disposal depends on the
    /// next frame. With a shared palette, frames also wait (at most
    /// `max_buffer_frames - 1` of them) until the palette is built, and the
    /// flush keeps the newest as that lookahead.
    pub(crate) fn max_held_frames(&self) -> usize {
        #[cfg(any(
            feature = "zenquant",
            feature = "quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        ))]
        if self.config.shared_palette && self.computed_palette.is_none() {
            return self.config.max_buffer_frames.saturating_sub(1).max(1);
        }
        1
    }

    /// Finish encoding and return the bytes not yet handed out (the whole
    /// file when nothing was taken).
    ///
    /// If there are buffered frames (from shared palette mode), they are
    /// encoded before finishing.
    pub fn finish(self) -> Result<Vec<u8>> {
        self.finish_with_stop(&enough::Unstoppable)
    }

    /// Finish while polling both the request token and this call's token.
    /// Pending shared-palette frames are quantized with these tokens too.
    #[allow(unused_mut)]
    pub fn finish_with_stop(mut self, stop: &dyn Stop) -> Result<Vec<u8>> {
        let stop = AnimationStops(self.stop, stop);
        let stop: &dyn Stop = &stop;
        stop.check().map_err(|r| at!(GifError::Cancelled(r)))?;
        if self.failed {
            return Err(at!(GifError::InvalidEncoderState {
                message: "cannot finish a failed GIF encoder"
            }));
        }
        // Flush any remaining buffered frames
        #[cfg(any(
            feature = "zenquant",
            feature = "quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        ))]
        self.flush_buffer(stop)?;

        if let Some(input) = self.pending_frame.take() {
            // The last disposal also applies when playback loops to frame zero.
            self.write_pending_frame(input, self.first_frame_has_alpha.unwrap_or(false), stop)?;
        }

        // If the encoder was never created (0 frames with deferred shared-
        // palette creation), both the pending buffer AND self.encoder are
        // empty — the old `.expect()` panicked here (sweep issue #14).
        let mut output = if let Some(encoder) = self.encoder {
            encoder
                .into_inner()
                .map_err(|e| at!(GifError::from_gif_encode(e)))?
        } else if !self.buffer.is_empty() || self.handed_out > 0 {
            self.buffer
        } else {
            return Err(at!(GifError::InvalidEncoderState {
                message: "cannot finish a GIF with no frames"
            }));
        };

        // Ensure GIF trailer byte is present.
        if output.last() != Some(&0x3B) {
            output.push(0x3B);
        }

        // Check the whole file's size against limits, bytes already handed
        // out included.
        self.limits
            .check_output_bytes(self.handed_out + output.len() as u64)?;

        stop.check().map_err(|r| at!(GifError::Cancelled(r)))?;

        Ok(output)
    }
}

// OLD impl block removed - now part of main Encoder<'a> impl

#[cfg(all(test, feature = "std", feature = "zenquant"))]
mod preference_tests {
    use crate::quantize::QuantizerBackend;
    use crate::types::FrameInput;
    use crate::{EncoderConfig, Limits, encode_gif};

    fn frame() -> (Vec<FrameInput>, u16, u16) {
        let px = crate::types::Rgba {
            r: 10,
            g: 200,
            b: 30,
            a: 255,
        };
        (vec![FrameInput::new(8, 8, 0, vec![px; 64])], 8, 8)
    }

    #[test]
    fn preference_resolves_first_available_backend() {
        // Quantette is not compiled in the default build; the series
        // must fall through to Zenquant and encode successfully.
        let (frames, w, h) = frame();
        let cfg = EncoderConfig::new().quantizer_preference(vec![
            QuantizerBackend::Quantette,
            QuantizerBackend::Zenquant,
        ]);
        encode_gif(frames, w, h, cfg, Limits::none(), &enough::Unstoppable)
            .expect("series with one available backend must encode");
    }

    #[test]
    #[cfg(not(any(feature = "quantette", feature = "quantizr")))]
    fn preference_with_no_available_backend_errors_loudly() {
        // Premise: neither series entry is compiled (cfg above), so an
        // explicit preference is never silently substituted — hard error.
        let (frames, w, h) = frame();
        let cfg = EncoderConfig::new().quantizer_preference(vec![
            QuantizerBackend::Quantette,
            QuantizerBackend::Quantizr,
        ]);
        let err = encode_gif(frames, w, h, cfg, Limits::none(), &enough::Unstoppable)
            .expect_err("series with no available backend must error");
        let msg = format!("{err}");
        assert!(msg.contains("quantizer_preference"), "got {msg}");
    }

    #[test]
    fn empty_preference_series_errors_loudly() {
        // Some(vec![]) is an explicit "nothing acceptable".
        let (frames, w, h) = frame();
        let cfg = EncoderConfig::new().quantizer_preference(Vec::new());
        assert!(encode_gif(frames, w, h, cfg, Limits::none(), &enough::Unstoppable).is_err());
    }

    #[test]
    fn required_quantizer_beats_preference() {
        // Both set: the required (cfg-gated) choice wins; the dead
        // series underneath is irrelevant.
        let (frames, w, h) = frame();
        let cfg = EncoderConfig::new()
            .quantizer(crate::quantize::Quantizer::Zenquant { dithering: 0.5 })
            .quantizer_preference(vec![QuantizerBackend::Quantizr]);
        encode_gif(frames, w, h, cfg, Limits::none(), &enough::Unstoppable)
            .expect("required choice must win over the preference series");
    }
}
