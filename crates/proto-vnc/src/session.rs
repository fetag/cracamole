//! Active VNC session: server framebuffer updates -> Guacamole display, client input -> RFB input.
//!
//! The update loop is pull-based: the next `FramebufferUpdateRequest` is sent only after the
//! previous update has been painted and flushed, which throttles a fast server to what the client
//! can display. A `sync` boundary rides on `SYNC_INTERVAL` rather than every frame, so ordinary
//! frames stay in flight and do not pay an ack round trip; the lag valve (`wait_lag`) is checked
//! on that same cadence.
//!
//! Phase 3 (D-15): when the client negotiated the `webrtc` capability AND the session carries a
//! media channel, the decoded framebuffer goes out as H.264 over that channel instead of Guacamole
//! image instructions — the same delivery state (proto_media::VideoPipeline) and gate as proto-rdp.
//! The pull-based throttling is unchanged: the next update request is only sent after the frame
//! was delivered, so a fast VNC server still cannot outrun the receiver.

use crate::decode::{Decoder, Message};
use crate::handshake::{handshake, ServerInit};
use crate::messages;
use crate::screen::Screen;
use crate::settings::VncSettings;
use base64::Engine as _;
use bytes::Bytes;
use guac_protocol::Instruction;
use guac_session::{
    connect_tcp, FramePacer, InputEvent, SessionCtx, SessionError, SessionTx, Status, LAG_GIVE_UP,
    SYNC_INFLIGHT_LIMIT, SYNC_INTERVAL,
};
use proto_media::VideoPipeline;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::time::Instant;

/// Idle heartbeat: keep the tunnel alive (and prove liveness to the client)
/// even while the desktop is static.
const HEARTBEAT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);

fn pack(size: (u32, u32)) -> u64 {
    (u64::from(size.0) << 32) | u64::from(size.1)
}
fn unpack(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

fn video_error(e: impl std::fmt::Display) -> SessionError {
    SessionError::plugin(Status::UpstreamError, format!("VNC session error: {e}"))
}

pub async fn run_vnc(mut ctx: SessionCtx, settings: VncSettings) -> Result<(), SessionError> {
    let connecting = async {
        let mut stream =
            connect_tcp(&settings.hostname, settings.port, settings.timeout_secs).await?;
        tracing::info!("VNC TCP connection successful.");
        let init = handshake(&mut stream, &settings, crate::auth::random_bytes).await?;
        Ok::<_, SessionError>((stream, init))
    };
    let (stream, init) = tokio::select! {
        _ = ctx.tx.cancelled() => return Ok(()),
        result = tokio::time::timeout(Duration::from_secs(settings.timeout_secs), connecting) =>
            result.map_err(|_| SessionError::plugin(Status::UpstreamTimeout, "VNC handshake timed out."))??,
    };
    let (rd, wr) = stream.into_split();
    run_established(&mut ctx, &settings, init, rd, wr).await
}

/// Everything after the handshake; generic over the transport so tests can use in-memory pipes.
pub async fn run_established<R, W>(
    ctx: &mut SessionCtx,
    settings: &VncSettings,
    init: ServerInit,
    rd: R,
    mut wr: W,
) -> Result<(), SessionError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    tracing::info!("VNC session established ({}x{}).", init.width, init.height);
    let mut screen = Screen::new(init.width, init.height)?;
    // Only take the lossy JPEG path when the client announced image/jpeg in
    // its handshake; everything else stays lossless PNG.
    screen.set_jpeg_enabled(ctx.tx.caps().supports_jpeg());
    let size = Arc::new(AtomicU64::new(pack(screen.size())));

    let mut hello = messages::set_pixel_format(&settings.format);
    hello.extend(messages::set_encodings());
    hello.extend(messages::update_request(false, init.width, init.height));
    write(&mut wr, &hello).await?;

    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(16);
    let server = server_loop(
        rd,
        Decoder::new(settings.format),
        screen,
        ctx.tx.clone(),
        out_tx,
        size.clone(),
        settings.clone(),
    );
    tokio::pin!(server);
    let mut heartbeat = tokio::time::interval_at(Instant::now() + HEARTBEAT, HEARTBEAT);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            _ = ctx.tx.cancelled() => return Ok(()),
            result = &mut server => return result,
            Some(message) = out_rx.recv() => write(&mut wr, &message).await?,
            event = ctx.events.recv() => {
                let Some(event) = event else { return Ok(()) };
                let message = match event {
                    InputEvent::Key { keysym, pressed } if !settings.read_only => {
                        messages::key_event(keysym, pressed)
                    }
                    InputEvent::Mouse { x, y, mask } if !settings.read_only => {
                        messages::pointer_event(mask, x, y, unpack(size.load(Ordering::Relaxed)))
                    }
                    InputEvent::Clipboard(text)
                        if !settings.read_only && !settings.disable_paste =>
                    {
                        messages::cut_text(&text, settings.clipboard)
                    }
                    // The desktop keeps the server's size; the browser scales the display.
                    _ => continue,
                };
                write(&mut wr, &message).await?;
            }
            _ = heartbeat.tick() => ctx.tx.sync().await?,
        }
    }
}

