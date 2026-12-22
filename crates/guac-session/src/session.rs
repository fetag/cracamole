use crate::clipboard::Clipboards;
use crate::reader::SessionInput;
use crate::{ClientCaps, Handshake, InstructionReader, ProtocolPlugin, SessionError};
use base64::Engine;
use bytes::Bytes;
use guac_display::{Display, FlushItem};
use guac_protocol::{BinaryFrame, Instruction, Status};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct SessionConfig {
    /// Bound on queued outgoing instructions. When full, `SessionTx::send` waits (backpressure).
    pub out_queue: usize,
    /// How long plugins and writers get to stop after cancellation before being aborted.
    pub shutdown_grace: Duration,
    /// Maximum clipboard payload accepted from the client, in bytes.
    pub max_clipboard: usize,
    /// When cancelled (server shutdown) the session ends gracefully with a `disconnect`.
    pub shutdown: Option<CancellationToken>,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            out_queue: 1024,
            shutdown_grace: Duration::from_secs(5),
            max_clipboard: 256 * 1024,
            shutdown: None,
        }
    }
}

/// Input from the client, already decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    Mouse {
        x: i32,
        y: i32,
        mask: u32,
    },
    Key {
        keysym: u32,
        pressed: bool,
    },
    Resize {
        width: u32,
        height: u32,
    },
    Clipboard(String),
    /// VNC transport-scale control, sent by an opt-in client that announced
    /// the `vscale` handshake capability. `mode` is the wire token
    /// (`auto`/`1440p`/`1080p`/`native`); `target` is the client's desired
    /// output bounding box for `auto` (the mount area × device pixel ratio),
    /// `(0, 0)` for the other modes. This is *transport* quality — the
    /// resolution of the frames the client receives — not a remote-desktop
    /// resize. Only the VNC plugin acts on it; every other plugin ignores it
    /// and a client that never announced the capability never sends it.
    Scale {
        mode: String,
        target: (u32, u32),
    },
    /// The geometry the client confirms it is currently displaying (a `vsgeom`
    /// control from an opt-in VNC client). The VNC plugin uses it to map
    /// pointer coordinates with the frame the client actually shows, so a
    /// pointer during a transport-scale geometry crossing lands on the old
    /// frame until the client confirms the new one — closing the race where
    /// the server would otherwise map with a geometry the client has not drawn
    /// yet. Other plugins ignore it.
    Geometry {
        width: u32,
        height: u32,
    },
    /// VNC bandwidth-cap control (`bwcap on|off`) from an opt-in client that
    /// announced the `bwcap` handshake capability. `enabled` selects the
    /// 3 Mbps data-saving mode: while enabled the VNC plugin rate-limits the
    /// raw image payload it streams to the client (bounded burst, tiled
    /// large frames); while disabled the session streams unshaped. Resolution
    /// (the `vscale` control) is an independent axis. Only the VNC plugin acts
    /// on it; every other plugin ignores it and a client that never announced
    /// the capability never sends it.
    Bandwidth {
        enabled: bool,
    },
}

struct SyncState {
    start: Instant,
    sent: AtomicU64,
    acked: watch::Sender<u64>,
}

/// One unit on the server→client output path. Text instructions keep the
/// existing wire encoding; binary frames are marked on the raw stream by
/// [`guac_protocol::binary`] framing (marker + length + payload) and reach
/// the browser as a single WebSocket binary message via the web bridge.
#[derive(Debug)]
pub enum SessionOut {
    Text(Instruction),
    Binary(BinaryFrame),
}

/// Cloneable handle for sending to the client.
#[derive(Clone)]
pub struct SessionTx {
    out: mpsc::Sender<SessionOut>,
    sync: Arc<SyncState>,
    cancel: CancellationToken,
    caps: Arc<ClientCaps>,
    /// Phase 3 Stage 0c: the daemon→front-end H.264 media channel (one Annex-B
    /// access unit per `Bytes`). `None` when the session has no media path
    /// (standalone guacd over TCP, or a front end that did not negotiate the
    /// `webrtc` capability); plugins gate on [`SessionTx::has_media`].
    media: Option<mpsc::Sender<Bytes>>,
}

impl SessionTx {
    pub fn caps(&self) -> &ClientCaps {
        &self.caps
    }

    /// Whether this session has an H.264 media channel to send to.
    pub fn has_media(&self) -> bool {
        self.media.is_some()
    }

