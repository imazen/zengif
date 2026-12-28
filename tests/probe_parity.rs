//! Probe-vs-decoder parity regression tests (#21, #24, #25).
#![cfg(feature = "std")]

use std::borrow::Cow;

use zencodec::ImageSequence;
use zencodec::decode::{AnimationFrameDecoder, DecodeJob, DecoderConfig};
use zengif::{GifDecoderConfig, Limits, Repeat, Rgba, decode_gif_with, detect};

/// Minimal LZW stream for a 1x1 frame encoding palette index 0.
const LZW_1X1_IDX0: &[u8] = &[0x02, 0x02, 0x44, 0x01, 0x00];

fn header_1x1() -> Vec<u8> {
    let mut g = Vec::new();
    g.extend_from_slice(b"GIF89a");
    g.extend_from_slice(&1u16.to_le_bytes());
    g.extend_from_slice(&1u16.to_le_bytes());
    g.extend_from_slice(&[0x80, 0x00, 0x00]); // 2-entry GCT
    g.extend_from_slice(&[255, 0, 0, 0, 0, 255]); // color 0 = red, color 1 = blue
    g
}

fn push_frame_1x1(g: &mut Vec<u8>) {
    g.extend_from_slice(&[0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0x00]);
    g.extend_from_slice(LZW_1X1_IDX0);
}

fn push_netscape(g: &mut Vec<u8>, repeats: u16) {
    g.extend_from_slice(&[0x21, 0xFF, 0x0B]);
    g.extend_from_slice(b"NETSCAPE2.0");
    let r = repeats.to_le_bytes();
    g.extend_from_slice(&[0x03, 0x01, r[0], r[1], 0x00]);
}

#[test]
fn gce_multi_subblock_probe_matches_decoder() {
    let no_limits = GifDecoderConfig::new().with_limits(Limits::none());
    let mut g = header_1x1();
    g.extend_from_slice(&[
        0x21, 0xF9, 0x03, 0x00, 0x00, 0x00, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00,
    ]);
    push_frame_1x1(&mut g);
    g.push(0x3B);

    let out = decode_gif_with(&g, &no_limits, None).unwrap();
    assert_eq!(out.frames().len(), 1);
    assert_eq!(out.frames()[0].as_rgba(), &[Rgba::new(0, 0, 0, 0)]);

    let probe = detect::probe(&g).unwrap();
    assert!(probe.has_transparency);
    assert_eq!(probe.total_duration_cs, 0);

    let cfg = GifDecoderConfig::new();
    let job_probe = cfg.clone().job().probe(&g).unwrap();
    assert!(job_probe.has_alpha);
    let full_probe = cfg.clone().job().probe_full(&g).unwrap();
    assert!(full_probe.has_alpha);
    let output = cfg.decode(&g).unwrap();
    assert!(output.info().has_alpha);
    assert_eq!(
        output.pixels().to_contiguous_bytes().unwrap().as_ref(),
        &[0, 0, 0, 0]
    );

    let mut g_delay = header_1x1();
    g_delay.extend_from_slice(&[
        0x21, 0xF9, 0x03, 0x00, 0x07, 0x00, 0x04, 0x01, 0x2A, 0x00, 0x00, 0x00,
    ]);
    push_frame_1x1(&mut g_delay);
    g_delay.push(0x3B);

    let delayed = decode_gif_with(&g_delay, &no_limits, None).unwrap();
    assert_eq!(delayed.frames()[0].delay(), 42);
    assert_eq!(delayed.frames()[0].as_rgba(), &[Rgba::new(0, 0, 0, 0)]);
    let p_delay = detect::probe(&g_delay).unwrap();
    assert!(p_delay.has_transparency);
    assert_eq!(p_delay.total_duration_cs, 42);

    let mut g_override = header_1x1();
    g_override.extend_from_slice(&[
        0x21, 0xF9, 0x04, 0x01, 0x32, 0x00, 0x00, 0x04, 0x00, 0x0A, 0x00, 0x00, 0x00,
    ]);
    push_frame_1x1(&mut g_override);
    g_override.push(0x3B);

    let overridden = decode_gif_with(&g_override, &no_limits, None).unwrap();
    assert_eq!(overridden.frames()[0].delay(), 10);
    assert_eq!(overridden.frames()[0].as_rgba(), &[Rgba::rgb(255, 0, 0)]);
    let p_override = detect::probe(&g_override).unwrap();
    assert!(!p_override.has_transparency);
    assert_eq!(p_override.total_duration_cs, 10);
    assert!(
        !GifDecoderConfig::new()
            .job()
            .probe(&g_override)
            .unwrap()
            .has_alpha
    );
}