async fn write<W: AsyncWrite + Unpin>(wr: &mut W, bytes: &[u8]) -> Result<(), SessionError> {
    let fail = |e: std::io::Error| {
        SessionError::plugin(
            Status::UpstreamUnavailable,
            format!("VNC write failed: {e}"),
        )
    };
    tokio::time::timeout(WRITE_TIMEOUT, async {
        wr.write_all(bytes).await?;
        wr.flush().await
    })
    .await
    .map_err(|_| SessionError::plugin(Status::UpstreamTimeout, "VNC write timed out."))?
    .map_err(fail)
}

/// Reads server messages until the connection ends; never returns `Ok`.
async fn server_loop<R: AsyncRead + Unpin>(
    mut rd: R,
    mut decoder: Decoder,
    mut screen: Screen,
    tx: SessionTx,
    out: mpsc::Sender<Vec<u8>>,
    size: Arc<AtomicU64>,
    settings: VncSettings,
) -> Result<(), SessionError> {
    // Phase 3 (D-15): the client negotiated the `webrtc` capability AND the
    // session carries a media channel — only then does the decoded framebuffer
    // go out as H.264. Without a channel (standalone guacd, or a web tunnel
    // that has not wired the RtcSession yet) the classic display path stays in
    // charge, so a `?webrtc=1` client never ends up with a black screen (same
    // gate as proto-rdp).
    let webrtc_video = tx.caps().webrtc && tx.has_media();
    // H.264 delivery state (webrtc_video only); rebuilt on geometry changes.
    let mut video: Option<VideoPipeline> = None;
    let mut last_flush: Option<Instant> = None;
    let mut last_sync: Option<Instant> = None;
    let mut pacer = FramePacer::new();
    loop {
        match decoder.read_message(&mut rd, &mut screen).await? {
            Message::Update { resized } => {
                if webrtc_video {
                    if resized {
                        // Geometry changed: the H.264 pipeline is rebuilt
                        // from the new desktop size on the next frame.
                        video = None;
                    }
                    let (w, h) = screen.size();
                    if video.is_none() {
                        video = Some(VideoPipeline::new(w, h).map_err(|e| {
                            video_error(format!("H.264 encoder setup failed: {e}"))
                        })?);
                    }
                    // The framebuffer is the full desktop (w*h*4 RGBA bytes);
                    // VideoPipeline pads an odd geometry with black.
                    let frame = video
                        .as_mut()
                        .expect("pipeline initialized above")
                        .encode_frame(screen.display.framebuffer(), w as usize, h as usize)
                        .map_err(|e| video_error(format!("H.264 encoding failed: {e}")))?;
                    // A closed media channel (front end gone) ends the session
                    // as SessionError::Closed. Pull throttling stays intact:
                    // the update request below is only sent after the frame
                    // was delivered, so the server never outruns the receiver.
                    tx.send_media(Bytes::from(frame.data)).await?;
                } else {
                    if let Some(t) = last_flush {
                        tokio::time::sleep_until(t + pacer.interval()).await;
                    }
                    if tx.flush_display(&mut screen.display).await? {
                        last_flush = Some(Instant::now());
                        // Sync on a cadence instead of every frame: the frames in
                        // between stay in flight, so only the sync pays the ack round
                        // trip. The lag valve rides the same cadence.
                        if last_sync.is_none_or(|t| t.elapsed() >= SYNC_INTERVAL) {
                            tx.sync().await?;
                            last_sync = Some(Instant::now());
                            // The lag valve's outcome is the pacer's congestion
                            // signal: waiting means the client is falling behind,
                            // so the flush spacing grows; clear checks shrink it
                            // back. If the session is already tearing down
                            // (client gone), wait_lag errors — treat that as
                            // congested; the outer loop's cancelled branch ends
                            // the session on the next iteration either way.
                            let waited = tokio::select! {
                                r = tx.wait_lag(SYNC_INFLIGHT_LIMIT) => r.unwrap_or(true),
                                _ = tokio::time::sleep(LAG_GIVE_UP) => {
                                    tracing::warn!("client did not acknowledge frames for {LAG_GIVE_UP:?}; continuing");
                                    true
                                }
                            };
                            pacer.note_lag_check(waited);
                        }
                    }
                }
                let (w, h) = screen.size();
                size.store(pack((w, h)), Ordering::Relaxed);
                // After a resize the server has nothing queued for the new geometry: ask for all of it.
                out.send(messages::update_request(!resized, w, h))
                    .await
                    .map_err(|_| SessionError::Closed)?;
            }
            Message::CutText(Some(bytes)) if !settings.disable_copy => {
                send_clipboard(&tx, &messages::clipboard_text(&bytes, settings.clipboard)).await?;
            }
            Message::CutText(_) | Message::Bell | Message::ColourMap => {}
        }
    }
}

/// Send remote clipboard text to the Guacamole client (3-byte aligned chunks keep base64 unpadded).
async fn send_clipboard(tx: &SessionTx, text: &str) -> Result<(), SessionError> {
    static NEXT: AtomicU64 = AtomicU64::new(0x4000_0000);
    let id = (NEXT.fetch_add(1, Ordering::Relaxed) & 0x7fff_ffff).to_string();
    tx.send(Instruction::new(
        "clipboard",
        [id.clone(), "text/plain".into()],
    ))
    .await?;
    for chunk in text.as_bytes().chunks(3072) {
        let b64 = base64::engine::general_purpose::STANDARD.encode(chunk);
        tx.send(Instruction::new("blob", [id.clone(), b64])).await?;
    }
    tx.send(Instruction::new("end", [id])).await
}
