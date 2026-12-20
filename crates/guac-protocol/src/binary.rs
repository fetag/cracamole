//! Binary frame channel: raw PNG/JPEG image bands sent as single units
//! instead of `img`/`blob`/`end` text instructions with base64 payloads.
//!
//! cracamole owns both ends of its protocol, so image frames may bypass the
//! text channel entirely: one binary frame carries one whole encoded band
//! (the equivalent of one `img`+`blob`…+`end` sequence), with no base64
//! expansion and no per-chunk instruction parsing on the client.
//!
//! Two framings exist:
//!
//! * **payload** — what a client sees as one WebSocket binary message: the
//!   17-byte frame header followed by the encoded image bytes.
//! * **wire** — how a frame is marked on a raw byte stream that also carries
//!   text instructions (daemon ↔ web tunnel, in-process sessions): the
//!   [`BINARY_MARKER`] byte, a little-endian `u32` payload length, then the
//!   payload. Text instructions always start with an ASCII decimal digit, so
//!   the marker byte can never be confused with one.
//!
//! Control instructions (`sync`, `size`, clipboard, …) always stay on the
//! text channel; only image pixel data takes the binary path.

/// First byte of a binary frame on a raw byte stream. Text instructions begin
/// with a decimal length digit (`0x30`..=`0x39`), never `0x00`.
pub const BINARY_MARKER: u8 = 0x00;

/// Bytes of wire framing before each payload on a raw stream: marker plus a
/// little-endian `u32` payload length.
pub const WIRE_HEADER_LEN: usize = 5;

/// Bytes of the frame header inside a payload: stream `u32`, x `i32`, y
/// `i32`, mimetype tag `u8`, data length `u32` — all little-endian.
pub const FRAME_HEADER_LEN: usize = 17;

/// Upper bound on one frame's payload (header plus data).
///
/// The server encodes dirty bands of a framebuffer capped at
/// `MAX_DIMENSION`² (4096×4096) pixels, i.e. 64 MiB of raw RGBA. PNG with
/// fast compression of incompressible content costs raw plus a rounding
/// error (per-row filter bytes and stored-block overhead are well under 1%),
/// so 68 MiB covers the largest legitimate frame with margin; anything
/// larger is rejected before it is read into memory.
pub const MAX_BINARY_FRAME_BYTES: usize = 68 * 1024 * 1024;

/// Encoded image format of a binary frame. The tag is the single byte in the
/// frame header; `image/png` and `image/jpeg` are the only formats the
/// display layer produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mime {
    Png,
    Jpeg,
}

impl Mime {
    pub const PNG_TAG: u8 = 0;
    pub const JPEG_TAG: u8 = 1;

    pub fn as_tag(self) -> u8 {
        match self {
            Mime::Png => Self::PNG_TAG,
            Mime::Jpeg => Self::JPEG_TAG,
        }
    }

    pub fn from_tag(tag: u8) -> Option<Mime> {
        match tag {
            Self::PNG_TAG => Some(Mime::Png),
            Self::JPEG_TAG => Some(Mime::Jpeg),
            _ => None,
        }
    }

    /// The Guacamole mimetype string, for logs and the text-channel `img`
    /// instruction.
    pub fn mimetype(self) -> &'static str {
        match self {
            Mime::Png => "image/png",
            Mime::Jpeg => "image/jpeg",
        }
    }
}

/// One encoded image band: the binary equivalent of an `img`+`blob`…+`end`
/// sequence. `stream` identifies the band (matching the text channel's
/// stream numbering); `x`/`y` place it on layer 0 (the display is a single
/// opaque layer).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryFrame {
    pub stream: u32,
    pub x: i32,
    pub y: i32,
    pub mime: Mime,
    pub data: Vec<u8>,
}

/// Why a payload could not be parsed as a binary frame.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BinaryFrameError {
    #[error("frame is shorter than its header")]
    ShortHeader,
    #[error("declared data length does not match the frame")]
    LengthMismatch,
    #[error("declared data length exceeds the maximum")]
    Oversized,
    #[error("unknown mimetype tag")]
    UnknownMime,
}

impl BinaryFrame {
    /// Payload size: header plus data.
    pub fn payload_len(&self) -> usize {
        FRAME_HEADER_LEN + self.data.len()
    }

