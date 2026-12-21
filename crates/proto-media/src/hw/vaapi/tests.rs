//! Unit tests for the hardware encoder's pure decision logic: no driver,
//! no mock library, no I/O — selection preferences, geometry math, color
//! conversion, layout validation and the probe's access-unit gate.

use super::ffi::{
    VAImage, VAImageFormat, VA_ENTRYPOINT_ENC_SLICE, VA_ENTRYPOINT_ENC_SLICE_LP,
    VA_PROFILE_H264_BASELINE, VA_PROFILE_H264_CONSTRAINED_BASELINE, VA_PROFILE_H264_HIGH,
    VA_PROFILE_H264_MAIN, VA_RC_CBR, VA_RC_CQP, VA_RC_VBR, VA_RC_VBR_CONSTRAINED,
};
use super::{
    coded_buffer_size, geometry_within_h264_level, plane_window, probe_pattern, rgba_to_uv,
    select_entrypoint, select_profile, select_rate_control, validate_image_layout,
    verify_probe_frame, PROBE_HEIGHT, PROBE_WIDTH,
};
use crate::{EncodedFrame, OpenH264Encoder};

#[test]
fn profile_selection_prefers_constrained_baseline_then_baseline() {
    let all = [
        VA_PROFILE_H264_CONSTRAINED_BASELINE,
        VA_PROFILE_H264_MAIN,
        VA_PROFILE_H264_HIGH,
    ];
    assert_eq!(
        select_profile(&all),
        Some(VA_PROFILE_H264_CONSTRAINED_BASELINE)
    );
    let baseline_only = [
        VA_PROFILE_H264_MAIN,
        VA_PROFILE_H264_HIGH,
        VA_PROFILE_H264_BASELINE,
    ];
    assert_eq!(
        select_profile(&baseline_only),
        Some(VA_PROFILE_H264_BASELINE)
    );
    // Main/High-only drivers must be rejected: a higher-profile SPS would
    // violate the negotiated WebRTC session profile.
    assert_eq!(
        select_profile(&[VA_PROFILE_H264_MAIN, VA_PROFILE_H264_HIGH]),
        None
    );
    assert_eq!(select_profile(&[]), None);
}

#[test]
fn entrypoint_selection_prefers_slice_level() {
    assert_eq!(
        select_entrypoint(&[VA_ENTRYPOINT_ENC_SLICE]),
        Some(VA_ENTRYPOINT_ENC_SLICE)
    );
    // Order in the driver list must not matter: slice-level wins.
    assert_eq!(
        select_entrypoint(&[VA_ENTRYPOINT_ENC_SLICE_LP, VA_ENTRYPOINT_ENC_SLICE]),
        Some(VA_ENTRYPOINT_ENC_SLICE)
    );
    assert_eq!(
        select_entrypoint(&[VA_ENTRYPOINT_ENC_SLICE_LP]),
        Some(VA_ENTRYPOINT_ENC_SLICE_LP)
    );
    assert_eq!(select_entrypoint(&[3]), None);
    assert_eq!(select_entrypoint(&[]), None);
}

#[test]
fn rate_control_selection_follows_preference_order() {
    // VBR > CBR > constrained VBR > CQP; empty/absent advertisement
    // defaults to VBR (the software encoder's mode).
    assert_eq!(select_rate_control(Some(VA_RC_VBR | VA_RC_CBR)), VA_RC_VBR);
    assert_eq!(
        select_rate_control(Some(VA_RC_CBR | VA_RC_VBR_CONSTRAINED)),
        VA_RC_CBR
    );
    assert_eq!(
        select_rate_control(Some(VA_RC_VBR_CONSTRAINED | VA_RC_CQP)),
        VA_RC_VBR_CONSTRAINED
    );
    assert_eq!(select_rate_control(Some(VA_RC_CQP)), VA_RC_CQP);
    assert_eq!(select_rate_control(Some(0)), VA_RC_VBR);
    assert_eq!(select_rate_control(None), VA_RC_VBR);
}

#[test]
fn coded_buffer_size_bounds() {
    assert_eq!(coded_buffer_size(64, 64).unwrap(), 3 * 64 * 64 + (1 << 16));
    // u32::MAX geometry overflows the u64 math or the u32 bound.
    assert!(coded_buffer_size(u32::MAX, u32::MAX).is_err());
    assert!(coded_buffer_size(65536, 65536).is_err());
}

