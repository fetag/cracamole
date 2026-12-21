//! H.264 SPS field validation for hardware-produced access units.
//!
//! The WebRTC layer advertises `profile-level-id=42e01f` — Baseline
//! family, level 3.1 (see `cracamole-web/src/rtc.rs`) — so every access
//! unit the hardware path produces must stay inside that envelope; a
//! browser is never assumed to ignore the negotiation. `profile_idc`,
//! the constraint-flags byte and `level_idc` are the first three syntax
//! elements of the SPS RBSP, so validation reads exactly those three
//! bytes: no full sequence-parameter parse (and therefore no Exp-Golomb
//! decoding) is required. The first three bytes of a valid SPS can never
//! contain an emulation-escape sequence (the escape needs a preceding
//! `00 00`, and `profile_idc` is 66, not 0), so no unescaping is needed
//! either; garbage is rejected by the field rules below.
//!
//! Rules (the receiver envelope `42e01f`):
//!
//! - `profile_idc == 66` (Baseline family; Main/High/etc. are rejected).
//! - `level_idc` within `10..=31` (never above the advertised level 3.1;
//!   below 10 is not a valid level code).
//! - Constraint-flags byte: `set0`+`set1` asserted — the constrained-
//!   baseline family markers that the proven software baseline output
//!   also asserts (measured: OpenH264 0.9.10 Baseline writes `0xC0`) —
//!   with `set4`/`set5`/reserved clear. `set2` (full constrained
//!   baseline) and `set3` (level-1b marker) are optional extras, so the
//!   rule is `(flags & 0xCF) == 0xC0`, i.e. flags in
//!   `{0xC0, 0xD0, 0xE0, 0xF0}`.
//!
//! Dimensions and frame rate are deliberately not read from the SPS:
//! the geometry gate in [`super::VaapiH264Encoder::new`] caps the
//! hardware path at level 3.1's MaxFS (3600 macroblocks) before any
//! driver state is created, the product's ~29.4 fps pacing
//! (`VIDEO_INTERVAL` 34 ms in both protocol sessions) keeps level 3.1's
//! MaxMBPS (108000 = 3600 x 30) satisfied, and the probe's decode-back
//! check verifies the cropped output dimensions at the probe geometry.

/// The SPS NAL unit type (`nal_unit_type == 7`).
const SPS_NAL_TYPE: u8 = 7;

/// The three SPS header bytes that define the receiver envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SpsHeader {
    /// `profile_idc`: 66 = Baseline family.
    pub profile_idc: u8,
    /// Constraint-flags byte: `set0..set5` in bits 7..2, reserved in 1..0.
    pub constraint_flags: u8,
    /// `level_idc`: e.g. 31 = level 3.1.
    pub level_idc: u8,
}

/// Parses the header fields of one SPS NAL (start code included).
///
/// # Errors
///
/// A diagnostic reason for a missing start code, a set forbidden-zero
/// bit, a non-SPS NAL, or a truncated header.
pub(crate) fn parse_sps_header(nal: &[u8]) -> Result<SpsHeader, String> {
    let rest = nal
        .strip_prefix(&[0, 0, 0, 1])
        .or_else(|| nal.strip_prefix(&[0, 0, 1]))
        .ok_or_else(|| "SPS NAL without a start code".to_string())?;
    let Some((&header, payload)) = rest.split_first() else {
        return Err("truncated SPS NAL".to_string());
    };
    if header & 0x80 != 0 {
        return Err("SPS NAL has the forbidden zero bit set".to_string());
    }
    if header & 0x1f != SPS_NAL_TYPE {
        return Err(format!(
            "NAL type {} found where an SPS was expected",
            header & 0x1f
        ));
    }
    if payload.len() < 3 {
        return Err("truncated SPS header".to_string());
    }
    Ok(SpsHeader {
        profile_idc: payload[0],
        constraint_flags: payload[1],
        level_idc: payload[2],
    })
}

/// Enforces the receiver envelope (`42e01f`) on one parsed SPS header.
///
/// # Errors
///
/// A diagnostic reason naming the violated rule.
pub(crate) fn validate_sps_header(header: &SpsHeader) -> Result<(), String> {
    if header.profile_idc != 66 {
        return Err(format!(
            "SPS profile_idc {} is outside the Baseline family (66) advertised as 42e01f",
            header.profile_idc
        ));
    }
    if !(10..=31).contains(&header.level_idc) {
        return Err(format!(
            "SPS level_idc {} exceeds the advertised level 3.1 (31) or is not a valid level code",
            header.level_idc
        ));
    }
    if header.constraint_flags & 0xCF != 0xC0 {
        return Err(format!(
            "SPS constraint flags {:#04x} are not a constrained-baseline-family marker \
             (set0+set1 asserted, set4/set5/reserved clear)",
            header.constraint_flags
        ));
    }
    Ok(())
}