#[test]
fn netscape_after_first_non_extension_matches_animation_decoder() {
    let no_limits = GifDecoderConfig::new().with_limits(Limits::none());

    let mut after_frame1 = header_1x1();
    push_frame_1x1(&mut after_frame1);
    push_netscape(&mut after_frame1, 4);
    push_frame_1x1(&mut after_frame1);
    after_frame1.push(0x3B);

    let out = decode_gif_with(&after_frame1, &no_limits, None).unwrap();
    assert_eq!(out.frames().len(), 2);
    assert_eq!(out.metadata().repeat(), Repeat::Once);

    let p = detect::probe(&after_frame1).unwrap();
    assert_eq!(p.frame_count, 2);
    assert_eq!(p.repeat, Repeat::Once);

    let cfg = GifDecoderConfig::new();
    let probe_info = cfg.clone().job().probe(&after_frame1).unwrap();
    assert_eq!(
        probe_info.sequence,
        ImageSequence::Animation {
            frame_count: Some(2),
            loop_count: Some(1),
            random_access: false,
        }
    );

    let mut anim = cfg
        .job()
        .animation_frame_decoder(Cow::Borrowed(&after_frame1), &[])
        .unwrap();
    assert_eq!(anim.info().sequence, probe_info.sequence);
    let mut yielded = 0;
    while anim.render_next_frame(None).unwrap().is_some() {
        yielded += 1;
    }
    assert_eq!(yielded, 2);
    assert_eq!(anim.loop_count(), Some(1));

    let mut after_unknown = header_1x1();
    after_unknown.extend_from_slice(&[0x05, 0x00]);
    push_netscape(&mut after_unknown, 4);
    push_frame_1x1(&mut after_unknown);
    push_frame_1x1(&mut after_unknown);
    after_unknown.push(0x3B);

    let out_u = decode_gif_with(&after_unknown, &no_limits, None).unwrap();
    assert_eq!(out_u.frames().len(), 2);
    assert_eq!(out_u.metadata().repeat(), Repeat::Once);
    assert_eq!(detect::probe(&after_unknown).unwrap().repeat, Repeat::Once);
    let mut anim_u = GifDecoderConfig::new()
        .job()
        .animation_frame_decoder(Cow::Borrowed(&after_unknown), &[])
        .unwrap();
    while anim_u.render_next_frame(None).unwrap().is_some() {}
    assert_eq!(anim_u.loop_count(), Some(1));
    assert_eq!(
        anim_u.info().sequence,
        GifDecoderConfig::new()
            .job()
            .probe(&after_unknown)
            .unwrap()
            .sequence
    );

    let mut before_frame1 = header_1x1();
    before_frame1.extend_from_slice(&[0x21, 0xFE, 0x03, b'a', b'b', b'c', 0x00]);
    push_netscape(&mut before_frame1, 4);
    push_frame_1x1(&mut before_frame1);
    push_frame_1x1(&mut before_frame1);
    before_frame1.push(0x3B);

    let out_ok = decode_gif_with(&before_frame1, &no_limits, None).unwrap();
    assert_eq!(out_ok.metadata().repeat(), Repeat::Count(4));
    assert_eq!(
        detect::probe(&before_frame1).unwrap().repeat,
        Repeat::Count(4)
    );
    let mut anim_ok = GifDecoderConfig::new()
        .job()
        .animation_frame_decoder(Cow::Borrowed(&before_frame1), &[])
        .unwrap();
    while anim_ok.render_next_frame(None).unwrap().is_some() {}
    assert_eq!(anim_ok.loop_count(), Some(5));
}

#[test]
fn stray_zero_byte_between_frames_matches_decode_gif() {
    let no_limits = GifDecoderConfig::new().with_limits(Limits::none());
    let mut g = header_1x1();
    push_frame_1x1(&mut g);
    g.push(0x00);
    push_frame_1x1(&mut g);
    g.push(0x3B);

    let out = decode_gif_with(&g, &no_limits, None).unwrap();
    assert_eq!(out.frames().len(), 1);

    let p = detect::probe(&g).unwrap();
    assert_eq!(p.frame_count, 1);
    assert!(!p.is_animated);

    let info = GifDecoderConfig::new().job().probe(&g).unwrap();
    assert_eq!(info.sequence, ImageSequence::Single);

    let full_info = GifDecoderConfig::new().job().probe_full(&g).unwrap();
    assert_eq!(full_info.sequence, ImageSequence::Single);
}
