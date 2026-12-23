# Using zengif

The [quick start](../README.md#quick-start) shows the basic encode and decode
APIs. This guide covers palette-preserving transforms, resource limits,
cancellation, and diagnostics.

## Decode and re-encode

A server that re-compresses uploaded GIFs decodes to composited frames, optionally
processes them, then re-encodes. The decoder hands you **full-canvas** RGBA frames and the
loop count; you feed those straight back into the encoder. Loop count and per-frame timing
carry across the round-trip by reading `metadata.repeat` and each frame's `delay`:

```rust
use zengif::{
    decode_gif, EncodeRequest, EncoderConfig, FrameInput, Limits, Unstoppable,
};

fn transcode(input: &[u8]) -> zengif::Result<Vec<u8>> {
    // Build one Limits posture and reuse it (Limits is Clone).
    let limits = Limits::default().max_dimensions(4096, 4096);

    // 1. Decode. `decode_gif` reads every frame, so `meta.repeat` (the loop
    //    count, parsed from the NETSCAPE extension during iteration) is final.
    let (meta, frames, _stats) = decode_gif(input, limits.clone(), &Unstoppable)?;

    // 2. Carry the source loop count into the encoder config.
    //    meta.repeat is a `Repeat` (Once | Infinite | Count(n)) — pass it directly.
    //    `.for_round_trip()` zeroes dithering + shares one palette to minimise bloat
    //    when re-encoding already-quantized content. (It needs a quantizer feature,
    //    which the default build has; drop it if you built `--no-default-features`.)
    let config = EncoderConfig::new()
        .repeat(meta.repeat)
        .for_round_trip();

    let mut encoder = EncodeRequest::new(&config, meta.width, meta.height)
        .limits(&limits)
        .stop(&Unstoppable)
        .build()?;

    // 3. Re-encode. Each `ComposedFrame` is already the full canvas size, so it
    //    maps 1:1 onto a full-canvas `FrameInput`. `frame.delay` (centiseconds)
    //    carries the original timing; the encoder recomputes frame differencing
    //    and offsets internally — you always supply whole-canvas frames.
    for frame in frames {
        encoder.add_frame(FrameInput::new(
            frame.width,   // == meta.width  (canvas dims)
            frame.height,  // == meta.height
            frame.delay,   // centiseconds, preserved from source
            frame.pixels,  // Vec<Rgba>, full-canvas composited
        ))?;
    }

    encoder.finish()
}
```

**Key points for round-tripping correctly:**

- **Feed composited (full-canvas) frames back, not sub-frames.** Transparent source
  pixels clear the displayed canvas. The encoder retains one canvas of lookahead
  to choose disposal; `finish()` writes the final pending canvas. `ComposedFrame` is the
  result *after* disposal + transparency are applied, so its `pixels` is always
  `width * height` for the full canvas. There is **no offset field** — and you don't need
  one. The encoder derives per-frame dirty rectangles and offsets itself from successive
  full-canvas frames. (If you only need the bytes, `frame.as_bytes()` gives a zero-copy
  `&[u8]` RGBA view.)
- **Loop count.** Read it from `meta.repeat` after decode and pass it to
  `EncoderConfig::repeat(..)`. In the streaming `Decoder` path the NETSCAPE loop extension
  is parsed *during* frame iteration, so `decoder.metadata().repeat` (and `decoder.repeat()`)
  is only final after you've read the frames; `decode_gif` reads them all for you, so its
  returned `meta.repeat` is already correct.
- **Timing.** Each `ComposedFrame.delay` is in centiseconds (1/100 s); `FrameInput.delay`
  uses the same unit, so timing is preserved exactly when you copy the field across.
- **For large/streaming inputs**, swap `decode_gif` for `Decoder::new(reader, limits, &stop)`
  and pull frames with `next_frame()` instead of materializing the whole `Vec`. Read the
  loop count *after* the iteration completes.

Transparent disposal requires a transparent index in the preceding GIF frame.
When all 256 palette indices are used by opaque pixels, the encoder merges the
least-used color into its nearest RGB neighbor to free one index. This inherent
GIF capacity tradeoff also applies to supplied palettes; a disposal frame can
carry at most 255 distinct opaque colors while clearing to transparency.

### `ComposedFrame` fields

`decoder.next_frame()` / `decode_gif` yield `ComposedFrame`:

| Field | Type | Meaning |
|-------|------|---------|
| `index` | `usize` | 0-based frame index |
| `width` | `u16` | **Canvas** width (not a sub-frame width) |
| `height` | `u16` | **Canvas** height |
| `delay` | `u16` | Frame delay in centiseconds (1/100 s) |
| `pixels` | `Vec<Rgba>` | Full-canvas composited RGBA, length `width * height` |
| `palette` | `Option<Palette>` | Effective palette (local if present, else global) — handy for pass-through re-encoding |

Because `pixels` is full-canvas (disposal + transparency already applied), you size a
`FrameInput` with the same `width`/`height` and never deal with frame offsets on the
re-encode side.

## Memory protection

**`Limits::default()` is bomb-protected, not unbounded.** zengif's `Limits::default()`
already enforces server-safe ceilings, so the quick-start examples above are guarded out of
the box — you do not have to opt in to protection. The defaults are:

| Limit | `Limits::default()` value |
|-------|---------------------------|
| Max dimensions | 16384 × 16384 |
| Max total pixels | 120 megapixels |
| Max frame count | 10,000 |
| Max file size | 100 MB |
| Max memory | 1 GB |
| Max decompression ratio (zip-bomb guard) | 1000× |
| Max animation duration | unbounded (`None`) |
| Max output bytes | unbounded (`None`) |

For an untrusted-GIF proxy you almost certainly want **tighter** caps than the defaults.
Start from `Limits::default()` and clamp down — every setter is a `#[must_use]` chainable
builder:

```rust
use zengif::Limits;

let limits = Limits::default()
    .max_dimensions(4096, 4096)       // Bound the canvas and every declared frame
    .max_frame_count(1000)            // Limit animation length
    .max_memory(256 * 1024 * 1024)    // 256 MB peak memory
    .max_animation_ms(30_000);        // Reject >30s animations (off by default)
```

The decoder checks the logical screen and each frame's declared dimensions and
pixel count before allocating their buffers. By default it clips overhanging
frames to the logical screen. Call
`Limits::default().with_frame_bounds(FrameBounds::Strict)` for native decoding
or `GifDecoderConfig::new().with_frame_bounds(FrameBounds::Strict)` for zencodec
to reject overhanging frames when decoding reaches them. Header and output info
probes report the logical screen size. Use `GifDecoderConfig::probe_full` to
validate the full animation.

`Limits::none()` opts out of all bounds — **only for trusted inputs.** Never hand
`Limits::none()` to data you didn't produce.

`Limits` is `#[derive(Clone)]` (and `Debug`, `#[non_exhaustive]`), so you can build one
posture once and reuse it for both decode and encode:

```rust
use zengif::Limits;

let limits = Limits::default().max_dimensions(4096, 4096);
let decode_limits = limits.clone();   // for Decoder::new / decode_gif
let encode_limits = limits;           // for EncodeRequest::limits
```

## Cancellation

For web servers, you often need to stop processing if the client disconnects:

```rust
// `almost-enough` provides a thread-safe Stopper (add it separately: cargo add almost-enough)
use almost_enough::Stopper;
use zengif::{Decoder, Limits};

let stop = Stopper::new();
let stop_for_handler = stop.clone();

// In your request handler, if client disconnects:
stop_for_handler.cancel();

// The decoder will return GifError::Cancelled at the next check point
let mut decoder = Decoder::new(reader, Limits::default(), &stop)?;
```

Any type implementing `enough::Stop` works here. zengif re-exports `Unstoppable` for cases where cancellation isn't needed.

## Error diagnostics

Match on `e.error()` for the typed `GifError` and format `e.full_trace()` to
log the source locations and context. The trace includes the original
zenquant failure when encoding with the default backend.

```rust
use zengif::{decode_gif, GifError, Limits, Unstoppable};

// `decode_gif` is the one-shot for in-memory `&[u8]`; the streaming `Decoder::new` takes any `std::io::Read` (wrap a slice with `std::io::Cursor::new(bytes)`).
match decode_gif(gif_bytes, Limits::default(), &Unstoppable) {
    Ok((meta, frames, _stats)) => { /* meta.width, meta.height, frames: Vec<ComposedFrame> */ }
    Err(e) => {
        eprintln!("{}", e.full_trace());
        match e.error() {
            GifError::Cancelled(_) => { /* a Stop token fired — HTTP 499 */ }
            GifError::DimensionsTooLarge { .. }
            | GifError::TotalPixelsTooLarge { .. }
            | GifError::FileTooLarge { .. }
            | GifError::MemoryLimitExceeded { .. }
            | GifError::DecompressionRatioExceeded { .. }
            | GifError::TooManyFrames { .. } => { /* resource limit — HTTP 413 */ }
            other => eprintln!("malformed GIF: {other:?}"), // HTTP 400
        }
    }
}
```
