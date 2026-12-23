# <img src="https://raw.githubusercontent.com/imazen/zengif/main/assets/icon.svg" width="32" height="32" align="absmiddle" alt=""> zengif

<!-- crates.io:skip-start -->
[![CI](https://img.shields.io/github/actions/workflow/status/imazen/zengif/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/imazen/zengif/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/zengif?style=flat-square)](https://crates.io/crates/zengif)
[![docs.rs](https://img.shields.io/docsrs/zengif/latest?style=flat-square)](https://docs.rs/zengif/latest/zengif/)
[![MSRV](https://img.shields.io/badge/MSRV-1.93-52525b?style=flat-square)](https://github.com/imazen/zengif/blob/main/Cargo.toml)
[![fuzzing](https://img.shields.io/badge/fuzzing-continuous-0f766e?style=flat-square)](#license--support)
[![codecov](https://img.shields.io/codecov/c/github/imazen/zengif/main?style=flat-square)](https://codecov.io/gh/imazen/zengif)
<!-- crates.io:skip-end -->

<a href="#license--support">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://www.imazen.io/badges/zengif-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="https://www.imazen.io/badges/zengif-light.svg">
    <img alt="Imazen-Supported zengif spec plate" src="https://www.imazen.io/badges/zengif.svg">
  </picture>
</a>

Pure-Rust GIF encoder and decoder built for server workloads, with memory bounds, cooperative cancellation, frame-by-frame streaming, and complete animation compositing. Supports untrusted uploads, transparency, disposal methods, palette quantization, and codec-trait integration.

> **Licensing note:** The default features include `zenquant` (AGPL-3.0 or commercial).
> A plain `cargo add zengif` pulls in AGPL-licensed code. For MIT/Apache-2.0-only
> licensing, use `default-features = false` and select a permissive quantizer
> (e.g., `quantette`, `quantizr`, or `color_quant`). See [Quantizer options](#quantizer-options).

## Quick start

```toml
[dependencies]
zengif = "0.9"
```

### Decode a GIF

```rust
use zengif::{decode_gif, Limits, Unstoppable};

fn main() -> zengif::Result<()> {
    let bytes = std::fs::read("animation.gif")?;

    // One-shot, in-memory decode. Every frame is composited to a full-canvas
    // RGBA buffer; Limits::default() applies server-safe ceilings.
    let (meta, frames, _stats) = decode_gif(&bytes, Limits::default(), &Unstoppable)?;

    println!("{}x{}, {} frames", meta.width, meta.height, frames.len());
    for frame in &frames {
        // frame.pixels: Vec<Rgba> — full canvas, disposal + transparency applied
        // frame.delay:  u16       — frame delay in centiseconds (1/100 s)
    }
    Ok(())
}
```

For large or untrusted streams, decode frame-by-frame instead of materializing the
whole `Vec` — `Decoder::new` takes any `std::io::Read`:

```rust
use zengif::{Decoder, Limits, Unstoppable};

fn main() -> zengif::Result<()> {
    let file = std::io::BufReader::new(std::fs::File::open("animation.gif")?);
    let mut decoder = Decoder::new(file, Limits::default(), &Unstoppable)?;

    while let Some(frame) = decoder.next_frame()? {
        // frame.index, frame.delay, frame.pixels (full-canvas Vec<Rgba>)
    }
    println!("peak buffer usage: {} bytes", decoder.stats().peak());
    Ok(())
}
```

### Encode a GIF

```rust
use zengif::{EncodeRequest, EncoderConfig, FrameInput, Limits, Repeat, Rgba, Unstoppable};

fn main() -> zengif::Result<()> {
    let (width, height) = (100, 100);

    // Three solid-color frames.
    let red:   Vec<Rgba> = vec![Rgba::rgb(255, 0, 0); width as usize * height as usize];
    let green: Vec<Rgba> = vec![Rgba::rgb(0, 255, 0); width as usize * height as usize];
    let blue:  Vec<Rgba> = vec![Rgba::rgb(0, 0, 255); width as usize * height as usize];

    let config = EncoderConfig::new().repeat(Repeat::Infinite);
    let limits = Limits::default();

    let mut encoder = EncodeRequest::new(&config, width, height)
        .limits(&limits)
        .stop(&Unstoppable)
        .build()?;

    encoder.add_frame(FrameInput::new(width, height, 50, red))?;   // 500ms
    encoder.add_frame(FrameInput::new(width, height, 50, green))?; // 500ms
    encoder.add_frame(FrameInput::new(width, height, 50, blue))?;  // 500ms

    let output: Vec<u8> = encoder.finish()?;
    std::fs::write("output.gif", &output)?;
    Ok(())
}
```

The three layers — `EncoderConfig` (knobs) → `EncodeRequest<'a>` (dimensions +
limits + cancellation) → `Encoder<'a>` (streaming `add_frame`/`finish`) — keep the
common path short while exposing every knob on the config.

## Usage

`FrameInput` and `ComposedFrame` store `Vec<zengif::Rgba>`. Enable
`rgb-interop` for conversions to and from `rgb::RGB8` and `rgb::RGBA8`.
Enable `imgref-interop` for `ImgRef` and `ImgVec` conversions as well.
The default zenquant backend works without either dependency. The optional
imagequant backend can pull in `rgb` independently.

- Re-encode composed frames and preserve their palettes. [Transcoding guide](https://github.com/imazen/zengif/blob/main/docs/usage.md#decode-and-re-encode)
- Bound dimensions, memory and animation duration with `Limits`. [Resource limits](https://github.com/imazen/zengif/blob/main/docs/usage.md#memory-protection)
- Pass an `enough::Stop` token to cancel work. Match on `error.error()` and log `error.full_trace()` for source locations and context. [Cancellation](https://github.com/imazen/zengif/blob/main/docs/usage.md#cancellation) · [Error diagnostics](https://github.com/imazen/zengif/blob/main/docs/usage.md#error-diagnostics)

## What zengif adds over `gif`

zengif adapts [image-gif](https://github.com/image-rs/image-gif) as a private module and uses [`weezl`](https://crates.io/crates/weezl) for LZW. It adds
the pieces a service handling untrusted GIF uploads needs:

- **Frame compositing built in** — every decoded frame arrives as a full-canvas RGBA buffer
  with disposal methods and 1-bit transparency already applied. (The `gif` crate exposes raw
  sub-frames; [`gif-dispose`](https://crates.io/crates/gif-dispose) is the usual companion
  for compositing — zengif folds that step in.)
- **Bounded, tracked memory** — header-first validation checks dimensions before
  allocating frame buffers. Set resource ceilings with `Limits` and inspect
  tracked usage through `Stats`.
- **Cooperative cancellation** — stop a decode or encode mid-stream when a client disconnects,
  via the [`enough`](https://crates.io/crates/enough) `Stop` trait.
- **Error tracing** — every error carries its `file:line` capture site (via
  [`whereat`](https://crates.io/crates/whereat)) for structured production logs.
- **Quantized encoding** — pluggable palette quantizers with post-quantization
  canvas diffing, temporal dithering stabilization, automatic scene-cut detection,
  and shared-palette modes for small animated output, plus an automatic byte-exact
  fast path for grayscale content.

## Encoding and quantizers

With default features, `zenquant` is enabled and selected automatically:

```rust
use zengif::{EncoderConfig, Quantizer};

let config = EncoderConfig::new()
    .quantizer(Quantizer::auto());  // Picks best available (zenquant by default)
```

To use a specific quantizer, enable its feature and select it explicitly:

```bash
cargo add zengif --no-default-features --features std,imagequant
```

```rust
let config = EncoderConfig::new()
    .quantizer(Quantizer::imagequant());
```

When every opaque pixel of a frame is gray (`R == G == B` — document scans, plots, line
art), the encoder takes an **automatic, byte-exact fast path**: it builds the exact 8-bit
gray palette directly and skips the general histogram + k-means search. It engages only at
lossless intent (`quality == 100` / `Fidelity::Lossless`), is content-detected with one
early-exiting scan, and never costs bytes — color frames fall straight through to the
configured quantizer. See the [grayscale rate/distortion analysis](https://github.com/imazen/zengif/blob/main/benchmarks/grayscale_rd_2026-06-13.md).

### Quantizer options

Auto-selection priority (top to bottom):

| Feature | License | Quality | Speed | Notes |
|---------|---------|---------|-------|-------|
| `zenquant` (default) | AGPL-3.0 | Best perceptual | Medium | Butteraugli/SSIMULACRA2 metrics |
| `quantette` | MIT/Apache-2.0 | Very good | Fast | Oklab k-means |
| `imagequant` | GPL-3.0* | Good, smallest files | Medium | Compressible dithering patterns |
| `quantizr` | MIT | Good | Fast | |
| `color_quant` | MIT | Acceptable | Fastest | Good for high-throughput |

*[imagequant](https://github.com/ImageOptim/libimagequant) is GPL-3.0-or-later. [Commercial license available from upstream](https://pngquant.org).

**Default features include AGPL code.** `cargo add zengif` enables `zenquant`, which is AGPL-3.0 or commercial. For permissive-only licensing, disable default features and pick a quantizer:

```toml
zengif = { version = "0.9", default-features = false, features = ["std", "quantette"] }
```

Without *any* quantizer feature, zengif is MIT/Apache-2.0 but encoding requires pre-indexed frames.

## no_std / WASM

For WASM or embedded, disable the default `std` feature:

```toml
zengif = { version = "0.9", default-features = false }
```

Use `decode_gif` for a complete slice or `IncrementalDecoder` for chunks.
After each `push`, keep the unconsumed suffix and process any composed frame
through `frame()` before advancing again. Supply another chunk on `NeedInput`
and call `finish()` once the source reaches EOF. The returned frame view
borrows the decoder's zenpixels canvas.

Build an `Encoder` through `EncodeRequest` and add frames in display order.
Supply a global or per-frame palette, or enable `features = ["zenquant"]`
to generate palettes from RGBA pixels. Use `take_output` to append available
bytes to your output buffer, then append the remaining bytes returned by
`finish()`. Reader and writer adapters and the other quantizer backends
require `std`.

<!-- crates.io:skip-start -->
## Benchmarks

Benchmark sources live in [`benches/`](https://github.com/imazen/zengif/tree/main/benches)
(`codec.rs`, `decode_bench.rs`); committed results and their provenance are under
[`benchmarks/`](https://github.com/imazen/zengif/tree/main/benchmarks) — see
[`benchmarks/README.md`](https://github.com/imazen/zengif/blob/main/benchmarks/README.md)
for the index and reproduction steps. All runs use runtime SIMD dispatch (**no**
`-C target-cpu=native`).

Measured, committed findings:

- **Grayscale fast path** ([`grayscale_rd_2026-06-13.md`](https://github.com/imazen/zengif/blob/main/benchmarks/grayscale_rd_2026-06-13.md)) —
  on the 28 strictly-grayscale images of the imazen-26 corpus, the gray fast path is
  **byte-for-byte identical to the best lossless backend on all 28** and **~8.5× faster**
  (mean) than the `zenquant` baseline, with byte-exact round-trips. It already sits on the
  lossless optimum (LZW size is invariant to palette order), so there is no lossless byte
  left to recover.
- **Encode peak memory** ([`zengif_encode_mem_2026-06-23.tsv`](https://github.com/imazen/zengif/blob/main/benchmarks/zengif_encode_mem_2026-06-23.tsv)) —
  single-frame VmHWM scales as roughly **1.6 MB + 41.5 B/px** (zenquant / imagequant resource
  profile), the model the `heuristics` resource estimator is calibrated against.

Reproduce the microbenchmarks:

```sh
git clone https://github.com/imazen/zengif && cd zengif
cargo bench --bench codec          # encode/decode groups (zenbench, criterion-compat)
cargo bench --bench decode_bench   # decode-focused groups
```
<!-- crates.io:skip-end -->

## AI-generated code notice

Developed with Claude (Anthropic). Not all code has been manually reviewed. Review critical paths before production use.

## License & Support
**Imazen-Supported:** Tier 1 — Core Production · **API (Semver):** Evolving

Sustainably maintained by [Imazen](https://www.imazen.io). Our business, for the last 15 years, has been entirely focused on providing reliable OSS libraries, tools, and imaging servers to developers. Need our dual-licensed `zen*` codecs or imaging servers in closed-source or SaaS projects? One [All Products Pack](https://www.imazen.io/pricing) commercial-permissive license covers all of them (starting at $1 for qualifying startups/OSS).

zengif itself is **MIT OR Apache-2.0**, at your option.

**Default features pull in AGPL code.** The `zenquant` quantizer (enabled by default) is
AGPL-3.0 or commercial. The `imagequant` quantizer is GPL-3.0-or-later
([commercial license available from upstream](https://pngquant.org)). For fully permissive
licensing, disable defaults and use `quantette`, `quantizr`, or `color_quant`:

```toml
zengif = { version = "0.9", default-features = false, features = ["std", "quantette"] }
```

- Apache License 2.0 — [LICENSE-APACHE](https://github.com/imazen/zengif/blob/main/LICENSE-APACHE)
- MIT License — [LICENSE-MIT](https://github.com/imazen/zengif/blob/main/LICENSE-MIT)

### Production supply chain

- `zencodec`, `zenpixels`, `zenmeta`, `linear-srgb`, and `garb` provide codec,
  pixel, metadata, color, and buffer support. `enough` and `whereat` provide
  cancellation and error traces.
- The private GIF parser and writer are adapted from image-gif. Both upstream
  licenses ship with the sources. `weezl` supplies LZW. `bytemuck`, `rgb`,
  and `thiserror` support safe pixel casts, pixel types, and error definitions.
  Optional quantizer dependencies are listed under [Quantizer options](#quantizer-options).

## Part of the Imazen Ecosystem

| | |
|:--|:--|
| **Codecs** ¹ | [zenjpeg] · [zenpng] · [zenwebp] · **zengif** · [zenavif] · [zenjxl] · [zenjxl-decoder] · [jxl-encoder] · [zenbitmaps] · [zentiff] · [ultrahdr] |
| Internals & compression | [rav1d-safe] · [zenavif-parse] · [zenavif-serialize] · [zenav1-svt] · [zenflate] · [zenzstd] · [zenhash] |
| Processing & color | [zenresize] · [zenquant] · [zenblend] · [zenfilters] · [zensally] · [zentone] · [zenpixels] · [zenpixels-convert] · [linear-srgb] · [garb] · [zenyuv] · [lcms] |
| Pipeline, metrics & ML | [zenpipe] · [zencodec] · [zencodecs] · [zenlayout] · [zennode] · [zenwasm] · [zensim] · [zensim-regress] · [fast-ssim2] · [butteraugli] · [zenanalyze] · [zenpredict] · [zenpicker] · [zenanalyze-api] · [imazen-26] |
| Rust foundations | [archmage] · [magetypes] · [magemath] · [enough] · [how-far] · [how-far-really] · [whereat] · [zenbench] · [winarm-cpufeatures] · [cargo-copter] · [cargo-read] |
| Products & catalog | [Imageflow] ([.NET][imageflow-dotnet] · [Node][imageflow-node] · [Go][imageflow-go]) · [Imageflow Server] · [ImageResizer] (C#) · [All 80+ crates & support tiers](https://www.imazen.io/open-source) · [All Products Pack](https://www.imazen.io/pricing) |

<sub>¹ 100% safe, pure-Rust codecs</sub>

[Imazen Open Source](https://www.imazen.io/open-source) · [All Products Pack ($1+)](https://www.imazen.io/pricing) · [@imazen](https://github.com/imazen) · [@lilith](https://github.com/lilith) · [lib.rs/~lilith](https://lib.rs/~lilith)

[zenjpeg]: https://github.com/imazen/zenjpeg
[zenpng]: https://github.com/imazen/zenpng
[zenwebp]: https://github.com/imazen/zenwebp
[zenavif]: https://github.com/imazen/zenavif
[zenjxl]: https://github.com/imazen/zenjxl
[zenjxl-decoder]: https://github.com/imazen/zenjxl-decoder
[jxl-encoder]: https://github.com/imazen/jxl-encoder
[zenbitmaps]: https://github.com/imazen/zenbitmaps
[zentiff]: https://github.com/imazen/zenextras
[ultrahdr]: https://github.com/imazen/ultrahdr
[rav1d-safe]: https://github.com/imazen/rav1d-safe
[zenavif-parse]: https://github.com/imazen/zenavif
[zenavif-serialize]: https://github.com/imazen/zenavif
[zenav1-svt]: https://github.com/imazen/zenav1-svt
[zenflate]: https://github.com/imazen/zenflate
[zenzstd]: https://github.com/imazen/zenzstd
[zenhash]: https://github.com/imazen/zenhash
[zenresize]: https://github.com/imazen/zenresize
[zenquant]: https://github.com/imazen/zenquant
[zenblend]: https://github.com/imazen/zenblend
[zenfilters]: https://github.com/imazen/zenpipe
[zensally]: https://github.com/imazen/zensally
[zentone]: https://github.com/imazen/zentone
[zenpixels]: https://github.com/imazen/zenpixels
[zenpixels-convert]: https://github.com/imazen/zenpixels
[linear-srgb]: https://github.com/imazen/linear-srgb
[garb]: https://github.com/imazen/garb
[zenyuv]: https://github.com/imazen/zenjpeg
[lcms]: https://github.com/imazen/lcms
[zenpipe]: https://github.com/imazen/zenpipe
[zencodec]: https://github.com/imazen/zencodec
[zencodecs]: https://github.com/imazen/zenpipe
[zenlayout]: https://github.com/imazen/zenpipe
[zennode]: https://github.com/imazen/zennode
[zenwasm]: https://github.com/imazen/zenwasm
[zensim]: https://github.com/imazen/zensim
[zensim-regress]: https://github.com/imazen/zensim
[fast-ssim2]: https://github.com/imazen/fast-ssim2
[butteraugli]: https://github.com/imazen/butteraugli
[zenanalyze]: https://github.com/imazen/zenanalyze
[zenpredict]: https://github.com/imazen/zenanalyze
[zenpicker]: https://github.com/imazen/zenanalyze
[zenanalyze-api]: https://github.com/imazen/zenanalyze
[imazen-26]: https://github.com/imazen/imazen-26
[archmage]: https://github.com/imazen/archmage
[magetypes]: https://github.com/imazen/archmage
[magemath]: https://github.com/imazen/archmage
[enough]: https://github.com/imazen/enough
[how-far]: https://github.com/imazen/how-far
[how-far-really]: https://github.com/imazen/how-far
[whereat]: https://github.com/lilith/whereat
[zenbench]: https://github.com/imazen/zenbench
[winarm-cpufeatures]: https://github.com/imazen/winarm-cpufeatures
[cargo-copter]: https://github.com/imazen/cargo-copter
[cargo-read]: https://github.com/imazen/cargo-read
[Imageflow]: https://github.com/imazen/imageflow
[Imageflow Server]: https://github.com/imazen/imageflow-dotnet-server
[ImageResizer]: https://github.com/imazen/resizer
[imageflow-dotnet]: https://github.com/imazen/imageflow-dotnet
[imageflow-node]: https://github.com/imazen/imageflow-node
[imageflow-go]: https://github.com/imazen/imageflow-go
