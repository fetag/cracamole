use guac_protocol::{BinaryFrame, BinaryWireReader, Instruction, Parser, WireEvent};
use std::collections::VecDeque;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub struct HandshakeOutcome {
    /// The `args` instruction's elements: protocol version first, then argument names.
    pub args: Vec<String>,
    pub connection_id: String,
}

/// A scriptable Guacamole client for tests.
pub struct SimClient {
    reader: Box<dyn AsyncRead + Unpin + Send>,
    writer: Box<dyn AsyncWrite + Unpin + Send>,
    parser: Parser,
    framer: BinaryWireReader,
    pending: VecDeque<SessionInput>,
    /// Every binary frame received so far, in stream order (see
    /// [`SimClient::drain_frames`]).
    frames: Vec<BinaryFrame>,
    pub timeout: Duration,
    /// Every instruction received so far, in order (for assertions/golden recording).
    pub log: Vec<Instruction>,
    /// Send the `binary` handshake instruction, opting the simulated client
    /// into the binary frame channel. Set before [`SimClient::handshake`].
    pub binary: bool,
    /// Send the `webrtc` handshake instruction, opting the simulated client
    /// into the H.264 WebRTC media path (Phase 3 Stage 0c). Set before
    /// [`SimClient::handshake`].
    pub webrtc: bool,
    /// Send the `vscale` handshake instruction, opting the simulated client
    /// into VNC transport scaling. Set before [`SimClient::handshake`]. The
    /// mode/target ride a mid-session `vscale` control instruction (see
    /// [`SimClient::send`]); the capability only gates that control.
    pub vscale: bool,
    /// Send the `bwcap` handshake instruction, opting the simulated client
    /// into the VNC bandwidth-cap control (the 3 Mbps data-saving mode). Set
    /// before [`SimClient::handshake`]. The on/off state rides a mid-session
    /// `bwcap` control instruction; the capability only gates that control.
    pub bwcap: bool,
    /// Announce `image/jpeg` in the handshake, opting the simulated client
    /// into the lossy JPEG path. Set before [`SimClient::handshake`]; the
    /// default (true) matches a real client. A test whose pixel-exact
    /// promises must not meet a lossy codec sets it false — a lossless
    /// fixture (the band-level JPEG gate then stays closed for that
    /// session, exactly as for a client that never announced the format).
    pub jpeg: bool,
}

/// One unit received from the server: a text instruction or a binary frame.
/// Mirrors `guac_session`'s reader unit so tests can assert on ordered
/// interleavings without depending on the session crate.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionInput {
    Instruction(Instruction),
    Binary(BinaryFrame),
}

