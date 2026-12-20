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
use super::palette::{compute_remap_rmse, find_unused_palette_slot};
use super::palette::{diff_indexed_against_canvas, fill_rendered_canvas};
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

    /// Actual displayed GIF canvas after the previous frame, for post-quantization
    /// transparency differencing and tight bounding-box cropping.
    rendered_canvas: Option<Vec<Rgba>>,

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

    /// Natural quantization RMSE of frames belonging to the current shared palette.
    ///
    /// `palette_error_threshold` triggers per-frame fallback when a frame's RMSE
    /// exceeds `baseline + threshold`, so truecolor video (whose intrinsic 256-color
    /// RMSE is typically 6–12) stays on the shared palette while genuine palette
    /// mismatches (color shifts, scene cuts, outliers) still fall back cleanly.
    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    shared_palette_baseline_rmse: Option<f32>,

    /// Remaining frames from the initial shared-palette buffer (including the
    /// one-frame lookahead in `pending_frame`).
    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    initial_buffered_remaining: usize,

    /// Lightweight streaming scene-cut detector (1-frame flash-rejection lookahead
    /// aligned with `pending_frame`). Splits shared palettes at scene cuts when
    /// `palette_error_threshold` is enabled.
    #[cfg(feature = "zenquant")]
    scene_detector: Option<zenquant::SceneDetector>,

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
        let defer_encoder =
            config.shared_palette && config.global_palette.as_deref().is_none_or(<[_]>::is_empty);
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
            rendered_canvas: None,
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
            #[cfg(any(
                feature = "zenquant",
                feature = "quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            ))]
            shared_palette_baseline_rmse: None,
            #[cfg(any(
                feature = "zenquant",
                feature = "quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            ))]
            initial_buffered_remaining: 0,
            #[cfg(feature = "zenquant")]
            scene_detector: None,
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
        if self.shared_palette_pending() {
            return self.buffer_frame(input, stop);
        }

        // Direct encode mode
        self.queue_frame(input, false, false, stop)
    }

    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    fn shared_palette_pending(&self) -> bool {
        self.config.shared_palette
            && self
                .config
                .global_palette
                .as_deref()
                .is_none_or(<[_]>::is_empty)
            && self.computed_palette.is_none()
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

    #[cfg(any(
        feature = "zenquant",
        feature = "quantette",
        feature = "imagequant",
        feature = "quantizr",
        feature = "color_quant"
    ))]
    fn make_quant_config(&self, force_transparent: bool) -> crate::quantize::QuantizeConfig {
        crate::quantize::QuantizeConfig {
            quality: self.config.quality,
            dithering: self.config.dithering,
            use_background: self.config.use_transparency,
            max_palette_frames: None,
            lossy_tolerance: self.config.lossy_tolerance,
            force_transparent,
        }
    }

    #[cfg(feature = "zenquant")]
    fn rebuild_active_scene_palette(
        &mut self,
        frame_refs: &[&[Rgba]],
        stop: &dyn Stop,
    ) -> Result<()> {
        let quant_config = self.make_quant_config(self.config.use_transparency);
        self.gray_mode = None;
        self.shared_palette_baseline_rmse = None;
        let _ = self.quantizer.build_shared_palette(
            frame_refs,
            self.width,
            self.height,
            &quant_config,
            stop,
        )?;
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
        if self.buffered_frames.is_empty() {
            return Ok(());
        }

        stop.check().map_err(|r| at!(GifError::Cancelled(r)))?;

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
        let force_transparent = self.config.use_transparency && frame_refs.len() > 1;
        let gray = self
            .config
            .allows_exact_gray()
            .then(|| {
                crate::quantize::grayscale::GrayPalette::try_build(&frame_refs, force_transparent)
            })
            .flatten();

        // Detect scene cuts within the buffered window when hybrid local palettes
        // are allowed (`palette_error_threshold.is_some()`). Scene 0 builds the
        // Global Color Table; each subsequent scene gets its own shared palette so
        // frames within each scene share a stable, flicker-free palette.
        #[cfg(feature = "zenquant")]
        let cuts: Vec<usize> = if gray.is_none() && self.config.palette_error_threshold.is_some() {
            let mut detector = zenquant::SceneDetector::new();
            let mut found = Vec::new();
            let w = usize::from(self.width);
            let h = usize::from(self.height);
            for px in &frame_refs {
                stop.check().map_err(|r| at!(GifError::Cancelled(r)))?;
                let zq_px: &[zenquant::RGBA<u8>] = bytemuck::cast_slice(px);
                if let Some(cut) = detector.push_frame_rgba(zenquant::ImgRef::new(zq_px, w, h))
                    && cut > 0
                    && cut < frame_refs.len()
                {
                    found.push(cut);
                }
            }
            self.scene_detector = Some(detector);
            found
        } else {
            self.scene_detector = None;
            Vec::new()
        };

        #[cfg(feature = "zenquant")]
        let first_scene_end = cuts.first().copied().unwrap_or(frame_refs.len());
        #[cfg(not(feature = "zenquant"))]
        let first_scene_end = frame_refs.len();

        let quant_config = self.make_quant_config(force_transparent);
        let palette_bytes = if let Some(gray) = gray {
            let bytes = gray.palette_bytes().to_vec();
            self.gray_mode = Some(gray);
            bytes
        } else {
            // Build shared palette via the configured quantizer (for Scene 0).
            self.quantizer.build_shared_palette(
                &frame_refs[..first_scene_end],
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
        self.shared_palette_baseline_rmse = None;

        // Keep every buffered canvas charged until ownership is transferred
        // to the pending or previous frame, or the canvas is dropped.
        let mut frames: Vec<Option<PackedFrame>> = core::mem::take(&mut self.buffered_frames)
            .into_iter()
            .map(Some)
            .collect();
        self.buffered_bytes = 0;
        self.initial_buffered_remaining = first_scene_end;

        #[cfg(feature = "zenquant")]
        let mut next_cut_pos = 0usize;

        for idx in 0..frames.len() {
            let frame_input = frames[idx].take().expect("buffered frame present");
            self.queue_frame(frame_input, true, true, stop)?;

            #[cfg(feature = "zenquant")]
            if cuts.get(next_cut_pos).copied() == Some(idx) {
                next_cut_pos += 1;
                let scene_end = cuts.get(next_cut_pos).copied().unwrap_or(frames.len());
                // `frames[idx - 1]` (last frame of previous scene) was just written by
                // `queue_frame`, and `frames[idx]` is now staged in `self.pending_frame`.
                // Build the new scene's shared palette from `frames[idx..scene_end]`.
                let pending = self.pending_frame.take();
                let mut scene_refs: Vec<&[Rgba]> = Vec::with_capacity(scene_end - idx);
                if let Some(ref p) = pending {
                    scene_refs.push(rgba(&p.pixels));
                }
                for f in frames[idx + 1..scene_end].iter().flatten() {
                    scene_refs.push(rgba(&f.pixels));
                }
                let res = self.rebuild_active_scene_palette(&scene_refs, stop);
                self.pending_frame = pending;
                res?;
                self.initial_buffered_remaining = scene_end - idx;
            }
        }

        Ok(())
    }

    /// Retain one canvas so disposal can account for the next display.
    fn queue_frame(
        &mut self,
        input: PackedFrame,
        tracked: bool,
        from_buffer: bool,
        stop: &dyn Stop,
    ) -> Result<()> {
        if !tracked {
            self.stats
                .try_alloc(rgba(&input.pixels).len() * 4, &self.limits)?;
        }
        #[cfg(not(feature = "zenquant"))]
        let _ = from_buffer;
        if let Some(previous) = self.pending_frame.take() {
            #[cfg(feature = "zenquant")]
            if !from_buffer
                && self.computed_palette.is_some()
                && self.config.palette_error_threshold.is_some()
                && let Some(ref mut det) = self.scene_detector
            {
                let zq_px: &[zenquant::RGBA<u8>] = bytemuck::cast_slice(rgba(&input.pixels));
                if det
                    .push_frame_rgba(zenquant::ImgRef::new(
                        zq_px,
                        usize::from(self.width),
                        usize::from(self.height),
                    ))
                    .is_some()
                {
                    self.rebuild_active_scene_palette(&[rgba(&previous.pixels)], stop)?;
                    self.initial_buffered_remaining = 1;
                }
            }
            let clear =
                super::needs_canvas_clear(rgba(&previous.pixels), rgba(&input.pixels), stop)?;
            self.write_pending_frame(previous, clear, stop)?;
        }
        self.pending_frame = Some(input);
        Ok(())
    }

    fn clear_previous(&mut self) {
        if let Some(previous) = self.rendered_canvas.take() {
            self.stats.track_dealloc(previous.len() * 4);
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
        let need_global = clear_after
            || (self.config.use_transparency
                && !clear_after
                && self.rendered_canvas.is_none()
                && frame.palette.is_none());
        let configured: Vec<u8> = if need_global {
            self.config
                .global_palette
                .as_ref()
                .map(|p| p.iter().flat_map(|c| [c.r, c.g, c.b]).collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if clear_after {
            debug_assert_eq!(
                (frame.left, frame.top, frame.width, frame.height),
                (0, 0, self.width, self.height)
            );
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
        let input_bytes = rgba(&input.pixels).len() * 4;
        drop(input);
        self.stats.track_dealloc(input_bytes);
        if self.config.use_transparency && !clear_after {
            if self.rendered_canvas.is_none() {
                // First frame (or first after clear_after): encoded full canvas.
                // Reuse the exact memory slot just released by `input`.
                self.stats.try_alloc(input_bytes, &self.limits)?;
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
                let active_palette = frame.palette.as_deref().unwrap_or(global);
                self.rendered_canvas = Some(fill_rendered_canvas(
                    frame.buffer.as_ref(),
                    active_palette,
                    frame.transparent,
                ));
            }
        } else {
            self.clear_previous();
        }
        #[cfg(any(
            feature = "zenquant",
            feature = "quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        ))]
        {
            self.initial_buffered_remaining = self.initial_buffered_remaining.saturating_sub(1);
        }
        self.frame_index += 1;
        Ok(())
    }

    fn prepare_frame(
        &mut self,
        input: &PackedFrame,
        stop: &dyn Stop,
    ) -> Result<gif::Frame<'static>> {
        if let Some(palette) = &input.palette {
            return self
                .prepare_frame_passthrough(input, palette, true, stop)?
                .ok_or_else(|| {
                    at!(GifError::QuantizationFailed {
                        message: "frame palette cannot represent the input transparency"
                    })
                });
        }
        if let Some(colors) = self
            .config
            .global_palette
            .as_ref()
            .filter(|colors| !colors.is_empty())
        {
            let palette = crate::Palette::from_rgba(colors.clone());
            if let Some(frame) = self.prepare_frame_passthrough(input, &palette, false, stop)? {
                return Ok(frame);
            }
            // Generate a local palette when the global table cannot represent
            // the frame's alpha. For example, decoded metadata describes the
            // global table as RGB and records transparency on each frame.
            #[cfg(not(any(
                feature = "zenquant",
                feature = "quantette",
                feature = "imagequant",
                feature = "quantizr",
                feature = "color_quant"
            )))]
            return Err(at!(GifError::QuantizationFailed {
                message: "global palette cannot represent the input transparency"
            }));
        }

        #[cfg(any(
            feature = "zenquant",
            feature = "quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        ))]
        return self.prepare_frame_quantized(input, stop);

        #[cfg(not(any(
            feature = "zenquant",
            feature = "quantette",
            feature = "imagequant",
            feature = "quantizr",
            feature = "color_quant"
        )))]
        Err(at!(GifError::QuantizationFailed {
            message: "no quantizer feature enabled and frame has no palette"
        }))
    }

    fn prepare_frame_passthrough(
        &mut self,
        input: &PackedFrame,
        palette: &crate::Palette,
        use_local_palette: bool,
        stop: &dyn Stop,
    ) -> Result<Option<gif::Frame<'static>>> {
        let transparent_index = palette.find_transparent_index();
        let input_pixels = rgba(&input.pixels);
        // Validate and map the full input frame first so incompatible source alpha
        // is never masked by differencing.
        let Some(pixels) = palette.map_gif_pixels(input_pixels, transparent_index, stop)? else {
            return Ok(None);
        };

        let palette_rgb = palette.to_rgb_bytes();
        let (left, top, width, height, pixels) = if self.config.use_transparency
            && let Some(canvas) = self.rendered_canvas.as_mut()
        {
            let diff = diff_indexed_against_canvas(
                pixels,
                &palette_rgb,
                transparent_index,
                input_pixels,
                canvas,
                input.width,
                input.height,
                self.config.lossy_tolerance,
            );
            (diff.left, diff.top, diff.width, diff.height, diff.pixels)
        } else {
            (0, 0, input.width, input.height, pixels)
        };

        Ok(Some(gif::Frame {
            left,
            top,
            width,
            height,
            delay: input.delay,
            dispose: gif::DisposalMethod::Keep,
            transparent: transparent_index,
            palette: use_local_palette.then_some(palette_rgb),
            buffer: Cow::Owned(pixels),
            ..Default::default()
        }))
    }

    /// Frame preparation with the selected quantizer.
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
        // Upper cap on baseline RMSE so a genuinely starved frame-0 outlier
        // (e.g., 1 blue frame buffered with 31 red frames, RMSE ~100+) cannot
        // inflate the baseline, while full-gamut 24-bit video/textures (whose
        // optimal 256-color Euclidean RGB RMSE can reach ~20-26) stay on the
        // shared palette.
        const MAX_BASELINE_RMSE: f32 = 32.0;

        let input_pixels = rgba(&input.pixels);
        let quant_config = self.make_quant_config(false);

        // Quantize the full canvas so dithering has no cropped-box border artifacts,
        // `background` always matches frame dimensions, and temporal remapping tracks
        // consistent full-frame coordinates. Post-quantization canvas diffing below
        // emits transparent runs and tight bounding boxes against the actual displayed
        // GIF canvas.
        let (mut palette_bytes, pixels, mut transparent_index, use_local_palette) =
            if self.computed_palette.is_some() {
                let shared = if let Some(ref gray) = self.gray_mode {
                    let representable = input_pixels.iter().all(|p| {
                        if p.a < 128 {
                            gray.transparent_index().is_some()
                        } else {
                            p.r == p.g && p.g == p.b
                        }
                    });
                    representable.then(|| gray.remap(input_pixels))
                } else {
                    let background = self.rendered_canvas.as_deref();
                    Some(self.quantizer.quantize_frame_with_palette_with_stop(
                        input_pixels,
                        input.width,
                        input.height,
                        background,
                        &quant_config,
                        stop,
                    )?)
                };

                // Fall back to an independent per-frame palette when the shared
                // palette can't represent the frame at all, or (hybrid mode)
                // remaps it past `baseline + threshold`.
                let mut accepted_rmse: Option<f32> = None;
                let needs_per_frame = match &shared {
                    None => true,
                    Some(q) => {
                        if let Some(t) = self.config.palette_error_threshold {
                            let rmse = compute_remap_rmse(input_pixels, &q.pixels, &q.palette);
                            let base = match self.shared_palette_baseline_rmse {
                                Some(b) => b,
                                None => rmse.min(MAX_BASELINE_RMSE),
                            };
                            if rmse > base + t {
                                true
                            } else {
                                accepted_rmse = Some(rmse);
                                false
                            }
                        } else {
                            false
                        }
                    }
                };

                if needs_per_frame {
                    let background = self.rendered_canvas.as_deref();
                    let per_frame = self.quantizer.quantize_frame_with_stop(
                        input_pixels,
                        input.width,
                        input.height,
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
                    if let Some(rmse) = accepted_rmse {
                        match self.shared_palette_baseline_rmse {
                            None => {
                                self.shared_palette_baseline_rmse =
                                    Some(rmse.min(MAX_BASELINE_RMSE));
                            }
                            Some(b) if self.initial_buffered_remaining > 0 => {
                                self.shared_palette_baseline_rmse =
                                    Some(b.max(rmse).min(MAX_BASELINE_RMSE));
                            }
                            Some(_) => {}
                        }
                    }
                    let q = shared.expect("shared is Some when needs_per_frame is false");
                    let local = self.computed_palette.as_deref() != Some(q.palette.as_slice());
                    (q.palette, q.pixels, q.transparent_index, local)
                }
            } else {
                let gray = self
                    .config
                    .allows_exact_gray()
                    .then(|| crate::quantize::grayscale::try_quantize_frame(input_pixels))
                    .flatten();
                let quantized = if let Some(gray) = gray {
                    gray
                } else {
                    let background = self.rendered_canvas.as_deref();
                    self.quantizer.quantize_frame_with_stop(
                        input_pixels,
                        input.width,
                        input.height,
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

        // Backend-independent guard (sweep issue #14): source transparency
        // MUST come back mapped to a transparent index. If a shared palette
        // without a reserved slot could not represent it, re-encode independently.
        let had_transparent = input_pixels.iter().any(|p| p.a < 128);
        let (pixels, use_local_palette) = if had_transparent && transparent_index.is_none() {
            let background = self.rendered_canvas.as_deref();
            let per_frame = self.quantizer.quantize_frame_with_stop(
                input_pixels,
                input.width,
                input.height,
                background,
                &quant_config,
                stop,
            )?;
            if per_frame.transparent_index.is_none() {
                return Err(at!(GifError::QuantizationFailed {
                    message: "quantizer produced no transparent index for transparent input"
                }));
            }
            palette_bytes = per_frame.palette;
            transparent_index = per_frame.transparent_index;
            (per_frame.pixels, true)
        } else {
            (pixels, use_local_palette)
        };

        // For local-palette frames when diffing against a previous canvas, secure
        // a transparent slot if none was reserved so unchanged pixels compress as
        // transparent runs.
        if self.config.use_transparency
            && self.rendered_canvas.is_some()
            && use_local_palette
            && transparent_index.is_none()
        {
            let entries = palette_bytes.len() / 3;
            if entries < 256 {
                palette_bytes.extend_from_slice(&[0, 0, 0]);
                transparent_index = Some(entries as u8);
            } else if let Some(slot) = find_unused_palette_slot(&pixels, entries) {
                transparent_index = Some(slot);
            }
        }

        // Post-quantization rendered-canvas diffing: emit transparent runs for
        // pixels matching the displayed canvas and crop to the tight dirty bbox.
        let (frame_left, frame_top, frame_width, frame_height, pixels) =
            if self.config.use_transparency
                && let Some(canvas) = self.rendered_canvas.as_mut()
            {
                let diff = diff_indexed_against_canvas(
                    pixels,
                    &palette_bytes,
                    transparent_index,
                    input_pixels,
                    canvas,
                    input.width,
                    input.height,
                    self.config.lossy_tolerance,
                );
                (diff.left, diff.top, diff.width, diff.height, diff.pixels)
            } else {
                (0, 0, input.width, input.height, pixels)
            };

        // If we're using the global color table and the shared palette was
        // accurate enough, omit the local color table to save ~768 bytes.
        let frame_palette = if self.has_global_palette && !use_local_palette {
            None
        } else {
            Some(palette_bytes)
        };

        // Only emit a GIF GCE transparent index if the encoded frame actually uses it.
        let frame_transparent = transparent_index.filter(|ti| pixels.contains(ti));

        let frame = gif::Frame {
            left: frame_left,
            top: frame_top,
            width: frame_width,
            height: frame_height,
            delay: input.delay,
            dispose: gif::DisposalMethod::Keep,
            transparent: frame_transparent,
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
        if self.shared_palette_pending() {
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
            #[cfg(feature = "zenquant")]
            if self.computed_palette.is_some()
                && self.config.palette_error_threshold.is_some()
                && let Some(ref mut det) = self.scene_detector
                && det.finish().is_some()
            {
                self.rebuild_active_scene_palette(&[rgba(&input.pixels)], stop)?;
                self.initial_buffered_remaining = 1;
            }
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