#[test]
fn bt601_video_range_conversion_reference_values() {
    // Grey: chroma neutral under any grey level.
    assert_eq!(rgba_to_uv(235, 235, 235), (128, 128));
    assert_eq!(rgba_to_uv(0, 0, 0), (128, 128));
    assert_eq!(rgba_to_uv(255, 255, 255), (128, 128));
    // Primaries land inside the video-range chroma window (16..=240).
    assert_eq!(rgba_to_uv(255, 0, 0), (90, 240)); // red
    assert_eq!(rgba_to_uv(0, 255, 0), (54, 34)); // green
    assert_eq!(rgba_to_uv(0, 0, 255), (240, 110)); // blue
    for r in 0..=255 {
        for g in [0, 128, 255] {
            for b in [0, 64, 255] {
                let (u, v) = rgba_to_uv(r, g, b);
                assert!(
                    (16..=240).contains(&u),
                    "U out of video range for ({r},{g},{b}): {u}"
                );
                assert!(
                    (16..=240).contains(&v),
                    "V out of video range for ({r},{g},{b}): {v}"
                );
            }
        }
    }
}

#[test]
fn probe_pattern_is_a_deterministic_checkerboard() {
    let pattern = probe_pattern(64, 64);
    assert_eq!(pattern.len(), 64 * 64 * 4);
    let pixel = |x: usize, y: usize| {
        let i = (y * 64 + x) * 4;
        (pattern[i], pattern[i + 1], pattern[i + 2], pattern[i + 3])
    };
    assert_eq!(pixel(0, 0), (235, 235, 235, 255)); // cell (0,0): bright
    assert_eq!(pixel(40, 8), (16, 16, 16, 255)); // cell (1,0): dark
    assert_eq!(pixel(40, 40), (235, 235, 235, 255)); // cell (1,1): bright
    assert_eq!(
        probe_pattern(PROBE_WIDTH, PROBE_HEIGHT).len() as u32,
        PROBE_WIDTH * PROBE_HEIGHT * 4
    );
}

fn packed_image(width: u16, height: u16) -> VAImage {
    let chroma_w = width / 2;
    let chroma_h = height / 2;
    VAImage {
        image_id: 1,
        format: VAImageFormat {
            fourcc: 0x30323449,
            byte_order: 0,
            bits_per_pixel: 8,
            depth: 0,
            red_mask: 0,
            green_mask: 0,
            blue_mask: 0,
            alpha_mask: 0,
            va_reserved: [0; 4],
        },
        buf: 2,
        width,
        height,
        data_size: (width as u32) * (height as u32) + 2 * (chroma_w as u32) * (chroma_h as u32),
        num_planes: 3,
        pitches: [width as u32, chroma_w as u32, chroma_w as u32],
        offsets: [
            0,
            (width as u32) * (height as u32),
            (width as u32) * (height as u32) + (chroma_w as u32) * (chroma_h as u32),
        ],
        num_palette_entries: 0,
        entry_bytes: 0,
        component_order: [0; 4],
        va_reserved: [0; 4],
    }
}

#[test]
fn image_layout_validation_accepts_packed_i420_and_rejects_bad_ones() {
    let image = packed_image(64, 64);
    assert!(validate_image_layout(&image, 64, 64).is_ok());

    // I420 fourcc with a two-plane layout: rejected — the I420 contract
    // is three planes (Y/U/V); a driver reporting otherwise is lying and
    // must not be written as I420.
    let mut two_planes = packed_image(64, 64);
    two_planes.num_planes = 2;
    assert!(validate_image_layout(&two_planes, 64, 64).is_err());

    // Pitch below the required width: rejected.
    let mut tight = packed_image(64, 64);
    tight.pitches[0] = 32;
    assert!(validate_image_layout(&tight, 64, 64).is_err());

    // Plane extent beyond data_size: rejected.
    let mut truncated = packed_image(64, 64);
    truncated.data_size = 4096;
    assert!(validate_image_layout(&truncated, 64, 64).is_err());

    // Geometry mismatch: rejected.
    assert!(validate_image_layout(&packed_image(64, 64), 62, 64).is_err());
}

/// A two-plane NV12 image at `width`x`height`: Y plane plus one
/// interleaved UV plane (U first), packed pitches/offsets.
fn nv12_image(width: u16, height: u16) -> VAImage {
    let chroma_w = width / 2;
    let chroma_h = height / 2;
    let y_bytes = (width as u32) * (height as u32);
    let uv_bytes = 2 * (chroma_w as u32) * (chroma_h as u32);
    VAImage {
        image_id: 1,
        format: VAImageFormat {
            fourcc: super::FOURCC_NV12,
            byte_order: 0,
            bits_per_pixel: 8,
            depth: 0,
            red_mask: 0,
            green_mask: 0,
            blue_mask: 0,
            alpha_mask: 0,
            va_reserved: [0; 4],
        },
        buf: 2,
        width,
        height,
        data_size: y_bytes + uv_bytes,
        num_planes: 2,
        pitches: [width as u32, 2 * chroma_w as u32, 0],
        offsets: [0, y_bytes, 0],
        num_palette_entries: 0,
        entry_bytes: 0,
        component_order: [0; 4],
        va_reserved: [0; 4],
    }
}

