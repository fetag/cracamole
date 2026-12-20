use crate::SessionError;
use guac_protocol::{
    BinaryFrame, BinaryWireReader, Instruction, ParseError, Parser, WireEvent, BINARY_MARKER,
};
use std::collections::VecDeque;
use tokio::io::{AsyncRead, AsyncReadExt};

/// One unit received from the peer: a text instruction, or a binary image
/// frame (only after the client announced the `binary` handshake
/// instruction; see [`ClientCaps::binary_frames`][crate::ClientCaps]).
#[derive(Debug, Clone, PartialEq)]
pub enum SessionInput {
    Instruction(Instruction),
    Binary(BinaryFrame),
}

/// Reads instructions and binary frames from an async byte stream. Buffered
/// bytes stay in the parser, so the same reader can be handed from the
/// `select` stage into the handshake and session.
///
/// Raw streams may interleave text instructions and binary frames (a binary
/// frame is [`BINARY_MARKER`] + `u32` length + payload; see
/// [`guac_protocol::binary`]). Units come out in stream order: completed
/// instructions are drained from the parser into the same queue as decoded
/// frames, so a frame that follows text on the wire is never reported
/// before it.
/// Size of one read buffer. Text instructions and binary frames share it;
/// a frame longer than this simply spans several reads.
const READ_BUF: usize = 8192;

pub struct InstructionReader<R> {
    inner: R,
    parser: Parser,
    framer: BinaryWireReader,
    pending: VecDeque<SessionInput>,
}

impl<R: AsyncRead + Unpin> InstructionReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            parser: Parser::new(),
            framer: BinaryWireReader::new(),
            pending: VecDeque::new(),
        }
    }

    /// Next unit, or `None` on clean EOF between units.
    pub async fn read(&mut self) -> Result<Option<SessionInput>, SessionError> {
        loop {
            if let Some(item) = self.pending.pop_front() {
                return Ok(Some(item));
            }
            // The chunk is a local so `route` can borrow the reader's
            // fields mutably while the chunk stays immutable.
            let mut chunk = [0u8; READ_BUF];
            let n = self.inner.read(&mut chunk).await?;
            if n == 0 {
                if self.framer.is_pending() {
                    return Err(SessionError::Protocol(ParseError::TruncatedFrame));
                }
                return if self.parser.is_mid_instruction() {
                    Err(SessionError::Protocol(ParseError::BadTerminator))
                } else {
                    Ok(None)
                };
            }
            self.route(&chunk[..n])?;
        }
    }

    /// Split a chunk into parser text and binary frames, queueing the results
    /// in stream order.
    fn route(&mut self, chunk: &[u8]) -> Result<(), SessionError> {
        if !self.framer.is_active() && !chunk.contains(&BINARY_MARKER) {
            return self.feed_text(chunk);
        }
        let mut events = Vec::new();
        self.framer
            .feed(chunk, &mut events)
            .map_err(|_| SessionError::Protocol(ParseError::BadBinaryFrame))?;
        for event in events {
            match event {
                WireEvent::Text(text) => self.feed_text(text)?,
                WireEvent::Frame(frame) => self.pending.push_back(SessionInput::Binary(frame)),
            }
        }
        Ok(())
    }

    fn feed_text(&mut self, bytes: &[u8]) -> Result<(), SessionError> {
        self.parser.feed(bytes).map_err(SessionError::Protocol)?;
        while let Some(ins) = self.parser.next_instruction() {
            self.pending.push_back(SessionInput::Instruction(ins));
        }
        Ok(())
    }
}
