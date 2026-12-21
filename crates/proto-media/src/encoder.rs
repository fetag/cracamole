//! Software H.264 encoder backed by openh264 (BSD-2-Clause, statically
//! linked from the bundled Cisco sources).

use std::future::Future;
use std::pin::Pin;

use openh264::encoder::{
    BitRate, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, Profile,
    RateControlMode, SpsPpsStrategy, UsageType,
};
use openh264::formats::{RgbaSliceU8, YUVBuffer};
use openh264::OpenH264API;

use crate::{EncodedFrame, MediaError, VideoEncoder};

/// Default target bitrate: 2 Mbps. Overridable via [`OpenH264Encoder::with_bitrate`].
pub const DEFAULT_BITRATE_BPS: u32 = 2_000_000;

/// Encoding frame-rate cap handed to the encoder's rate control.
const FRAMERATE_HZ: f32 = 30.0;

/// GOP ceiling in frames. Periodic IDRs are deliberately rare: over the
/// reliable RDP tunnel loss recovery is not needed, and later stages request
/// keyframes explicitly (PLI/FIR) through `force_keyframe`. A large period
/// also keeps the encoder's output deterministic for tests.
const INTRA_PERIOD_FRAMES: u32 = 300;

/// H.264 encoder using openh264's software implementation.
///
/// The resolution is fixed at construction (I420 requires even dimensions;
/// odd geometries are rejected instead of silently padded — see
/// [`MediaError::InvalidDimensions`]). The RGBA→I420 conversion buffer is
/// reused across frames so steady-state encoding performs no allocation
/// beyond the output bitstream.
pub struct OpenH264Encoder {
    width: u32,
    height: u32,
    encoder: Encoder,
    yuv: YUVBuffer,
}