    /// Deliver one encoded H.264 access unit (Annex-B) over the media channel.
    ///
    /// When the session has no media channel this is a deliberate no-op that
    /// still reports `Ok`: a missing channel is a routing fact (standalone
    /// guacd, or a client that did not negotiate `webrtc`), not a session
    /// error, and plugins are expected to gate on [`SessionTx::has_media`]
    /// before encoding anyway. A real send failure (channel closed because
    /// the front end went away) reports [`SessionError::Closed`] like every
    /// other output path.
    pub async fn send_media(&self, h264: Bytes) -> Result<(), SessionError> {
        match &self.media {
            Some(sender) => sender.send(h264).await.map_err(|_| SessionError::Closed),
            None => Ok(()),
        }
    }

    /// Queue an instruction. Waits while the output queue is full.
    pub async fn send(&self, ins: Instruction) -> Result<(), SessionError> {
        self.out
            .send(SessionOut::Text(ins))
            .await
            .map_err(|_| SessionError::Closed)
    }

    /// Queue one binary image frame. Only meaningful once the client
    /// announced the `binary` handshake instruction
    /// ([`ClientCaps::binary_frames`]); the writer frames it for the raw
    /// stream regardless, so an accidental frame to a text client would be
    /// silently dropped by its parser — plugins must gate on the capability.
    pub async fn send_frame(&self, frame: BinaryFrame) -> Result<(), SessionError> {
        self.out
            .send(SessionOut::Binary(frame))
            .await
            .map_err(|_| SessionError::Closed)
    }

    /// Send everything dirty on `display` to the client and clear dirty
    /// state. Clients that announced the binary channel ([`ClientCaps`])
    /// receive raw PNG/JPEG bands as binary frames; every other client gets
    /// the classic `size`/`img`/`blob`/`end` text instructions. Returns
    /// whether anything was emitted.
    ///
    /// Control instructions (`sync`, `size` on resize, safe intra-framebuffer
    /// `copy` moves, …) never take the binary path even for binary clients:
    /// a resize is still one text `size` instruction, a copy is still one
    /// text `copy` instruction, bands are frames.
    pub async fn flush_display(&self, display: &mut Display) -> Result<bool, SessionError> {
        if self.caps.binary_frames {
            self.send_flush_items(display.flush_binary()).await
        } else {
            let out = display.flush();
            let sent = !out.is_empty();
            for ins in out {
                self.send(ins).await?;
            }
            Ok(sent)
        }
    }

    /// Send one [`flush_display`][Self::flush_display] item list to the
    /// client: the binary channel's mapping of `size`/`copy` control items to
    /// text instructions and encoded bands to binary frames. Shared by the
    /// plain flush and by a plugin's budgeted flush loop (proto-vnc's 3 Mbps
    /// mode), so both channels' wire output is byte-identical. Returns
    /// whether anything was emitted.
    pub async fn send_flush_items(
        &self,
        items: Vec<guac_display::FlushItem>,
    ) -> Result<bool, SessionError> {
        let mut sent = false;
        for item in items {
            match item {
                FlushItem::Size(w, h) => {
                    self.send(Instruction::new(
                        "size",
                        ["0".to_string(), w.to_string(), h.to_string()],
                    ))
                    .await?;
                    sent = true;
                }
                FlushItem::Copy {
                    src_x,
                    src_y,
                    w,
                    h,
                    dst_x,
                    dst_y,
                } => {
                    // copy srcL srcX srcY srcW srcH mask dstL dstX dstY;
                    // single layer, OVER composite (opaque framebuffer).
                    self.send(Instruction::new(
                        "copy",
                        [
                            "0".to_string(),
                            src_x.to_string(),
                            src_y.to_string(),
                            w.to_string(),
                            h.to_string(),
                            guac_display::COMP_OVER.to_string(),
                            "0".to_string(),
                            dst_x.to_string(),
                            dst_y.to_string(),
                        ],
                    ))
                    .await?;
                    sent = true;
                }
                FlushItem::Frame(frame) => {
                    self.send_frame(frame).await?;
                    sent = true;
                }
            }
        }
        Ok(sent)
    }

    /// Emit a `sync` frame boundary and remember it for lag accounting.
    pub async fn sync(&self) -> Result<(), SessionError> {
        let ts = self.sync.start.elapsed().as_millis().to_string();
        self.sync.sent.fetch_add(1, Ordering::SeqCst);
        self.send(Instruction::new("sync", [ts])).await
    }

