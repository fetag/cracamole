//! Software video encoding for the cracamole pipeline (Phase 3 Stage 0a).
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
//! - [`VideoPipeline`] is the delivery state the protocol plugins (proto-rdp,
//!   proto-vnc) share: an encoder plus an even-dimensioned RGBA scratch,
//!   rebuilt whenever the desktop geometry changes.
//!
//! The encoder is intentionally narrow for this stage: fixed resolution
//! (resize handling belongs to Stage 2), no WebRTC session logic — the media
//! channel lives in guac-session and the web layer.

mod encoder;
mod pipeline;

pub use encoder::OpenH264Encoder;
pub use pipeline::VideoPipeline;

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

    /// The underlying openh264 encoder failed.
    #[error("H.264 encoder error: {0}")]
    Encoder(#[from] openh264::Error),
}

/// A video encoder: RGBA in, H.264 Annex-B out, keyframes on demand.
///
/// Implementations must be `Send` so a connection task can own one. The
/// resolution is fixed for the lifetime of the encoder (Stage 2 will own
/// resize/reconfigure); callers must pass buffers of exactly
/// `width * height * 4` bytes.
pub trait VideoEncoder: Send {
    /// Encode one RGBA frame (row-major, `width * height * 4` bytes) into an
    /// H.264 Annex-B bitstream.
    ///
    /// `force_keyframe` requests an IDR frame (used later for PLI/FIR and
    /// reconnects). Implementations must not panic on a wrong-length buffer;
    /// they return [`MediaError::BufferLengthMismatch`] instead.
    fn encode(&mut self, rgba: &[u8], force_keyframe: bool) -> Result<EncodedFrame, MediaError>;

    /// The encoder's fixed resolution as `(width, height)`.
    fn dimensions(&self) -> (u32, u32);
}