/// Validates every SPS in a hardware access unit against the receiver
/// envelope. An AU without an SPS (a P frame from a real driver, which
/// carries parameter sets only with IDRs) passes; the pipeline's
/// structure gate separately enforces the SPS+PPS+IDR ordering, and
/// [`super::verify_probe_frame`] decode-checks the probe geometry.
///
/// # Errors
///
/// A diagnostic reason when an SPS violates the envelope or is malformed.
pub(crate) fn validate_access_unit_sps(au: &[u8]) -> Result<(), String> {
    for nal in openh264::nal_units(au) {
        let Some(rest) = nal
            .strip_prefix(&[0, 0, 0, 1])
            .or_else(|| nal.strip_prefix(&[0, 0, 1]))
        else {
            // Malformed NAL delimiting: the pipeline's structure gate
            // rejects these; this validator stays focused on SPS fields.
            continue;
        };
        let Some((&header, _)) = rest.split_first() else {
            continue;
        };
        if header & 0x1f != SPS_NAL_TYPE {
            continue;
        }
        validate_sps_header(&parse_sps_header(nal)?)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OpenH264Encoder;

    /// One hand-built SPS NAL (Annex-B, start code + header + the three
    /// header bytes + an RBSP-trailing-ish byte). Only the first three
    /// payload bytes matter to the parser.
    fn sps_nal(profile: u8, flags: u8, level: u8) -> Vec<u8> {
        vec![0, 0, 0, 1, 0x67, profile, flags, level, 0x80]
    }

    fn validate(profile: u8, flags: u8, level: u8) -> Result<(), String> {
        validate_access_unit_sps(&sps_nal(profile, flags, level))
    }

    #[test]
    fn receiver_envelope_accepts_constrained_baseline_family() {
        // set0+set1 asserted, set4/set5/reserved clear; set2 and set3
        // optional: {0xC0, 0xD0, 0xE0, 0xF0} all pass at any valid level.
        for flags in [0xC0, 0xD0, 0xE0, 0xF0] {
            for level in [10, 11, 20, 30, 31] {
                assert!(
                    validate(66, flags, level).is_ok(),
                    "66/{flags:#04x}/{level} must pass"
                );
            }
        }
    }

    #[test]
    fn receiver_envelope_rejects_violations() {
        // Profile: Main/High and everything else.
        assert!(validate(77, 0xE0, 31).is_err());
        assert!(validate(100, 0xE0, 31).is_err());
        // Level: above 3.1 (5.1 is the old fixed value), invalid codes.
        assert!(validate(66, 0xC0, 32).is_err());
        assert!(validate(66, 0xC0, 51).is_err());
        assert!(validate(66, 0xC0, 9).is_err());
        assert!(validate(66, 0xC0, 0).is_err());
        // Constraint flags: missing set0/set1, or set4/set5/reserved set.
        assert!(validate(66, 0x00, 31).is_err());
        assert!(validate(66, 0x80, 31).is_err());
        assert!(validate(66, 0x20, 31).is_err()); // set2 only
        assert!(validate(66, 0x10, 31).is_err()); // set3 only
        assert!(validate(66, 0x08, 31).is_err()); // set4
        assert!(validate(66, 0x04, 31).is_err()); // set5
        assert!(validate(66, 0xC3, 31).is_err()); // reserved bits set
    }

    #[test]
    fn malformed_and_absent_sps_nals() {
        // Forbidden zero bit set.
        assert!(validate_access_unit_sps(&[0, 0, 0, 1, 0xE7, 66, 0xC0, 31]).is_err());
        // Truncated header (fewer than three payload bytes).
        assert!(validate_access_unit_sps(&[0, 0, 0, 1, 0x67, 66]).is_err());
        // A P-frame-like AU without an SPS passes (nothing to validate;
        // the pipeline's structure gate owns AU shape).
        assert!(validate_access_unit_sps(&[0, 0, 0, 1, 0x41, 0x80]).is_ok());
        assert!(validate_access_unit_sps(&[]).is_ok());
        // A second, invalid SPS in the same AU is caught.
        let au = [sps_nal(66, 0xE0, 31), sps_nal(66, 0x00, 31)].concat();
        assert!(validate_access_unit_sps(&au).is_err());
        // Emulation-prevention bytes after the header do not perturb it.
        let escaped = vec![0, 0, 0, 1, 0x67, 66, 0xC0, 31, 0x00, 0x00, 0x03, 0x00, 0x80];
        assert!(validate_access_unit_sps(&escaped).is_ok());
    }

    /// The software encoder's own output — the bytes the mock driver
    /// hands out as canned "hardware" access units — must satisfy the
    /// same envelope, at every geometry the hardware path can be given
    /// (the gate caps it at 720p) and at the probe geometry.
    ///
    /// Measured with openh264 0.9.10 (pinned), Baseline profile, the
    /// product's 30 fps / 2 Mbps configuration: profile 66, flags 0xC0
    /// (set0+set1; the level-1b conversion never triggers here), level
    /// 20 at 130x130 and 64x64, 30 at 640x360, 31 at 1280x720.
    #[test]
    fn openh264_output_stays_inside_the_receiver_envelope() {
        for (width, height) in [(130, 130), (64, 64), (640, 360), (1280, 720)] {
            let mut encoder = OpenH264Encoder::new(width, height).expect("software encoder");
            let rgba = vec![0x80; (width * height * 4) as usize];
            let frame = encoder.encode(&rgba, true).expect("IDR encodes");
            assert!(frame.keyframe);
            validate_access_unit_sps(&frame.data)
                .unwrap_or_else(|e| panic!("{width}x{height}: {e}"));
            let sps = frame
                .data
                .windows(5)
                .position(|w| w == [0, 0, 0, 1, 0x67])
                .map(|start| &frame.data[start..])
                .expect("IDR carries an SPS NAL");
            let header = parse_sps_header(sps).expect("parseable SPS");
            assert_eq!(header.profile_idc, 66, "{width}x{height}");
            assert_eq!(header.constraint_flags, 0xC0, "{width}x{height}");
            assert!(
                (10..=31).contains(&header.level_idc),
                "{width}x{height}: level {}",
                header.level_idc
            );
        }
    }
}