    /// Wait until at most `max_unacked` of the sent `sync` frames are still unanswered by the client.
    ///
    /// Returns whether the wait was actually needed: `true` when the limit was
    /// already exceeded on entry (the client is falling behind), `false` when
    /// the condition held immediately. [`FramePacer`][crate::FramePacer] uses
    /// this as its congestion signal.
    pub async fn wait_lag(&self, max_unacked: u64) -> Result<bool, SessionError> {
        let sent = self.sync.sent.load(Ordering::SeqCst);
        let mut rx = self.sync.acked.subscribe();
        let mut waited = false;
        loop {
            let acked = *rx.borrow_and_update();
            if sent.saturating_sub(acked) <= max_unacked {
                return Ok(waited);
            }
            waited = true;
            tokio::select! {
                r = rx.changed() => if r.is_err() { return Err(SessionError::Closed) },
                _ = self.cancel.cancelled() => return Err(SessionError::Closed),
            }
        }
    }

    /// Whether at least `limit` of the sent `sync` frames are still unanswered
    /// by the client: a non-blocking snapshot of [`Self::wait_lag`]'s condition,
    /// one step stricter (the tail sync gate — a client at the inflight limit is
    /// not keeping up, so an extra out-of-cadence sync must not leak past the
    /// bounded ACK backpressure).
    pub fn unacked_at_least(&self, limit: u64) -> bool {
        let sent = self.sync.sent.load(Ordering::SeqCst);
        let acked = *self.sync.acked.borrow();
        sent.saturating_sub(acked) >= limit
    }