    /// Append the payload (header plus data) to `out`.
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        let start = out.len();
        out.resize(start + FRAME_HEADER_LEN, 0);
        out.extend_from_slice(&self.data);
        let h = &mut out[start..start + FRAME_HEADER_LEN];
        h[0..4].copy_from_slice(&self.stream.to_le_bytes());
        h[4..8].copy_from_slice(&self.x.to_le_bytes());
        h[8..12].copy_from_slice(&self.y.to_le_bytes());
        h[12] = self.mime.as_tag();
        h[13..17].copy_from_slice(&u32::try_from(self.data.len()).expect(
            "frame data exceeds the u32 wire length; keep frames within MAX_BINARY_FRAME_BYTES",
        )
        .to_le_bytes());
    }

    /// The payload as a standalone vector (one WebSocket binary message).
    pub fn encode(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(self.payload_len());
        self.encode_into(&mut v);
        v
    }

    /// Append the raw-stream framing (marker, payload length, payload).
    ///
    /// Panics if the payload does not fit a `u32` length — frames come from
    /// the display layer's encoder and stay within [`MAX_BINARY_FRAME_BYTES`].
    pub fn encode_wire_into(&self, out: &mut Vec<u8>) {
        out.push(BINARY_MARKER);
        out.extend_from_slice(
            &u32::try_from(self.payload_len())
                .expect("frame payload exceeds the u32 wire length")
                .to_le_bytes(),
        );
        self.encode_into(out);
    }

    /// Parse a payload (header plus data). The data length is validated
    /// against [`MAX_BINARY_FRAME_BYTES`] before anything is copied.
    pub fn decode(bytes: &[u8]) -> Result<BinaryFrame, BinaryFrameError> {
        if bytes.len() < FRAME_HEADER_LEN {
            return Err(BinaryFrameError::ShortHeader);
        }
        let stream = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
        let x = i32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let y = i32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let mime = Mime::from_tag(bytes[12]).ok_or(BinaryFrameError::UnknownMime)?;
        let declared = u32::from_le_bytes(bytes[13..17].try_into().unwrap()) as usize;
        if declared > MAX_BINARY_FRAME_BYTES.saturating_sub(FRAME_HEADER_LEN) {
            return Err(BinaryFrameError::Oversized);
        }
        if bytes.len() != FRAME_HEADER_LEN + declared {
            return Err(BinaryFrameError::LengthMismatch);
        }
        Ok(BinaryFrame {
            stream,
            x,
            y,
            mime,
            data: bytes[FRAME_HEADER_LEN..].to_vec(),
        })
    }
}

