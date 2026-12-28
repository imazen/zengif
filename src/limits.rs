//! Configurable limits for GIF decoding and encoding.
//!
//! These limits protect against malicious or malformed inputs that could
//! cause excessive memory usage or processing time.

use crate::error::{GifError, Result};
use whereat::at;

/// How the decoder handles frame rectangles outside the logical screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrameBounds {
    /// Clip overhanging pixels to the logical screen during compositing.
    #[default]
    Clip,
    /// Reject overhanging frames with [`GifError::InvalidFrameBounds`].
    Strict,
}

/// Configuration for decode/encode limits.
///
/// All limits are optional; `None` means unlimited.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Limits {
    /// Maximum canvas or declared frame width in pixels.
    pub(crate) max_width: Option<u16>,
    /// Maximum canvas or declared frame height in pixels.
    pub(crate) max_height: Option<u16>,
    /// Maximum pixels (width * height) in the canvas or any declared frame.
    pub(crate) max_total_pixels: Option<u64>,
    /// Maximum number of frames in an animation.
    pub(crate) max_frame_count: Option<u64>,
    /// Maximum input file size in bytes.
    pub(crate) max_file_size: Option<u64>,
    /// Maximum memory usage in bytes.
    pub(crate) max_memory: Option<u64>,
    /// Maximum decompression ratio (decompressed / compressed).
    pub(crate) max_decompression_ratio: Option<f64>,
    /// Maximum total animation duration in milliseconds.
    pub(crate) max_animation_ms: Option<u64>,
    /// Maximum encoded output size in bytes.
    pub(crate) max_output_bytes: Option<u64>,
    /// Frame bounds handling policy.
    pub(crate) frame_bounds: FrameBounds,
    /// Per-site allocation-fallibility preference for the decode path.
    pub(crate) alloc_pref: crate::alloc_util::AllocPref,
}