    pub async fn cancelled(&self) {
        self.cancel.cancelled().await
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

/// What a plugin receives: a send handle plus the stream of client input.
pub struct SessionCtx {
    pub tx: SessionTx,
    pub events: mpsc::Receiver<InputEvent>,
}

fn ack(stream: &str, status: Status) -> Instruction {
    Instruction::new(
        "ack",
        [
            stream.to_string(),
            "OK".to_string(),
            status.code().to_string(),
        ],
    )
}

async fn read_loop<R: AsyncRead + Unpin>(
    mut reader: InstructionReader<R>,
    events: mpsc::Sender<InputEvent>,
    out: mpsc::Sender<SessionOut>,
    sync: Arc<SyncState>,
    max_clipboard: usize,
) -> Result<(), SessionError> {
    let mut clipboards = Clipboards::new(max_clipboard);
    let b64 = base64::engine::general_purpose::STANDARD;
    loop {
        let next = match clipboards.deadline() {
            Some(deadline) => tokio::time::timeout_at(deadline, reader.read())
                .await
                .map_err(|_| {
                    SessionError::plugin(Status::ClientTimeout, "Clipboard stream expired.")
                })??,
            None => reader.read().await?,
        };
        let Some(input) = next else {
            return Ok(());
        };
        let ins = match input {
            SessionInput::Instruction(ins) => ins,
            // The client→server direction has no binary frames (clipboard
            // stays base64 text); a frame here is a protocol curiosity, not
            // an error worth tearing the session down over.
            SessionInput::Binary(frame) => {
                tracing::debug!(stream = frame.stream, "ignoring binary frame from client");
                continue;
            }
        };
        let int = |i: usize| ins.args.get(i).and_then(|s| s.parse::<i64>().ok());
        let ev = match ins.opcode.as_str() {
            "disconnect" => {
                return Ok(());
            }
            "sync" => {
                sync.acked.send_modify(|a| *a += 1);
                None
            }
            "mouse" => match (int(0), int(1), int(2)) {
                (Some(x), Some(y), Some(m)) => Some(InputEvent::Mouse {
                    x: x as i32,
                    y: y as i32,
                    mask: m as u32,
                }),
                _ => None, // malformed: ignored, not fatal
            },
            "key" => match (int(0), int(1)) {
                (Some(k), Some(p)) if k >= 0 => Some(InputEvent::Key {
                    keysym: k as u32,
                    pressed: p != 0,
                }),
                _ => None,
            },
            "size" => match (int(0), int(1)) {
                (Some(w), Some(h)) if w > 0 && h > 0 => Some(InputEvent::Resize {
                    width: w as u32,
                    height: h as u32,
                }),
                _ => None,
            },
            // VNC transport-scale control: `vscale <mode> [width height]`.
            // The mode token is passed through for the VNC plugin to parse;
            // the target bounding box is only meaningful for `auto`. A
            // malformed instruction is ignored, not fatal (like `mouse`).
            "vscale" => {
                let mode = ins.args.first().cloned().unwrap_or_default();
                let target = (
                    ins.args.get(1).and_then(|s| s.parse().ok()).unwrap_or(0),
                    ins.args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0),
                );
                Some(InputEvent::Scale { mode, target })
            }
            // The geometry the client confirms it is displaying:
            // `vsgeom <width> <height>`. Passed through for the VNC plugin's
            // pointer mapping; a malformed instruction is ignored, not fatal.
            "vsgeom" => match (int(0), int(1)) {
                (Some(w), Some(h)) if w > 0 && h > 0 => Some(InputEvent::Geometry {
                    width: w as u32,
                    height: h as u32,
                }),
                _ => None,
            },
            // VNC bandwidth-cap control: `bwcap on` / `bwcap off`. Passed
            // through for the VNC plugin's 3 Mbps data-saving mode; anything
            // else is ignored, not fatal (like `mouse`). The capability gate
            // lives in the plugin, as for `vscale`.
            "bwcap" => match ins.args.first().map(String::as_str) {
                Some("on") => Some(InputEvent::Bandwidth { enabled: true }),
                Some("off") => Some(InputEvent::Bandwidth { enabled: false }),
                _ => None,
            },
            "clipboard" => {
                if let Some(id) = ins.args.first() {
                    clipboards.open(id, ins.args.get(1).map(String::as_str))?;
                    let _ = out.send(SessionOut::Text(ack(id, Status::Success))).await;
                }
                None
            }
            "blob" => {
                if let (Some(id), Some(data)) = (ins.args.first(), ins.args.get(1)) {
                    let bytes = b64.decode(data).map_err(|_| {
                        SessionError::plugin(Status::ClientBadRequest, "Invalid clipboard base64.")
                    })?;
                    clipboards.append(id, &bytes)?;
                    let _ = out.send(SessionOut::Text(ack(id, Status::Success))).await;
                }
                None
            }
            "end" => match ins.args.first() {
                Some(id) => {
                    let text = clipboards.finish(id)?;
                    let _ = out.send(SessionOut::Text(ack(id, Status::Success))).await;
                    Some(InputEvent::Clipboard(text))
                }
                None => None,
            },
            "nop" | "ack" => None,
            other => {
                tracing::debug!(opcode = other, "ignoring unsupported input instruction");
                None
            }
        };
        if let Some(ev) = ev {
            if events.send(ev).await.is_err() {
                // Plugin no longer listens to events; keep draining input for sync/disconnect.
                continue;
            }
        }
    }
}

fn client_message(e: &SessionError) -> String {
    match e {
        // C `guac_client_abort` tells the client only "Aborted. See logs."; details stay in the server log.
        SessionError::Plugin { .. } => "Aborted. See logs.".into(),
        SessionError::Timeout => "User is not responding.".into(),
        SessionError::Protocol(_) | SessionError::Handshake(_) => "Protocol violation.".into(),
        SessionError::Io(_) | SessionError::Closed => "Internal error.".into(),
    }
}

/// Drive one connection after a successful handshake until either side ends it.
///
/// `media` is the optional daemon→front-end H.264 channel (Phase 3 Stage 0c):
/// when present it is stored on [`SessionTx`] for plugins to deliver encoded
/// access units via [`SessionTx::send_media`]; `None` keeps the classic
/// display-only path.
///
/// Guarantees:
/// * a plugin panic is contained and reported as an `error` to this client only;
/// * client disconnect cancels the plugin, which is aborted after `shutdown_grace`;
/// * clean end sends `disconnect`; failure sends `error` then `disconnect`.
pub async fn run_session<R, W>(
    reader: InstructionReader<R>,
    mut writer: W,
    hs: Handshake,
    plugin: Arc<dyn ProtocolPlugin>,
    cfg: SessionConfig,
    media: Option<mpsc::Sender<Bytes>>,
) -> Result<(), SessionError>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let cancel = CancellationToken::new();
    let (out_tx, mut out_rx) = mpsc::channel::<SessionOut>(cfg.out_queue.max(1));
    let (ev_tx, ev_rx) = mpsc::channel::<InputEvent>(256);
    let (ack_tx, _) = watch::channel(0u64);
    let sync = Arc::new(SyncState {
        start: Instant::now(),
        sent: AtomicU64::new(0),
        acked: ack_tx,
    });

