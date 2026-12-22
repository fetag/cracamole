//! Active VNC session: server framebuffer updates -> Guacamole display, client input -> RFB input.
//!
//! The update loop is pull-based: the next `FramebufferUpdateRequest` is sent only after the
//! previous update has been painted and flushed, which throttles a fast server to what the client
//! can display. A `sync` boundary rides on `SYNC_INTERVAL` rather than every frame, so ordinary
//! frames stay in flight and do not pay an ack round trip; the lag valve (`wait_lag`) is checked
//! on that same cadence. A flush that stays in flight without a sync arms a tail deadline
//! ([`SyncTail`], shared with the message loop): when the server then goes silent, `run_established`
//! commits the tail with a `sync` of its own instead of leaving the frame uncommitted until the
//! 5 s heartbeat. The tail deadline is a sibling branch of the heartbeat in `run_established`'s
//! select — the RFB read itself is a plain await that no select wraps, so a partially-read message
//! can never be discarded by a cancellation.
//!
//! Phase 3 (D-15): when the client negotiated the `webrtc` capability AND the session carries a
//! media channel, the decoded framebuffer goes out as H.264 over that channel instead of Guacamole
//! image instructions — the same delivery state (proto_media::VideoPipeline) and gate as proto-rdp.
//! Media paces the next pull after delivery, letting the RFB server coalesce changes before it
//! sends the next update. No timer races the RFB read, and no encoded access unit is dropped.
//!
//! Phase 3 (5K pin): the H.264 path is additionally gated by the initial geometry, pinned once at
//! establishment. H.264 can only carry a frame within the specification's MaxFS (32768 macroblocks;
//! a 5120x2880 desktop is 57600), so a 5K-class session stays on the classic display path for its
//! whole life — a WebRTC-enabled client watching a 5K Mac never gambles on an un-encodable geometry
//! and never black-screens waiting for media that cannot come. The pin is per session and
//! deterministic: a later resize back below the envelope does not switch an already-classic session
//! to media. A resize of an actively-streaming session beyond the envelope ends it with an explicit
//! error (the client has already hidden its canvas for video, so a silent classic switch would
//! freeze it); reconnecting yields a fresh session on the classic path. A pipeline setup failure for
//! a legal geometry likewise keeps the session on the classic path instead of ending it — no frames
//! have flowed yet, so the canvas is still the visible surface.

use crate::decode::{Decoder, Message};
use crate::handshake::{handshake, ServerInit};
use crate::messages;
use crate::screen::Screen;
use crate::settings::VncSettings;
use base64::Engine as _;
use bytes::Bytes;
use guac_protocol::Instruction;
use guac_session::{
    connect_tcp, FramePacer, InputEvent, SessionCtx, SessionError, SessionTx, Status, SyncTail,
    LAG_GIVE_UP, SYNC_INFLIGHT_LIMIT,
};
use proto_media::VideoPipeline;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::time::Instant;

