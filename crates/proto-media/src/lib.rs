//! H.264 video encoding for the cracamole pipeline.
//!
//! This crate isolates the H.264 encoding concern so later stages can swap
//! implementations without touching the protocols:
//!
//! - [`VideoEncoder`] is the common trait a software encoder (currently
//!   [`OpenH264Encoder`]) and a future hardware encoder (Stage 1, D-09) share.
//! - Input is always RGBA (row-major, `width * height * 4` bytes), which is
//!   what the protocol plugins' decoded desktops are; output is always an
//!   H.264 Annex-B bitstream, which is what browsers and WebRTC expect.
//! - [`EncodedFrame::keyframe`] marks IDR frames so transports can request
//!   recovery (PLI/FIR) and reconnecting peers can resynchronize.
//! - [`VideoPipeline`] selects an encoder for a fixed geometry and borrows
//!   full-size frames directly; it uses scratch space only for padding.
//!
//! WebRTC session logic lives in guac-session and the web layer.

use std::future::Future;
use std::pin::Pin;

mod encoder;
mod pipeline;

#[cfg(target_os = "linux")]
mod hw;

#[cfg(target_os = "linux")]
pub use hw::preferred_video_encoder;

pub use encoder::OpenH264Encoder;
pub use pipeline::VideoPipeline;

/// Hardware (VA-API) encoder selection for the production RDP/VNC media
/// paths. Linux-only: elsewhere the factory always returns `None` and the
/// pipeline uses the built-in software encoder, so no platform claims
/// hardware support it does not have.
#[cfg(not(target_os = "linux"))]
pub fn preferred_video_encoder(_width: u32, _height: u32) -> Option<Box<dyn VideoEncoder>> {
    None
}

/// The H.264 specification's MaxFS: the largest frame any level accepts,
/// counted in 16x16 macroblocks. UHD 4K (3840x2160 = 32400 macroblocks)
/// fits; 5K (5120x2880 = 57600) does not — no conforming decoder is required
/// to accept it at any level. This is the deliverability bound for the
/// WebRTC media path; it is distinct from the hardware factory's level 3.1
/// envelope gate (3600 macroblocks, which only decides VA-API worker
/// eligibility — oversized geometries encode in software there).
pub const H264_MAX_MACROBLOCKS: u64 = 32_768;

/// Whether a geometry can be carried by an H.264 stream within the
/// specification's frame-size limit. A pure query: protocol sessions use it
/// to pin their delivery path (proto-vnc keeps 5K-class desktops on the
/// classic display path); it changes no encoder behaviour and no RDP
/// semantics. Degenerate (zero) geometry is not encodable.
pub fn geometry_within_h264_maxfs(width: u32, height: u32) -> bool {
    if width == 0 || height == 0 {
        return false;
    }
    let macroblocks = u64::from(width).div_ceil(16) * u64::from(height).div_ceil(16);
    macroblocks <= H264_MAX_MACROBLOCKS
}

/// One encoded H.264 frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFrame {
    /// H.264 Annex-B bitstream (start-code delimited NAL units).
    pub data: Vec<u8>,
    /// Whether this is an IDR (key) frame.
    pub keyframe: bool,
}

/// Errors produced by the video encoder.
#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    /// The requested encoder geometry cannot be encoded.
    ///
    /// I420 chroma subsampling requires both dimensions to be positive even
    /// numbers; the openh264 buffer types enforce this. Odd RDP resolutions
    /// must be padded or cropped by the caller until Stage 2 owns resizing.
    #[error("invalid encoder dimensions {0}x{1}: width and height must be positive even numbers")]
    InvalidDimensions(u32, u32),

    /// The supplied RGBA buffer does not match the encoder's geometry.
    #[error("frame buffer is {got} bytes, expected {expected} (width * height * 4)")]
    BufferLengthMismatch { got: usize, expected: usize },

    /// The frame dimensions do not fit in the pipeline's encoder geometry.
    #[error("frame dimensions {0}x{1} are empty or exceed the encoder geometry")]
    InvalidFrameDimensions(usize, usize),

    /// The underlying OpenH264 encoder failed.
    #[error("H.264 encoder error: {0}")]
    Encoder(#[from] openh264::Error),

    /// An encoder is unavailable or did not produce the required output.
    #[error("H.264 backend error: {0}")]
    Backend(&'static str),
}

fn rgba_len(width: usize, height: usize) -> Option<usize> {
    width
        .checked_mul(height)?
        .checked_mul(4)
        .filter(|&len| len <= isize::MAX as usize)
}

/// A video encoder: RGBA in, H.264 Annex-B out, keyframes on demand.
///
/// Implementations must be `Send` so a connection task can own one. The
/// resolution is fixed for the lifetime of the encoder (Stage 2 will own
/// resize/reconfigure); callers must pass buffers of exactly
/// `width * height * 4` bytes.
pub trait VideoEncoder: Send {
    /// Encode one RGBA frame (row-major, `width * height * 4` bytes) into
    /// an H.264 Annex-B bitstream.
    ///
    /// `force_keyframe` requests an IDR frame (used later for PLI/FIR and
    /// reconnects). Implementations must not panic on a wrong-length
    /// buffer; they return [`MediaError::BufferLengthMismatch`] instead.
    ///
    /// The manual `Pin<Box<dyn Future>>` desugaring keeps the trait
    /// object-safe: the pipeline holds `Box<dyn VideoEncoder>` and awaits
    /// each frame. The software encoder wraps its synchronous encode in a
    /// ready future; the hardware encoder (Linux) dispatches the frame to
    /// an isolated worker thread and awaits the response under a bounded
    /// timeout, so a hung driver call can never block a session task.
    fn encode_async<'a>(
        &'a mut self,
        rgba: &'a [u8],
        force_keyframe: bool,
    ) -> Pin<Box<dyn Future<Output = Result<EncodedFrame, MediaError>> + Send + 'a>>;

    /// The encoder's fixed resolution as `(width, height)`.
    fn dimensions(&self) -> (u32, u32);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maxfs_envelope_boundaries() {
        // UHD 4K stays inside the envelope (240 x 135 = 32400 macroblocks).
        assert!(geometry_within_h264_maxfs(3840, 2160));
        // DCI 4K width does not (256 x 135 = 34560).
        assert!(!geometry_within_h264_maxfs(4096, 2160));
        // 5K landscape and rotation do not (320 x 180 = 57600).
        assert!(!geometry_within_h264_maxfs(5120, 2880));
        assert!(!geometry_within_h264_maxfs(2880, 5120));
        // The oversized non-5K desktop seen in the field (320 x 300 = 96000).
        assert!(!geometry_within_h264_maxfs(5120, 4792));
        // Exact boundary: 256 x 128 = 32768 macroblocks.
        assert!(geometry_within_h264_maxfs(4096, 2048));
        // One macroblock row more breaks the boundary.
        assert!(!geometry_within_h264_maxfs(4096, 2049));
        // Degenerate geometry is not encodable.
        assert!(!geometry_within_h264_maxfs(0, 64));
        assert!(!geometry_within_h264_maxfs(64, 0));
        // Huge geometry: the macroblock product still fits u64
        // (268435456^2 ~ 7.2e16), and it is far over the envelope.
        assert!(!geometry_within_h264_maxfs(u32::MAX, u32::MAX));
        // A tiny desktop is inside the envelope.
        assert!(geometry_within_h264_maxfs(32, 24));
    }
}