    let tx = SessionTx {
        out: out_tx.clone(),
        sync: sync.clone(),
        cancel: cancel.clone(),
        caps: Arc::new(hs.caps),
        media,
    };
    let ctx = SessionCtx { tx, events: ev_rx };

    let mut writer_h = tokio::spawn(async move {
        let mut buf = Vec::new();
        'outer: while let Some(out) = out_rx.recv().await {
            match out {
                SessionOut::Text(ins) => {
                    buf.clear();
                    ins.encode_into(&mut buf);
                    while buf.len() < 64 * 1024 {
                        match out_rx.try_recv() {
                            Ok(SessionOut::Text(more)) => more.encode_into(&mut buf),
                            Ok(SessionOut::Binary(frame)) => {
                                // Flush the pending text first, then the
                                // frame: the frame carries its own wire
                                // framing (marker + length), so the receiver
                                // can never confuse the two.
                                writer.write_all(&buf).await?;
                                writer.flush().await?;
                                buf.clear();
                                frame.encode_wire_into(&mut buf);
                                writer.write_all(&buf).await?;
                                writer.flush().await?;
                                buf.clear();
                                continue 'outer;
                            }
                            Err(_) => break,
                        }
                    }
                    writer.write_all(&buf).await?;
                    writer.flush().await?;
                }
                SessionOut::Binary(frame) => {
                    buf.clear();
                    frame.encode_wire_into(&mut buf);
                    writer.write_all(&buf).await?;
                    writer.flush().await?;
                }
            }
        }
        Ok::<(), std::io::Error>(())
    });

    let mut reader_h = tokio::spawn(read_loop(
        reader,
        ev_tx,
        out_tx.clone(),
        sync,
        cfg.max_clipboard,
    ));
    let mut plugin_h = tokio::spawn(plugin.run(ctx, hs.params));

    let report = |e: &SessionError| {
        tracing::warn!(status = e.status().code(), "session aborted: {e}");
        SessionOut::Text(Instruction::new(
            "error",
            [client_message(e), e.status().code().to_string()],
        ))
    };
    let disconnect = || SessionOut::Text(Instruction::new("disconnect", Vec::<String>::new()));

    let result: Result<(), SessionError>;
    tokio::select! {
        r = &mut plugin_h => {
            let first = match r {
                Ok(r) => r,
                Err(j) if j.is_panic() => {
                    tracing::error!("protocol plugin panicked");
                    Err(SessionError::plugin(Status::ServerError, "Internal error."))
                }
                Err(_) => Err(SessionError::Closed),
            };
            // The plugin may only have ended because the reader failed first (its event
            // channel closed); in that case the reader's error is the real cause.
            result = if first.is_ok() && reader_h.is_finished() {
                match (&mut reader_h).await {
                    Ok(Err(e)) => Err(e),
                    _ => first,
                }
            } else {
                first
            };
            if let Err(e) = &result {
                let _ = out_tx.send(report(e)).await;
            }
            let _ = out_tx.send(disconnect()).await;
        }
        _ = async {
            match &cfg.shutdown {
                Some(t) => t.cancelled().await,
                None => std::future::pending().await,
            }
        } => {
            cancel.cancel();
            if tokio::time::timeout(cfg.shutdown_grace, &mut plugin_h).await.is_err() {
                plugin_h.abort();
            }
            let _ = out_tx.send(disconnect()).await;
            result = Ok(());
        }
        r = &mut reader_h => {
            result = match r {
                Ok(r) => r,
                Err(_) => Err(SessionError::Closed),
            };
            cancel.cancel();
            if tokio::time::timeout(cfg.shutdown_grace, &mut plugin_h).await.is_err() {
                plugin_h.abort();
            }
            if let Err(e) = &result {
                if matches!(e, SessionError::Protocol(_) | SessionError::Timeout | SessionError::Plugin { .. }) {
                    let _ = out_tx.send(report(e)).await;
                }
            }
            let _ = out_tx.send(disconnect()).await;
        }
    }

    cancel.cancel();
    reader_h.abort();
    drop(out_tx);
    if tokio::time::timeout(cfg.shutdown_grace, &mut writer_h)
        .await
        .is_err()
    {
        writer_h.abort();
    }
    result
}