/// Idle heartbeat: keep the tunnel alive (and prove liveness to the client)
/// even while the desktop is static.
const HEARTBEAT: Duration = Duration::from_secs(5);
/// Full-desktop H.264 encodes are capped at about 30 fps, independently of Guacamole ACKs.
const VIDEO_INTERVAL: Duration = Duration::from_millis(34);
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
    // Shared tail tracker: the message loop arms/commits it from the flush
    // cadence; this select commits the tail when the server goes silent.
    let tail = Arc::new(Mutex::new(SyncTail::new()));
    let server = server_loop(
        rd,
        Decoder::new(settings.format),
        screen,
        ctx.tx.clone(),
        out_tx,
        size.clone(),
        settings.clone(),
        tail.clone(),
    );
    tokio::pin!(server);
    let mut heartbeat = tokio::time::interval_at(Instant::now() + HEARTBEAT, HEARTBEAT);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        // Snapshot of the shared deadline; the branches below mutate it. The
        // message loop arms the tail right before it sends the next update
        // request, so the `out_rx` write below always gives this select an
        // iteration that registers (or refreshes) the timer.
        let tail_at = tail.lock().unwrap().deadline();
        let tail_due = async {
            match tail_at {
                Some(t) => tokio::time::sleep_until(t).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            _ = ctx.tx.cancelled() => return Ok(()),
            // The tail is polled before client input on purpose: a sustained
            // input burst — or a stream of events the VNC handler ignores and
            // `continue`s past — keeps `ctx.events` continuously ready, and in a
            // biased select that would otherwise starve the tail branch, so a
            // due tail frame could wait indefinitely for the heartbeat. The RFB
            // read is a plain await in the message loop, untouched by this
            // ordering. Only cancellation outranks it.
            _ = tail_due => {
                // The server went silent with flushed-but-uncommitted frames:
                // commit the tail now instead of waiting for the heartbeat.
                // The RFB read in the message loop is a plain await (no select
                // wraps it), so a partially-read message is untouched no matter
                // when this fires. Re-check the shared tracker: a cadence sync
                // in the message loop may have committed (and cleared) the tail
                // while this timer was pending. The sync carries no lag check —
                // it must not queue behind an ack wait. A client already at the
                // inflight limit is not keeping up: defer to the next cadence
                // slot so the bounded ACK backpressure still owns that stall
                // and no sync leaks past the cap.
                if tail.lock().unwrap().deadline().is_some() {
                    if ctx.tx.unacked_at_least(SYNC_INFLIGHT_LIMIT) {
                        tail.lock().unwrap().defer_tail(Instant::now());
                    } else {
                        tail.lock().unwrap().note_sync(Instant::now());
                        ctx.tx.sync().await?;
                    }
                }
            }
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
            _ = heartbeat.tick() => {
                // The heartbeat sync commits whatever was still in flight; the
                // cadence and tail clocks restart here like any other sync.
                tail.lock().unwrap().note_sync(Instant::now());
                ctx.tx.sync().await?;
            }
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
// The eighth parameter is the shared sync-tail tracker ([`SyncTail`]) that the
// message loop arms/commits and `run_established`'s select commits when the
// server goes silent; it must be shared with the select loop, so it is passed
// in rather than folded into an existing parameter.
#[allow(clippy::too_many_arguments)]
async fn server_loop<R: AsyncRead + Unpin>(
    mut rd: R,
    mut decoder: Decoder,
    mut screen: Screen,
    tx: SessionTx,
    out: mpsc::Sender<Vec<u8>>,
    size: Arc<AtomicU64>,
    settings: VncSettings,
    tail: Arc<Mutex<SyncTail>>,
) -> Result<(), SessionError> {
    // Phase 3 (D-15): the client negotiated the `webrtc` capability AND the
    // session carries a media channel — only then does the decoded framebuffer
    // go out as H.264. Without a channel (standalone guacd, or a web tunnel
    // that has not wired the RtcSession yet) the classic display path stays in
    // charge, so a `?webrtc=1` client never ends up with a black screen (same
    // gate as proto-rdp).
    //
    // Phase 3 (5K pin): the delivery path is pinned once, at establishment, by
    // the initial geometry. H.264 can only carry a frame within the
    // specification's MaxFS (32768 macroblocks; 5120x2880 is 57600), so a
    // 5K-class desktop stays on the classic display path for the session's
    // whole life — deterministic, per session, no site-wide WebRTC change.
    let (init_w, init_h) = screen.size();
    let media_candidate = tx.caps().webrtc && tx.has_media();
    let webrtc_video = media_candidate && proto_media::geometry_within_h264_maxfs(init_w, init_h);
    if media_candidate && !webrtc_video {
        tracing::info!(
            width = init_w,
            height = init_h,
            "VNC desktop exceeds the H.264 video envelope; this session stays on the classic display path"
        );
    }
    // H.264 delivery state (webrtc_video only); rebuilt on geometry changes.
    let mut video: Option<VideoPipeline> = None;
    // Sticky per session: a setup failure for a legal geometry keeps the
    // session on the classic path (no frames have flowed yet, so the client's
    // canvas is still the visible surface) instead of ending it, and instead
    // of retrying the construction on every frame.
    let mut video_unavailable = false;
    let mut last_flush: Option<Instant> = None;
    let mut pacer = FramePacer::new();
    loop {
        // The read is a plain await: no select wraps it, so a partially-read
        // RFB message can never be discarded. The tail deadline that commits
        // in-flight frames while the remote is silent lives in
        // `run_established`'s select instead (shared `tail` below).
        match decoder.read_message(&mut rd, &mut screen).await? {
            Message::Update { resized } => {
                if webrtc_video {
                    if resized {
                        let (w, h) = screen.size();
                        if !proto_media::geometry_within_h264_maxfs(w, h) {
                            // The client hid its canvas when video started; a
                            // silent switch to classic would freeze that hidden
                            // canvas. End with an explicit error (the reason
                            // stays in the server log): reconnecting starts a
                            // fresh session, which pins the classic path for
                            // the new geometry.
                            return Err(SessionError::plugin(
                                Status::UpstreamError,
                                format!(
                                    "The desktop changed to {w}x{h}, beyond the H.264 video envelope; reconnect to continue on the classic display path."
                                ),
                            ));
                        }
                        // Geometry changed within the envelope: the H.264
                        // pipeline is rebuilt from the new desktop size on the
                        // next frame.
                        video = None;
                    }
                    let (w, h) = screen.size();
                    if video.is_none() && !video_unavailable {
                        // The hardware factory is lazy and non-blocking:
                        // it hands back an isolated-worker proxy (probe,
                        // encoder construction and every FFI call run off
                        // the session task under bounded timeouts; the
                        // probe is cached per process). Every failure falls
                        // back to the built-in software encoder.
                        match VideoPipeline::with_preferred_encoder(
                            w,
                            h,
                            proto_media::preferred_video_encoder,
                        ) {
                            Ok(pipeline) => video = Some(pipeline),
                            Err(e) => {
                                tracing::warn!(
                                    "H.264 pipeline setup failed at {w}x{h}; this session stays on the classic display path: {e}"
                                );
                                video_unavailable = true;
                            }
                        }
                    }
                }
                let use_media = webrtc_video && !video_unavailable && video.is_some();
                if use_media {
                    let (w, h) = screen.size();
                    // The framebuffer is the full desktop (w*h*4 RGBA bytes);
                    // VideoPipeline pads an odd geometry with black.
                    let frame = video
                        .as_mut()
                        .expect("pipeline initialized above")
                        .encode_frame(screen.display.framebuffer(), w as usize, h as usize)
                        .await
                        .map_err(|e| video_error(format!("H.264 encoding failed: {e}")))?;
                    // Await every encoded access unit in order; later P-frames may depend on it.
                    tx.send_media(Bytes::from(frame.data)).await?;
                } else {
                    if let Some(t) = last_flush {
                        tokio::time::sleep_until(t + pacer.interval()).await;
                    }
                    if tx.flush_display(&mut screen.display).await? {
                        last_flush = Some(Instant::now());
                        // Sync on a cadence instead of every frame: the frames in
                        // between stay in flight, so only the sync pays the ack round
                        // trip. The lag valve rides the same cadence. A flush that
                        // stays in flight without a sync arms the tail deadline (the
                        // next cadence slot) in the shared tracker — `run_established`
                        // commits it if the server then goes silent; later flushes in
                        // the same window do not push the deadline back. The cadence
                        // decision is recorded before `tx.sync()` so a concurrent tail
                        // commit sees the fresh cadence clock and cannot double-sync.
                        let now = Instant::now();
                        let synced = {
                            let mut t = tail.lock().unwrap();
                            if t.due_sync(now) {
                                t.note_sync(now);
                                true
                            } else {
                                t.note_unsynced_flush(now);
                                false
                            }
                        };
                        if synced {
                            tx.sync().await?;
                            // The lag valve's outcome is the pacer's congestion
                            // signal: waiting means the client is falling behind,
                            // so the flush spacing grows; clear checks shrink it
                            // back. If the session is already tearing down
                            // (client gone), wait_lag errors — treat that as
                            // congested; the cancelled branch in
                            // `run_established` ends the session either way.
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
                if use_media {
                    // Delay the next request, not consumption of its reply: a pull-based server
                    // can merge changes during the interval. The RFB reader stays non-cancelling.
                    tokio::time::sleep(VIDEO_INTERVAL).await;
                }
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