impl OpenH264Encoder {
    /// Creates an encoder for `width`x`height` with the default bitrate
    /// ([`DEFAULT_BITRATE_BPS`]).
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::InvalidDimensions`] if either dimension is zero
    /// or odd, or [`MediaError::Encoder`] if openh264 rejects the setup.
    pub fn new(width: u32, height: u32) -> Result<Self, MediaError> {
        Self::with_bitrate(width, height, DEFAULT_BITRATE_BPS)
    }

    /// Creates an encoder with an explicit target bitrate in bits per second.
    ///
    /// # Errors
    ///
    /// Same as [`OpenH264Encoder::new`].
    pub fn with_bitrate(width: u32, height: u32, bitrate_bps: u32) -> Result<Self, MediaError> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(MediaError::InvalidDimensions(width, height));
        }
        // `Encoder::new()` would silently use the crate defaults; the config
        // below must actually reach the encoder, hence `with_api_config`.
        let config = EncoderConfig::new()
            .profile(Profile::Baseline)
            .bitrate(BitRate::from_bps(bitrate_bps))
            .max_frame_rate(FrameRate::from_hz(FRAMERATE_HZ))
            .usage_type(UsageType::ScreenContentRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            // openh264 does not support these two optimizations in screen
            // content mode and logs a warning (auto-disabling them) when the
            // config leaves them on; turn them off explicitly.
            .adaptive_quantization(false)
            .background_detection(false)
            // Parameter sets accompany every IDR (the strategy enum controls
            // the SPS/PPS *id* behaviour; emission with IDRs is openh264's
            // default and is asserted by the keyframe test).
            .sps_pps_strategy(SpsPpsStrategy::ConstantId)
            .intra_frame_period(IntraFramePeriod::from_num_frames(INTRA_PERIOD_FRAMES));
        let encoder = Encoder::with_api_config(OpenH264API::from_source(), config)?;
        let yuv = YUVBuffer::new(width as usize, height as usize);
        Ok(Self {
            width,
            height,
            encoder,
            yuv,
        })
    }
}

impl OpenH264Encoder {
    /// Encodes one RGBA frame (row-major, `width * height * 4` bytes) into
    /// an H.264 Annex-B access unit. The synchronous entry point; the
    /// trait's [`VideoEncoder::encode_async`] wraps it for the pipeline.
    pub fn encode(
        &mut self,
        rgba: &[u8],
        force_keyframe: bool,
    ) -> Result<EncodedFrame, MediaError> {
        let expected = self.width as usize * self.height as usize * 4;
        if rgba.len() != expected {
            return Err(MediaError::BufferLengthMismatch {
                got: rgba.len(),
                expected,
            });
        }
        // `RgbaSliceU8::new` panics on a length mismatch or odd dimensions;
        // the length check above and the even-dimension gate in the
        // constructor make both unreachable.
        let src = RgbaSliceU8::new(rgba, (self.width as usize, self.height as usize));
        // Converts RGBA → I420 in the reused buffer (no per-frame allocation).
        self.yuv.read_rgba8(src);
        if force_keyframe {
            self.encoder.force_intra_frame();
        }
        let stream = self.encoder.encode(&self.yuv)?;
        Ok(EncodedFrame {
            data: stream.to_vec(),
            keyframe: stream.frame_type() == FrameType::IDR,
        })
    }
}

impl VideoEncoder for OpenH264Encoder {
    fn encode_async<'a>(
        &'a mut self,
        rgba: &'a [u8],
        force_keyframe: bool,
    ) -> Pin<Box<dyn Future<Output = Result<EncodedFrame, MediaError>> + Send + 'a>> {
        Box::pin(async move { self.encode(rgba, force_keyframe) })
    }

    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openh264::decoder::Decoder;
    use openh264::formats::YUVSource as _;

    /// Synthetic screen-like frame: smooth gradients plus solid blocks.
    ///
    /// The gradients are low spatial frequency (representative of screen-share
    /// content and kind to the rate controller, keeping the round-trip PSNR
    /// comfortably above the threshold even if openh264's auto thread count
    /// varies across machines); the moving block supplies motion and sharp
    /// edges for the P-frame path. Deterministic, no RNG.
    fn synthetic_frame(width: usize, height: usize, index: usize) -> Vec<u8> {
        let mut rgba = Vec::with_capacity(width * height * 4);
        let block_x = (index * 23) % width.saturating_sub(48).max(1);
        for y in 0..height {
            for x in 0..width {
                let mut r = (x * 255 / width.max(1)) as u8;
                let mut g = (y * 255 / height.max(1)) as u8;
                let mut b = 128u8;
                if (block_x..block_x + 48).contains(&x) && (16..64).contains(&y) {
                    r = 255;
                    g = 255;
                    b = 255;
                } else if (8..40).contains(&x)
                    && (height.saturating_sub(40)..height.saturating_sub(8)).contains(&y)
                {
                    // Solid "UI" rectangle that stays put across frames.
                    r = 32;
                    g = 96;
                    b = 200;
                }
                rgba.extend_from_slice(&[r, g, b, 255]);
            }
        }
        rgba
    }

    /// Splits an Annex-B bitstream into NAL units and returns their
    /// `nal_unit_type` (`first header byte & 0x1f`).
    fn nal_types(data: &[u8]) -> Vec<u8> {
        openh264::nal_units(data)
            .map(|nal| {
                let header = if nal.starts_with(&[0u8, 0, 0, 1]) {
                    nal.get(4..)
                } else if nal.starts_with(&[0u8, 0, 1]) {
                    nal.get(3..)
                } else {
                    None
                };
                header.and_then(|rest| rest.first()).map_or(0, |b| b & 0x1f)
            })
            .collect()
    }

    fn contains_start_code(data: &[u8]) -> bool {
        data.windows(4).any(|w| w == [0, 0, 0, 1]) || data.windows(3).any(|w| w == [0, 0, 1])
    }

    #[test]
    fn encodes_rgba_frames_into_h264_annex_b_stream() {
        let (width, height) = (320u32, 240u32);
        let mut encoder = OpenH264Encoder::new(width, height).expect("encoder builds");
        assert_eq!(encoder.dimensions(), (width, height));

        // First frame plus several follow-ups: every output must be a
        // non-empty Annex-B stream with at least one start code.
        for index in 0..5 {
            let rgba = synthetic_frame(width as usize, height as usize, index);
            let frame = encoder.encode(&rgba, index == 0).expect("encode succeeds");
            assert!(!frame.data.is_empty(), "frame {index} produced no data");
            assert!(
                contains_start_code(&frame.data),
                "frame {index} has no NAL start code"
            );
        }
    }

    #[test]
    fn forced_keyframe_carries_sps_pps_and_idr() {
        let (width, height) = (320u32, 240u32);
        let mut encoder = OpenH264Encoder::new(width, height).expect("encoder builds");
        let rgba = synthetic_frame(width as usize, height as usize, 0);

        let frame = encoder.encode(&rgba, true).expect("encode succeeds");
        assert!(frame.keyframe, "forced frame must be marked keyframe");

        let types = nal_types(&frame.data);
        assert!(types.contains(&7), "keyframe must carry SPS (type 7)");
        assert!(types.contains(&8), "keyframe must carry PPS (type 8)");
        assert!(types.contains(&5), "keyframe must carry IDR (type 5)");
    }

    #[test]
    fn subsequent_frames_are_non_keyframe_p_frames() {
        let (width, height) = (320u32, 240u32);
        let mut encoder = OpenH264Encoder::new(width, height).expect("encoder builds");

        // Establish a keyframe first, then encode plain frames. The large
        // intra period keeps the encoder from inserting its own IDR mid-run;
        // if it ever does, the NAL-type assertion tolerates type 5 but the
        // keyframe flag must then be true, which this loop checks.
        let first = synthetic_frame(width as usize, height as usize, 0);
        assert!(encoder.encode(&first, true).expect("keyframe").keyframe);

        for index in 1..6 {
            let rgba = synthetic_frame(width as usize, height as usize, index);
            let frame = encoder.encode(&rgba, false).expect("encode succeeds");
            let types = nal_types(&frame.data);
            if types.contains(&5) {
                // Encoder chose an IDR on its own: it must be flagged.
                assert!(frame.keyframe, "spontaneous IDR must be flagged keyframe");
            } else {
                assert!(
                    !frame.keyframe,
                    "non-IDR frame {index} must not be flagged keyframe"
                );
                assert!(
                    types.contains(&1),
                    "P frame {index} must carry a non-IDR slice (type 1)"
                );
            }
        }
    }

    #[test]
    fn wrong_length_input_is_rejected_without_panicking() {
        let mut encoder = OpenH264Encoder::new(64, 64).expect("encoder builds");
        let expected = 64 * 64 * 4;
        let good = vec![0u8; expected];

        let err = encoder
            .encode(&good[..expected - 1], false)
            .expect_err("short buffer");
        match err {
            MediaError::BufferLengthMismatch { got, expected: e } => {
                assert_eq!(got, expected - 1);
                assert_eq!(e, expected);
            }
            other => panic!("unexpected error: {other}"),
        }

        let err = encoder
            .encode(&vec![0u8; expected + 1], false)
            .expect_err("long buffer");
        match err {
            MediaError::BufferLengthMismatch { got, expected: e } => {
                assert_eq!(got, expected + 1);
                assert_eq!(e, expected);
            }
            other => panic!("unexpected error: {other}"),
        }

        // The encoder still works after the rejected calls.
        assert!(
            encoder
                .encode(&good, false)
                .expect("encode after errors")
                .data
                .len()
                > 4
        );
    }

    #[test]
    fn invalid_dimensions_are_rejected() {
        assert!(matches!(
            OpenH264Encoder::new(0, 64),
            Err(MediaError::InvalidDimensions(0, 64))
        ));
        assert!(matches!(
            OpenH264Encoder::new(64, 0),
            Err(MediaError::InvalidDimensions(64, 0))
        ));
        // I420 chroma subsampling needs even dimensions.
        assert!(matches!(
            OpenH264Encoder::new(65, 64),
            Err(MediaError::InvalidDimensions(65, 64))
        ));
        assert!(matches!(
            OpenH264Encoder::new(64, 63),
            Err(MediaError::InvalidDimensions(64, 63))
        ));
    }

    #[test]
    fn decode_roundtrip_luma_psnr_exceeds_threshold() {
        let (width, height) = (320usize, 240usize);
        let frames: Vec<Vec<u8>> = (0..8)
            .map(|index| synthetic_frame(width, height, index))
            .collect();

        // Encode the whole run, feeding each access unit separately.
        let mut encoder =
            OpenH264Encoder::with_bitrate(width as u32, height as u32, DEFAULT_BITRATE_BPS)
                .expect("encoder builds");
        let mut streams: Vec<Vec<u8>> = Vec::new();
        for (index, rgba) in frames.iter().enumerate() {
            streams.push(
                encoder
                    .encode(rgba, index == 0)
                    .expect("encode succeeds")
                    .data,
            );
        }

        // Baseline profile has no B-frames, so decode order matches encode
        // order; `flush_remaining` releases anything still buffered. Collect
        // owned copies of each decoded luma plane (the decoder's planes are
        // stride-padded and borrow the decoder).
        let mut decoder = Decoder::new().expect("decoder builds");
        let mut decoded_luma: Vec<(Vec<u8>, usize)> = Vec::new();
        for stream in &streams {
            if let Some(image) = decoder.decode(stream).expect("decode succeeds") {
                assert_eq!(
                    image.dimensions(),
                    (width, height),
                    "decoded dimensions must match the encoder geometry"
                );
                decoded_luma.push(luma_plane(&image));
            }
        }
        for image in decoder.flush_remaining().expect("flush succeeds") {
            decoded_luma.push(luma_plane(&image));
        }
        assert!(
            !decoded_luma.is_empty(),
            "decoder produced no frames for 8 encoded frames"
        );

        // Reference luma for the last source frame, produced by openh264's
        // own RGBA→I420 converter — the same code path the encoder uses
        // internally — so the conversion error cancels and the PSNR measures
        // codec fidelity on the luma plane.
        let reference = YUVBuffer::from_rgba8_source(RgbaSliceU8::new(
            &frames[frames.len() - 1],
            (width, height),
        ));
        let ref_y = reference.y();
        let (dec_y, dec_stride) = decoded_luma.last().expect("at least one decoded frame");

        let mut squared_error = 0f64;
        let mut samples = 0f64;
        for row in 0..height {
            for x in 0..width {
                let a = f64::from(ref_y[row * width + x]);
                let b = f64::from(dec_y[row * dec_stride + x]);
                let diff = a - b;
                squared_error += diff * diff;
                samples += 1.0;
            }
        }
        let mse = squared_error / samples;
        let psnr = if mse <= f64::EPSILON {
            f64::INFINITY
        } else {
            10.0 * (255.0f64 * 255.0 / mse).log10()
        };
        assert!(
            psnr > 30.0,
            "round-trip luma PSNR {psnr:.1} dB is below the 30 dB threshold (mse={mse:.2})"
        );
    }

    /// Copies a decoded image's luma plane out as an owned, stride-padded
    /// buffer plus its row stride.
    fn luma_plane(image: &openh264::decoder::DecodedYUV) -> (Vec<u8>, usize) {
        let (_w, h) = image.dimensions();
        let (stride, _, _) = image.strides();
        let y = image.y();
        assert_eq!(y.len(), h * stride, "luma plane length must match stride");
        (y.to_vec(), stride)
    }
}