#[test]
fn image_layout_validation_accepts_nv12_and_rejects_foreign_formats() {
    // The common two-plane NV12 encode surface is accepted, and the
    // resolved format is reported so the conversion writes interleaved UV.
    let image = nv12_image(64, 64);
    assert_eq!(
        validate_image_layout(&image, 64, 64),
        Ok(super::InputSurfaceFormat::Nv12)
    );
    // The I420 helper reports its format too.
    assert_eq!(
        validate_image_layout(&packed_image(64, 64), 64, 64),
        Ok(super::InputSurfaceFormat::I420)
    );

    // NV12 fourcc with three planes: rejected (plane count must match the
    // fourcc's layout).
    let mut three = nv12_image(64, 64);
    three.num_planes = 3;
    assert!(validate_image_layout(&three, 64, 64).is_err());

    // NV12 chroma pitch below the interleaved pair width (2 * chroma):
    // rejected.
    let mut tight = nv12_image(64, 64);
    tight.pitches[1] = 32;
    assert!(validate_image_layout(&tight, 64, 64).is_err());

    // NV12 plane extent beyond data_size: rejected.
    let mut truncated = nv12_image(64, 64);
    truncated.data_size = 4096;
    assert!(validate_image_layout(&truncated, 64, 64).is_err());

    // NV21 (V-first interleaving): a different fourcc — never written as
    // NV12, rejected on the fourcc itself.
    let mut nv21 = nv12_image(64, 64);
    nv21.format.fourcc = 0x3132564E; // 'N','V','2','1'
    assert!(validate_image_layout(&nv21, 64, 64).is_err());

    // A different three-plane format (I422 fourcc): never treated as I420.
    let mut i422 = packed_image(64, 64);
    i422.format.fourcc = 0x32323449; // 'I','4','2','2'
    assert!(validate_image_layout(&i422, 64, 64).is_err());

    // Unknown fourcc: rejected with a diagnostic, whatever the planes.
    let mut garbage = packed_image(64, 64);
    garbage.format.fourcc = 0xdead_beef;
    assert!(validate_image_layout(&garbage, 64, 64).is_err());
}

#[test]
fn plane_window_rejects_overflowing_planes() {
    let image = packed_image(64, 64);
    assert_eq!(plane_window(&image, 0, 64, 6144).unwrap(), (0, 4096));
    assert_eq!(plane_window(&image, 1, 32, 6144).unwrap(), (4096, 1024));
    // data_size too small for the V plane window.
    assert!(plane_window(&image, 2, 32, 5000).is_err());
    // Pitch overflow guard.
    let mut huge = packed_image(64, 64);
    huge.pitches[0] = u32::MAX;
    assert!(plane_window(&huge, 0, 64, u32::MAX as usize).is_err());
}

#[test]
fn geometry_gate_matches_the_level_3_1_envelope() {
    // The WebRTC layer advertises 42e01f (Baseline, level 3.1): the
    // hardware path is capped at level 3.1's MaxFS (3600 macroblocks).
    // Probe geometry 130x130 → 9x9 = 81 macroblocks.
    assert!(geometry_within_h264_level(130, 130));
    // 640x360 → 40x23 = 920.
    assert!(geometry_within_h264_level(640, 360));
    // 720p → 80x45 = 3600: exactly MaxFS, allowed.
    assert!(geometry_within_h264_level(1280, 720));
    // One macroblock row more → 3680 > 3600: rejected.
    assert!(!geometry_within_h264_level(1280, 722));
    // 1080p → 120x68 = 8160: rejected (software fallback).
    assert!(!geometry_within_h264_level(1920, 1080));
    // u32::MAX geometry: no overflow panic, rejected.
    assert!(!geometry_within_h264_level(u32::MAX, u32::MAX));
}

#[test]
fn probe_verification_accepts_real_idr_and_rejects_garbage() {
    // A genuine OpenH264 IDR of the probe pattern passes the structure
    // check and the decode-back luma gate.
    let pattern = probe_pattern(PROBE_WIDTH, PROBE_HEIGHT);
    let mut encoder = OpenH264Encoder::new(PROBE_WIDTH, PROBE_HEIGHT).unwrap();
    let idr = encoder.encode(&pattern, true).unwrap();
    assert!(verify_probe_frame(&idr.data, idr.keyframe, PROBE_WIDTH, PROBE_HEIGHT).is_ok());

    // Structurally plausible but parameter-set-less IDR: rejected.
    let fake = EncodedFrame {
        data: vec![0, 0, 0, 1, 0x65, 0x80],
        keyframe: true,
    };
    assert!(verify_probe_frame(&fake.data, true, 64, 64).is_err());

    // Empty output: rejected.
    assert!(verify_probe_frame(&[], true, 64, 64).is_err());
}