impl Default for Limits {
    /// Default limits suitable for server-side use.
    ///
    /// - Max dimensions: 16384 x 16384
    /// - Max total pixels: 120 megapixels
    /// - Max frames: 10,000
    /// - Max file size: 100 MB
    /// - Max memory: 1 GB
    /// - Max decompression ratio: 1000x
    /// - Max animation duration: none (unlimited)
    /// - Max output bytes: none (unlimited)
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl Limits {
    /// Default server-safe limits constant (for static initialization).
    pub(crate) const DEFAULT: Self = Self {
        max_width: Some(16384),
        max_height: Some(16384),
        max_total_pixels: Some(120_000_000),
        max_frame_count: Some(10_000),
        max_file_size: Some(100 * 1024 * 1024),
        max_memory: Some(1024 * 1024 * 1024),
        max_decompression_ratio: Some(1000.0),
        max_animation_ms: None,
        max_output_bytes: None,
        frame_bounds: FrameBounds::Clip,
        alloc_pref: crate::alloc_util::AllocPref::CodecDefault,
    };

    /// Create limits with no restrictions.
    ///
    /// **Warning**: Only use this for trusted inputs!
    #[must_use]
    pub const fn none() -> Self {
        Self {
            max_width: None,
            max_height: None,
            max_total_pixels: None,
            max_frame_count: None,
            max_file_size: None,
            max_memory: None,
            max_decompression_ratio: None,
            max_animation_ms: None,
            max_output_bytes: None,
            frame_bounds: FrameBounds::Clip,
            alloc_pref: crate::alloc_util::AllocPref::CodecDefault,
        }
    }

    // === Getters ===

    /// Maximum canvas or frame width in pixels.
    #[must_use]
    pub const fn max_width(&self) -> Option<u16> {
        self.max_width
    }

    /// Maximum canvas or frame height in pixels.
    #[must_use]
    pub const fn max_height(&self) -> Option<u16> {
        self.max_height
    }

    /// Maximum pixels (`width * height`) in the canvas or any frame.
    #[must_use]
    pub const fn max_total_pixels(&self) -> Option<u64> {
        self.max_total_pixels
    }

    /// Maximum number of frames in an animation.
    #[must_use]
    pub const fn max_frame_count(&self) -> Option<u64> {
        self.max_frame_count
    }

    /// Maximum input file size in bytes.
    #[must_use]
    pub const fn max_file_size(&self) -> Option<u64> {
        self.max_file_size
    }

    /// Maximum tracked memory usage in bytes.
    #[must_use]
    pub const fn max_memory(&self) -> Option<u64> {
        self.max_memory
    }

    /// Maximum decompression ratio (decompressed / compressed).
    #[must_use]
    pub const fn max_decompression_ratio(&self) -> Option<f64> {
        self.max_decompression_ratio
    }

    /// Maximum cumulative animation duration in milliseconds.
    #[must_use]
    pub const fn max_animation_ms(&self) -> Option<u64> {
        self.max_animation_ms
    }

    /// Maximum encoded output size in bytes.
    #[must_use]
    pub const fn max_output_bytes(&self) -> Option<u64> {
        self.max_output_bytes
    }

    /// Frame bounds handling policy.
    #[must_use]
    pub const fn frame_bounds(&self) -> FrameBounds {
        self.frame_bounds
    }

    // === Builders ===

    /// Set the decoder's frame bounds policy. The default is [`FrameBounds::Clip`].
    #[must_use]
    pub const fn with_frame_bounds(mut self, frame_bounds: FrameBounds) -> Self {
        self.frame_bounds = frame_bounds;
        self
    }

    /// Set maximum dimensions.
    #[must_use]
    pub const fn with_max_dimensions(mut self, width: u16, height: u16) -> Self {
        self.max_width = Some(width);
        self.max_height = Some(height);
        self
    }

    /// Set maximum total pixels.
    #[must_use]
    pub const fn with_max_total_pixels(mut self, pixels: u64) -> Self {
        self.max_total_pixels = Some(pixels);
        self
    }

    /// Set maximum frame count.
    #[must_use]
    pub const fn with_max_frame_count(mut self, count: u64) -> Self {
        self.max_frame_count = Some(count);
        self
    }

    /// Set maximum file size in bytes.
    #[must_use]
    pub const fn with_max_file_size(mut self, bytes: u64) -> Self {
        self.max_file_size = Some(bytes);
        self
    }

    /// Set maximum memory usage in bytes.
    #[must_use]
    pub const fn with_max_memory(mut self, bytes: u64) -> Self {
        self.max_memory = Some(bytes);
        self
    }

    /// Set maximum decompression ratio.
    #[must_use]
    pub const fn with_max_decompression_ratio(mut self, ratio: f64) -> Self {
        self.max_decompression_ratio = Some(ratio);
        self
    }

    /// Set maximum total animation duration in milliseconds.
    #[must_use]
    pub const fn with_max_animation_ms(mut self, ms: u64) -> Self {
        self.max_animation_ms = Some(ms);
        self
    }

    /// Set maximum encoded output size in bytes.
    #[must_use]
    pub const fn with_max_output_bytes(mut self, bytes: u64) -> Self {
        self.max_output_bytes = Some(bytes);
        self
    }

    // === Internal validation helpers ===

    /// Check if dimensions are within limits.
    ///
    /// Rejects zero-width or zero-height images (always invalid).
    pub(crate) fn check_dimensions(&self, width: u16, height: u16) -> Result<()> {
        if width == 0 || height == 0 {
            return Err(at!(GifError::InvalidScreenDescriptor));
        }

        if let Some(max_w) = self.max_width
            && width > max_w
        {
            return Err(at!(GifError::DimensionsTooLarge {
                width,
                height,
                max_width: max_w,
                max_height: self.max_height.unwrap_or(u16::MAX),
            }));
        }

        if let Some(max_h) = self.max_height
            && height > max_h
        {
            return Err(at!(GifError::DimensionsTooLarge {
                width,
                height,
                max_width: self.max_width.unwrap_or(u16::MAX),
                max_height: max_h,
            }));
        }

        let total_pixels = width as u64 * height as u64;
        if let Some(max_pixels) = self.max_total_pixels
            && total_pixels > max_pixels
        {
            return Err(at!(GifError::TotalPixelsTooLarge {
                pixels: total_pixels,
                max_pixels,
            }));
        }

        Ok(())
    }

    /// Check if frame count is within limits.
    ///
    /// `count` is the 0-based index of the frame about to be added.
    pub(crate) fn check_frame_count(&self, count: u64) -> Result<()> {
        if let Some(max) = self.max_frame_count
            && count >= max
        {
            return Err(at!(GifError::TooManyFrames { count, max }));
        }
        Ok(())
    }

    /// Check if file size is within limits.
    pub(crate) fn check_file_size(&self, size: u64) -> Result<()> {
        if let Some(max) = self.max_file_size
            && size > max
        {
            return Err(at!(GifError::FileTooLarge { size, max }));
        }
        Ok(())
    }

    /// Check if decompression ratio is within limits.
    pub(crate) fn check_decompression_ratio(
        &self,
        compressed: u64,
        decompressed: u64,
    ) -> Result<()> {
        if let Some(max_ratio) = self.max_decompression_ratio
            && compressed > 0
        {
            let ratio = decompressed as f64 / compressed as f64;
            if ratio > max_ratio {
                return Err(at!(GifError::DecompressionRatioExceeded {
                    compressed,
                    decompressed,
                    max_ratio,
                }));
            }
        }
        Ok(())
    }

    /// Check if cumulative animation duration is within limits.
    pub(crate) fn check_animation_duration(&self, duration_ms: u64) -> Result<()> {
        if let Some(max_ms) = self.max_animation_ms
            && duration_ms > max_ms
        {
            return Err(at!(GifError::AnimationTooLong {
                duration_ms,
                max_ms,
            }));
        }
        Ok(())
    }

    /// Check if encoded output size is within limits.
    pub(crate) fn check_output_bytes(&self, size: u64) -> Result<()> {
        if let Some(max) = self.max_output_bytes
            && size > max
        {
            return Err(at!(GifError::OutputTooLarge { size, max }));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_limits() {
        let limits = Limits::default();
        assert!(limits.max_width().is_some());
        assert!(limits.max_height().is_some());
    }

    #[test]
    fn check_dimensions_ok() {
        let limits = Limits::default().with_max_dimensions(1000, 1000);
        assert!(limits.check_dimensions(500, 500).is_ok());
        assert!(limits.check_dimensions(1000, 1000).is_ok());
    }

    #[test]
    fn check_dimensions_too_large() {
        let limits = Limits::default().with_max_dimensions(1000, 1000);
        let result = limits.check_dimensions(1001, 500);
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err().error(),
            GifError::DimensionsTooLarge { .. }
        ));
    }

    #[test]
    fn check_total_pixels() {
        let limits = Limits::default().with_max_total_pixels(1_000_000);
        assert!(limits.check_dimensions(1000, 1000).is_ok());
        assert!(limits.check_dimensions(1001, 1000).is_err());
    }

    #[test]
    fn check_decompression_ratio() {
        let limits = Limits::default().with_max_decompression_ratio(100.0);
        assert!(limits.check_decompression_ratio(100, 5000).is_ok());
        assert!(limits.check_decompression_ratio(100, 15000).is_err());
    }

    #[test]
    fn no_limits() {
        let limits = Limits::none();
        assert!(limits.check_dimensions(u16::MAX, u16::MAX).is_ok());
        assert!(limits.check_frame_count(u64::MAX).is_ok());
    }

    #[test]
    fn builder_pattern() {
        let limits = Limits::default()
            .with_max_dimensions(4096, 4096)
            .with_max_frame_count(100)
            .with_max_file_size(10 * 1024 * 1024)
            .with_max_memory(512 * 1024 * 1024);

        assert_eq!(limits.max_width(), Some(4096));
        assert_eq!(limits.max_frame_count(), Some(100));
    }
}