/// One piece of a routed chunk: plain text to hand to the Guacamole parser,
/// or a completed frame. Events come out in stream order.
#[derive(Debug)]
pub enum WireEvent<'a> {
    Text(&'a [u8]),
    Frame(BinaryFrame),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum WireState {
    #[default]
    Idle,
    Length,
    Payload,
}

/// Splits a raw byte stream into text runs and binary frames, in order.
///
/// Feed every chunk that comes off the wire; text runs (borrowed from the
/// input) go to the Guacamole parser, frames come out decoded. A frame whose
/// declared length exceeds [`MAX_BINARY_FRAME_BYTES`] is rejected before its
/// payload is buffered, so a hostile peer cannot force an allocation.
#[derive(Debug, Default)]
pub struct BinaryWireReader {
    state: WireState,
    len_buf: [u8; 4],
    len_pos: usize,
    remaining: usize,
    payload: Vec<u8>,
}

impl BinaryWireReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// True while a frame's length or payload is still being read.
    pub fn is_active(&self) -> bool {
        self.state != WireState::Idle
    }

    /// True if the stream ended in the middle of a frame.
    pub fn is_pending(&self) -> bool {
        self.is_active()
    }

    /// Route `bytes` through the state machine, appending events in stream
    /// order. A text run is any maximal stretch of bytes that is not part of
    /// a frame; the caller feeds those to the Guacamole parser.
    ///
    /// A frame whose declared length exceeds [`MAX_BINARY_FRAME_BYTES`] is
    /// rejected as [`BinaryFrameError::Oversized`] before its payload is
    /// buffered.
    pub fn feed<'a>(
        &mut self,
        bytes: &'a [u8],
        events: &mut Vec<WireEvent<'a>>,
    ) -> Result<(), BinaryFrameError> {
        let mut i = 0;
        let mut text_start = i;
        while i < bytes.len() {
            match self.state {
                WireState::Idle => {
                    if bytes[i] == BINARY_MARKER {
                        if i > text_start {
                            events.push(WireEvent::Text(&bytes[text_start..i]));
                        }
                        self.state = WireState::Length;
                        self.len_pos = 0;
                        i += 1;
                    } else {
                        i += 1;
                    }
                }
                WireState::Length => {
                    let take = (4 - self.len_pos).min(bytes.len() - i);
                    self.len_buf[self.len_pos..self.len_pos + take]
                        .copy_from_slice(&bytes[i..i + take]);
                    self.len_pos += take;
                    i += take;
                    if self.len_pos == 4 {
                        let declared = u32::from_le_bytes(self.len_buf);
                        if declared as usize
                            > MAX_BINARY_FRAME_BYTES.saturating_sub(FRAME_HEADER_LEN)
                        {
                            self.reset();
                            return Err(BinaryFrameError::Oversized);
                        }
                        self.remaining = declared as usize;
                        self.payload.clear();
                        self.state = WireState::Payload;
                    }
                }
                WireState::Payload => {
                    let take = self.remaining.min(bytes.len() - i);
                    self.payload.extend_from_slice(&bytes[i..i + take]);
                    self.remaining -= take;
                    i += take;
                    if self.remaining == 0 {
                        let frame = BinaryFrame::decode(&self.payload)?;
                        events.push(WireEvent::Frame(frame));
                        self.reset();
                        text_start = i;
                    }
                }
            }
        }
        if self.state == WireState::Idle && text_start < bytes.len() {
            events.push(WireEvent::Text(&bytes[text_start..]));
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.state = WireState::Idle;
        self.len_pos = 0;
        self.remaining = 0;
        self.payload.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> BinaryFrame {
        BinaryFrame {
            stream: 7,
            x: -3,
            y: 4096,
            mime: Mime::Jpeg,
            data: (0..=255u8).cycle().take(1000).collect(),
        }
    }

    #[test]
    fn frame_round_trips_through_payload_and_wire() {
        let f = sample();
        let payload = f.encode();
        assert_eq!(payload.len(), f.payload_len());
        let decoded = BinaryFrame::decode(&payload).unwrap();
        assert_eq!(decoded, f);

        let mut wire = Vec::new();
        f.encode_wire_into(&mut wire);
        assert_eq!(wire[0], BINARY_MARKER);
        let len = u32::from_le_bytes(wire[1..5].try_into().unwrap()) as usize;
        assert_eq!(len, payload.len());
        assert_eq!(&wire[5..], &payload[..]);
    }

    #[test]
    fn header_layout_is_little_endian_and_tagged() {
        let f = BinaryFrame {
            stream: 1,
            x: 2,
            y: 3,
            mime: Mime::Png,
            data: vec![9; 4],
        };
        let p = f.encode();
        assert_eq!(&p[0..4], &1u32.to_le_bytes());
        assert_eq!(&p[4..8], &2i32.to_le_bytes());
        assert_eq!(&p[8..12], &3i32.to_le_bytes());
        assert_eq!(p[12], Mime::PNG_TAG);
        assert_eq!(&p[13..17], &4u32.to_le_bytes());
        assert_eq!(&p[17..], &[9; 4]);
    }

    /// Cross-language golden sample, shared byte-for-byte with
    /// `tests/e2e/binary-frame.test.js`. Neither side derives the other's
    /// expectation from `encode()`/`decode()`; both pin this exact hex
    /// literal, so any change to the wire layout breaks one side's test.
    #[test]
    fn golden_bytes_match_the_cross_language_sample() {
        let golden: [u8; 23] = [
            0x78, 0x56, 0x34, 0x12, // stream 0x12345678, little-endian
            0xFD, 0xFF, 0xFF, 0xFF, // x -3, little-endian two's complement
            0x00, 0x10, 0x00, 0x00, // y 4096, little-endian
            0x01, // mimetype tag: JPEG
            0x06, 0x00, 0x00, 0x00, // data length 6, little-endian
            0x00, 0x7F, 0x80, 0xFF, 0x01, 0xFE, // the six data bytes
        ];
        let frame = BinaryFrame {
            stream: 0x12345678,
            x: -3,
            y: 4096,
            mime: Mime::Jpeg,
            data: vec![0x00, 0x7F, 0x80, 0xFF, 0x01, 0xFE],
        };
        assert_eq!(frame.encode(), golden.to_vec());
    }

    #[test]
    fn decode_rejects_malformed_payloads() {
        assert_eq!(BinaryFrame::decode(&[]), Err(BinaryFrameError::ShortHeader));
        let f = sample();
        let mut payload = f.encode();
        payload.truncate(payload.len() - 1);
        assert_eq!(
            BinaryFrame::decode(&payload),
            Err(BinaryFrameError::LengthMismatch)
        );
        // One byte too many: the declared length no longer matches.
        let mut payload = f.encode();
        payload.push(0);
        assert_eq!(
            BinaryFrame::decode(&payload),
            Err(BinaryFrameError::LengthMismatch)
        );
        // unknown mimetype tag
        let mut payload = f.encode();
        payload[12] = 42;
        assert_eq!(
            BinaryFrame::decode(&payload),
            Err(BinaryFrameError::UnknownMime)
        );
    }

    #[test]
    fn oversized_declared_length_is_rejected_before_buffering() {
        // A frame header claiming more data than the protocol allows.
        let mut wire = vec![BINARY_MARKER];
        wire.extend_from_slice(&u32::MAX.to_le_bytes());
        let mut r = BinaryWireReader::new();
        let mut events = vec![];
        assert_eq!(r.feed(&wire, &mut events), Err(BinaryFrameError::Oversized));
        assert!(events.is_empty());
        assert!(!r.is_active());
    }

    #[test]
    fn wire_reader_splits_text_and_frames_in_order() {
        let f1 = sample();
        let f2 = BinaryFrame {
            stream: 8,
            x: 0,
            y: 0,
            mime: Mime::Png,
            data: b"\x89PNG fake".to_vec(),
        };
        let mut stream = Vec::new();
        stream.extend_from_slice(b"12.sync,1.5;");
        f1.encode_wire_into(&mut stream);
        stream.extend_from_slice(b".8.end,1.8;");
        f2.encode_wire_into(&mut stream);

        // Feed one byte at a time to exercise every split point. Text runs
        // may arrive as several events (the caller feeds them to the
        // incremental parser, which reassembles them); frames come out
        // decoded, in stream order.
        let mut r = BinaryWireReader::new();
        let mut text = vec![];
        let mut seen_frames = vec![];
        for &b in &stream {
            let one = [b];
            let mut events = vec![];
            r.feed(&one, &mut events).unwrap();
            for e in events {
                match e {
                    WireEvent::Text(t) => text.extend_from_slice(t),
                    WireEvent::Frame(f) => seen_frames.push(f),
                }
            }
        }
        assert!(!r.is_active());
        assert_eq!(text, b"12.sync,1.5;.8.end,1.8;");
        assert_eq!(seen_frames, vec![f1.clone(), f2.clone()]);

        // The same stream in a single chunk gives the same result.
        let mut r = BinaryWireReader::new();
        let mut events = vec![];
        r.feed(&stream, &mut events).unwrap();
        let mut text = vec![];
        let mut seen_frames = vec![];
        for e in events {
            match e {
                WireEvent::Text(t) => text.extend_from_slice(t),
                WireEvent::Frame(f) => seen_frames.push(f),
            }
        }
        assert_eq!(text, b"12.sync,1.5;.8.end,1.8;");
        assert_eq!(seen_frames, vec![f1, f2]);
    }

    #[test]
    fn wire_reader_reports_pending_at_eof() {
        let f = sample();
        let mut wire = Vec::new();
        f.encode_wire_into(&mut wire);
        let mut r = BinaryWireReader::new();
        let mut events = vec![];
        // Feed everything but the last payload byte.
        r.feed(&wire[..wire.len() - 1], &mut events).unwrap();
        assert!(events.is_empty());
        assert!(r.is_pending());
        r.feed(&wire[wire.len() - 1..], &mut events).unwrap();
        assert!(!r.is_pending());
        assert_eq!(events.len(), 1);
    }

    #[test]
    fn mime_tags_match_guacamole_mimetypes() {
        assert_eq!(Mime::Png.mimetype(), "image/png");
        assert_eq!(Mime::Jpeg.mimetype(), "image/jpeg");
        assert_eq!(Mime::from_tag(Mime::PNG_TAG), Some(Mime::Png));
        assert_eq!(Mime::from_tag(Mime::JPEG_TAG), Some(Mime::Jpeg));
        assert_eq!(Mime::from_tag(2), None);
    }
}