impl SimClient {
    pub fn new<S>(stream: S) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (r, w) = tokio::io::split(stream);
        Self {
            reader: Box::new(r),
            writer: Box::new(w),
            parser: Parser::new(),
            framer: BinaryWireReader::new(),
            pending: VecDeque::new(),
            frames: vec![],
            timeout: Duration::from_secs(5),
            log: vec![],
            binary: false,
            webrtc: false,
            vscale: false,
            bwcap: false,
            jpeg: true,
        }
    }

    pub async fn send(&mut self, ins: Instruction) -> std::io::Result<()> {
        self.writer.write_all(&ins.encode()).await?;
        self.writer.flush().await
    }

    pub async fn send_raw(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.writer.write_all(bytes).await?;
        self.writer.flush().await
    }

    /// Next instruction, `None` on EOF; panics on timeout or parse error (test failure).
    ///
    /// Binary frames are recorded (see [`SimClient::drain_frames`]) and
    /// skipped here; use [`SimClient::recv_unit`] to see them in stream
    /// order together with the instructions.
    pub async fn recv(&mut self) -> Option<Instruction> {
        loop {
            match self.recv_unit().await {
                Some(SessionInput::Instruction(i)) => {
                    self.log.push(i.clone());
                    return Some(i);
                }
                Some(SessionInput::Binary(_)) => continue,
                None => return None,
            }
        }
    }

    /// Next unit in stream order: a text instruction or a binary frame.
    /// Panics on timeout (test failure); frames are also recorded for
    /// [`SimClient::drain_frames`].
    pub async fn recv_unit(&mut self) -> Option<SessionInput> {
        let mut buf = [0u8; 4096];
        loop {
            if let Some(unit) = self.pending.pop_front() {
                if let SessionInput::Binary(frame) = &unit {
                    self.frames.push(frame.clone());
                }
                return Some(unit);
            }
            let n = tokio::time::timeout(self.timeout, self.reader.read(&mut buf))
                .await
                .expect("SimClient: timed out waiting for server")
                .unwrap_or(0);
            if n == 0 {
                return None;
            }
            self.route(&buf[..n]);
        }
    }

    /// Binary frames received so far, in stream order; the queue is drained.
    pub fn drain_frames(&mut self) -> Vec<BinaryFrame> {
        std::mem::take(&mut self.frames)
    }

    /// Split one read chunk into text runs and binary frames, queueing the
    /// results in stream order. Panics on a malformed frame (test failure).
    fn route(&mut self, bytes: &[u8]) {
        let mut events = Vec::new();
        self.framer
            .feed(bytes, &mut events)
            .expect("SimClient: server sent a malformed binary frame");
        for event in events {
            match event {
                WireEvent::Text(text) => {
                    self.parser
                        .feed(text)
                        .expect("SimClient: server sent malformed protocol");
                    while let Some(i) = self.parser.next_instruction() {
                        self.pending.push_back(SessionInput::Instruction(i));
                    }
                }
                WireEvent::Frame(frame) => self.pending.push_back(SessionInput::Binary(frame)),
            }
        }
    }

    /// Like `recv` but returns `None` instead of panicking when nothing arrives within `d`.
    pub async fn recv_within(&mut self, d: Duration) -> Option<Instruction> {
        let mut buf = [0u8; 4096];
        loop {
            if let Some(unit) = self.pending.pop_front() {
                match unit {
                    SessionInput::Instruction(i) => {
                        self.log.push(i.clone());
                        return Some(i);
                    }
                    SessionInput::Binary(f) => self.frames.push(f),
                }
            }
            match tokio::time::timeout(d, self.reader.read(&mut buf)).await {
                Ok(Ok(n)) if n > 0 => self.route(&buf[..n]),
                // EOF, read error or timeout: nothing arrived in time.
                _ => return None,
            }
        }
    }

    /// Receive until an instruction with `opcode` arrives; returns it.
    pub async fn expect(&mut self, opcode: &str) -> Instruction {
        loop {
            let i = self
                .recv()
                .await
                .unwrap_or_else(|| panic!("SimClient: EOF while waiting for {opcode}"));
            if i.opcode == opcode {
                return i;
            }
        }
    }

    /// Receive instructions until (and including) the next `sync`, reply to it, return them.
    pub async fn frame(&mut self) -> Vec<Instruction> {
        let mut v = vec![];
        loop {
            let i = self.recv().await.expect("EOF while waiting for sync");
            let is_sync = i.opcode == "sync";
            if is_sync {
                let ts = i.args[0].clone();
                self.send(Instruction::new("sync", [ts])).await.unwrap();
            }
            v.push(i);
            if is_sync {
                return v;
            }
        }
    }

    /// Full client handshake. `values` fills connect values by argument name (others empty).
    pub async fn handshake(
        &mut self,
        protocol: &str,
        values: &[(&str, &str)],
        width: u32,
        height: u32,
    ) -> HandshakeOutcome {
        self.send(Instruction::new("select", [protocol]))
            .await
            .unwrap();
        let args = self.expect("args").await.args;
        self.send(Instruction::new(
            "size",
            [width.to_string(), height.to_string(), "96".into()],
        ))
        .await
        .unwrap();
        self.send(Instruction::new("audio", Vec::<String>::new()))
            .await
            .unwrap();
        self.send(Instruction::new("video", Vec::<String>::new()))
            .await
            .unwrap();
        let mut image = vec!["image/png".to_string()];
        if self.jpeg {
            image.push("image/jpeg".to_string());
        }
        self.send(Instruction::new("image", image)).await.unwrap();
        if self.binary {
            // Opt into the binary frame channel; see ClientCaps::binary_frames.
            self.send(Instruction::new("binary", Vec::<String>::new()))
                .await
                .unwrap();
        }
        if self.webrtc {
            // Opt into the H.264 WebRTC media path; see ClientCaps::webrtc.
            self.send(Instruction::new("webrtc", Vec::<String>::new()))
                .await
                .unwrap();
        }
        if self.vscale {
            // Opt into VNC transport scaling; see ClientCaps::vscale. The
            // mode/target ride a mid-session `vscale` control instruction.
            self.send(Instruction::new("vscale", Vec::<String>::new()))
                .await
                .unwrap();
        }
        if self.bwcap {
            // Opt into the VNC bandwidth cap (3 Mbps data-saving mode); see
            // ClientCaps::bwcap. The on/off state rides a mid-session `bwcap`
            // control instruction.
            self.send(Instruction::new("bwcap", Vec::<String>::new()))
                .await
                .unwrap();
        }
        self.send(Instruction::new("timezone", ["UTC"]))
            .await
            .unwrap();
        let mut connect = vec![args[0].clone()];
        for name in &args[1..] {
            let v = values
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| *v)
                .unwrap_or("");
            connect.push(v.to_string());
        }
        self.send(Instruction::new("connect", connect))
            .await
            .unwrap();
        let ready = self.expect("ready").await;
        HandshakeOutcome {
            args,
            connection_id: ready.args[0].clone(),
        }
    }
}
