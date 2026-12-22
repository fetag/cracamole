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

use crate::bandwidth::{BandwidthState, BW_TILE_TARGET};
use crate::decode::{Decoder, Head};
use crate::handshake::{handshake, ServerInit};
use crate::messages;
use crate::scale::{map_output_to_native, output_size, ScaleMode, ScalePipeline};
use crate::screen::Screen;
use crate::settings::VncSettings;
use base64::Engine as _;
use bytes::Bytes;
use guac_display::{Display, FlushItem};
use guac_protocol::{Instruction, FRAME_HEADER_LEN};
use guac_session::{
    connect_tcp, FramePacer, InputEvent, SessionCtx, SessionError, SessionTx, Status, SyncTail,
    LAG_GIVE_UP, SYNC_INFLIGHT_LIMIT,
};
use proto_media::VideoPipeline;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, Mutex as AsyncMutex, Notify};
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

/// Minimum interval between applied transport-scale reconfigurations. Bounds
/// reconfiguration churn from a misbehaving or flooded client while staying
/// far below any legitimate mode-switch or debounced-resize cadence, so a
/// well-behaved client is never throttled and a flood is.
const SCALE_MIN_INTERVAL: Duration = Duration::from_millis(100);
/// Short retry when a local transport-scale apply defers because the message
/// loop holds the display lock (or the first frame is still pending). A static
/// desktop parks within a few ms, so the retry then succeeds; an active desktop
/// applies the request on its next update and the retry then finds nothing.
const SCALE_RETRY_DELAY: Duration = Duration::from_millis(25);

/// The native framebuffer plus the scaled output pipeline, behind one lock so
/// the message loop (`server_loop`) and the transport-scale branch
/// (`run_established`) can share them. The message loop waits for the next
/// message's fixed header **without** the lock (so on a static desktop the
/// framebuffer is quiescent and the scaling branch can resample locally while
/// the loop is parked); once an update header arrives it takes the lock and
/// applies the whole update — the original validate-first, row-by-row /
/// tile-by-tile decoder — then flushes, all under that one lock acquisition.
///
/// `in_progress` is set for the duration of an update's apply+flush, so the
/// scaling branch never re-fits (resamples and sends a new geometry) onto a
/// half-updated framebuffer; a local re-fit only runs once a complete update
/// has been applied. `painted` is set once the first update has been applied,
/// so the scaling branch never resamples an unpainted (all-black) buffer.
struct SharedDisplay {
    screen: Screen,
    pipeline: Option<ScalePipeline>,
    painted: bool,
    in_progress: bool,
}

/// Shared transport-scale coordination between the input handler
/// (`run_established`'s event branch) and the message loop (`server_loop`).
///
/// The client's desired mode lands in `request` (merged: the latest legitimate
/// request wins, a flood is never dropped); `deadline` is when the merged
/// request must be applied locally (`last_apply + SCALE_MIN_INTERVAL`). The
/// message loop and the deadline branch each try to take the request — the
/// atomic `take` makes exactly one of them apply it. `output` is the applied
/// output resolution (packed, `0` = scaling inactive) and `displayed` the
/// client-confirmed displayed resolution; pointer mapping prefers `displayed`
/// so a pointer during a geometry crossing maps with the frame the client is
/// actually showing. Both halves reach this through one [`Arc`].
#[derive(Default)]
struct ScaleCoordination {
    request: Mutex<Option<(ScaleMode, (u32, u32))>>,
    deadline: Mutex<Option<Instant>>,
    last_apply: Mutex<Option<Instant>>,
    output: AtomicU64,
    displayed: AtomicU64,
}

impl ScaleCoordination {
    /// Take the merged request, if any (exactly one applier wins).
    fn take_request(&self) -> Option<(ScaleMode, (u32, u32))> {
        self.request.lock().unwrap().take()
    }

    /// The current local-apply deadline, for the select branch to sleep until.
    fn deadline(&self) -> Option<Instant> {
        *self.deadline.lock().unwrap()
    }

    fn clear_deadline(&self) {
        *self.deadline.lock().unwrap() = None;
    }

    /// Set the local-apply deadline (used to re-arm a short retry when a local
    /// apply deferred because the message loop holds the display lock).
    fn set_deadline(&self, deadline: Instant) {
        *self.deadline.lock().unwrap() = Some(deadline);
    }

    /// Record the geometry the client confirmed it is displaying (a `vsgeom`
    /// control), so pointer mapping follows the displayed frame across a
    /// geometry change instead of the not-yet-shown one.
    fn note_displayed(&self, width: u32, height: u32) {
        self.displayed
            .store(pack((width, height)), Ordering::Relaxed);
    }

    /// The applied output resolution (packed).
    fn applied_output(&self) -> (u32, u32) {
        unpack(self.output.load(Ordering::Relaxed))
    }

    /// The client-confirmed displayed resolution (packed, `0` = unconfirmed).
    fn displayed_output(&self) -> (u32, u32) {
        unpack(self.displayed.load(Ordering::Relaxed))
    }
}

/// Seed the first-frame cap for a `vscale` client: queue an `Auto` request at
/// the handshake optimal size (clamped to the cap by [`output_size`]). The
/// message loop applies it on the first framebuffer update, so the first frame
/// the browser receives is already within the cap — it never waits for a
/// post-CONNECTED control instruction (the first RFB update can arrive first).
fn seed_scale_request(scale: &ScaleCoordination, target: (u32, u32)) {
    *scale.request.lock().unwrap() = Some((ScaleMode::Auto, target));
}

/// Validate a transport-scale request, **merge** it (the latest legitimate
/// request wins — a flood is never dropped), and schedule the local apply at
/// the rate-window deadline (`last_apply + [`SCALE_MIN_INTERVAL`]`). Returns
/// the deadline, or `None` for an unknown mode / degenerate auto target
/// (rejected, nothing queued). The message loop applies the merged request on
/// its next update; the deadline branch in `run_established` applies it locally
/// (resampling the decoded framebuffer) so even a static desktop re-renders
/// without an extra full update request to the RFB server.
fn note_scale_request(
    scale: &ScaleCoordination,
    mode: &str,
    target: (u32, u32),
) -> Option<Instant> {
    let Some(mode) = ScaleMode::parse(mode) else {
        tracing::debug!("VNC: ignoring an unknown transport-scale mode");
        return None;
    };
    if mode == ScaleMode::Auto && (target.0 == 0 || target.1 == 0) {
        tracing::debug!("VNC: ignoring a degenerate auto transport-scale target");
        return None;
    }
    let now = Instant::now();
    let deadline = {
        let last = scale.last_apply.lock().unwrap();
        match *last {
            // Never apply sooner than the minimum interval; a request that
            // arrives inside the window merges into the pending one and is
            // applied when the window elapses.
            Some(t) => {
                let d = t + SCALE_MIN_INTERVAL;
                if d < now {
                    now
                } else {
                    d
                }
            }
            None => now,
        }
    };
    // Merge: the latest legitimate request replaces any unapplied one.
    *scale.request.lock().unwrap() = Some((mode, target));
    *scale.deadline.lock().unwrap() = Some(deadline);
    Some(deadline)
}

/// What [`apply_scale_config`] did on this update.
#[derive(Debug)]
enum ScaleApply {
    /// No request and no resize: nothing to do (the caller projects
    /// incrementally as usual).
    Nothing,
    /// Applied, but the output equals the native size: the native fast path
    /// owns the flush (byte-for-byte the unscaled behaviour); the pipeline is
    /// kept so a later growth re-configures it.
    NativeFastPath,
    /// Applied with a full resample onto a capped output: the caller skips the
    /// incremental projection and flushes the output pipeline.
    Scaled,
}

/// Apply the client's transport-scale intent (or a desktop resize) to the
/// shared output pipeline and keep it in step with the native desktop.
///
/// `requested` is the one-shot merged request the input handler queued (if
/// any); `resized` tells the message loop the desktop geometry just changed.
/// The transport output is hard-capped at the 2560×1440 class (see
/// [`output_size`]): a Web VNC session never receives a 4K or native 5K frame.
///
/// A render-budget shortage **degrades to a smaller bounded size** (the
/// [`configure_pipeline`] ladder) rather than leaking an over-cap or native
/// frame; only when even the smallest bounded step cannot be reserved does it
/// fail explicitly. A desktop resize with the pipeline active re-configures it
/// for the new native size (the cap is relative to the desktop), so a desktop
/// that grows back beyond the cap is clipped again, never passed through.
fn apply_scale_config(
    guard: &mut SharedDisplay,
    scale: &ScaleCoordination,
    jpeg: bool,
    resized: bool,
) -> Result<ScaleApply, SessionError> {
    let requested = scale.take_request();
    if requested.is_none() && !resized {
        return Ok(ScaleApply::Nothing);
    }
    let native = guard.screen.size();
    // The config to apply: the new request, else the pipeline's current one.
    let (mode, target) = match requested {
        Some((m, t)) => (m, t),
        None => match guard.pipeline.as_ref() {
            Some(p) => p.config(),
            // A resize with no pipeline and no request: the client never asked
            // for transport scaling, so the native fast path owns the flush.
            None => return Ok(ScaleApply::NativeFastPath),
        },
    };
    let out = configure_pipeline(&mut guard.pipeline, native, mode, target, jpeg)?;
    scale.output.store(pack(out), Ordering::Relaxed);
    *scale.last_apply.lock().unwrap() = Some(Instant::now());
    tracing::info!(
        mode = mode.token(),
        width = out.0,
        height = out.1,
        "VNC transport scale applied"
    );
    // Full resample covers every output pixel, so the caller skips the
    // incremental projection. A native-equivalent output (`out == native`)
    // deliberately goes through the same path: the resample is the identity,
    // but routing it through the output pipeline is what carries a size
    // change to the client. `configure_pipeline` resized the output (arming
    // `size_dirty`) and the resample marked it fully dirty, so the flush
    // emits the new `size` and a full frame. The native fast path cannot do
    // this: the native layer's own size never changed, so flushing it would
    // not re-emit the size the client has to learn, and earlier resamples
    // already consumed its dirty state.
    guard
        .pipeline
        .as_mut()
        .expect("configured above")
        .resample_full(&mut guard.screen.display);
    Ok(ScaleApply::Scaled)
}

/// Create or re-configure the output pipeline at the requested mode/target,
/// with a budget ladder: the requested (capped) size first, then halved bounded
/// steps while the shared render budget refuses, so a shortage degrades to a
/// smaller presentable frame instead of breaking the cap. Returns the applied
/// output resolution. A validation failure (geometry out of policy) or an
/// exhausted budget down to the floor fails explicitly — the session ends
/// rather than send an over-cap or native frame to a `vscale` client.
fn configure_pipeline(
    pipeline: &mut Option<ScalePipeline>,
    native: (u32, u32),
    mode: ScaleMode,
    target: (u32, u32),
    jpeg: bool,
) -> Result<(u32, u32), SessionError> {
    let requested = output_size(native, mode, target);
    // First attempt at the requested size.
    let first = match pipeline.as_mut() {
        Some(p) => p.configure(native, mode, target),
        None => ScalePipeline::new(native, mode, target, jpeg).map(|p| {
            *pipeline = Some(p);
        }),
    };
    if first.is_ok() {
        return Ok(pipeline.as_ref().expect("configured").output_size());
    }
    // Budget pressure (the requested size is policy-legal, so only the shared
    // budget can refuse it): degrade through halved bounded steps.
    let mut size = requested;
    loop {
        size = (size.0.max(1) / 2, size.1.max(1) / 2);
        if size.0 < 16 || size.1 < 16 {
            return Err(SessionError::plugin(
                Status::ServerBusy,
                "VNC scaled-output render budget exhausted; cannot provide a bounded frame.",
            ));
        }
        let step = match pipeline.as_mut() {
            Some(p) => p.configure_at(native, size.0, size.1),
            None => ScalePipeline::new_at(native, size.0, size.1, jpeg).map(|p| {
                *pipeline = Some(p);
            }),
        };
        if step.is_ok() {
            let applied = pipeline.as_ref().expect("configured").output_size();
            tracing::warn!(
                width = applied.0,
                height = applied.1,
                "VNC transport scale degraded under render-budget pressure"
            );
            return Ok(applied);
        }
    }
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
    let initial_size = screen.size();
    // The native framebuffer and the scaled output pipeline share one lock so
    // the message loop and the transport-scale branch can both reach them. The
    // message loop waits for the next message's fixed header *without* the
    // lock, so on a static desktop the lock is free and the scaling branch
    // resamples the decoded framebuffer locally; once an update header arrives
    // it holds the lock for the whole update (apply + flush).
    let shared = Arc::new(AsyncMutex::new(SharedDisplay {
        screen,
        pipeline: None,
        painted: false,
        in_progress: false,
    }));
    let size = Arc::new(AtomicU64::new(pack(initial_size)));
    let scale = Arc::new(ScaleCoordination::default());
    // The 3 Mbps data-saving mode's state: the runtime on/off flag (a
    // `bwcap on|off` control) plus the shared token bucket. One instance per
    // session, shared by the message loop's flush site and the local
    // scale-apply flush site, so a single rate bounds all image output.
    let bw = Arc::new(BandwidthState::new());
    // First-frame cap: a `vscale` client seeds an Auto request at the handshake
    // optimal size, applied by the message loop on the first framebuffer update
    // — so the first frame the browser receives is already within the cap,
    // never a native 4K/5K frame waiting for a post-CONNECTED instruction.
    if ctx.tx.caps().vscale {
        let caps = ctx.tx.caps();
        seed_scale_request(&scale, (caps.optimal_width, caps.optimal_height));
    }

    let mut hello = messages::set_pixel_format(&settings.format);
    hello.extend(messages::set_encodings());
    hello.extend(messages::update_request(false, init.width, init.height));
    write(&mut wr, &hello).await?;

    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(16);
    // Shared tail tracker: the message loop arms/commits it from the flush
    // cadence; this select commits the tail when the server goes silent.
    let tail = Arc::new(Mutex::new(SyncTail::new()));
    // The negotiated binary Web saver's (scaled path) independent output
    // drain: the message loop (or a local refit) wakes it after each applied
    // update; it runs the bounded batch drain as a select branch, so decode
    // keeps reading RFB messages while the drain streams. It is the single
    // output owner of a saver session — the owner is pinned to the session's
    // negotiated capabilities, and the runtime `bwcap on|off` toggle only
    // switches the drain's rate-limit strategy, never who sends.
    let drain_notify = Arc::new(Notify::new());
    // A transport-scale request sets a deadline; this channel wakes the select
    // so the deadline timer is (re)registered even when the message loop is
    // parked on a static desktop and no RFB message will arrive to re-loop it.
    let (scale_wake_tx, mut scale_wake_rx) = mpsc::channel::<()>(8);
    let server = server_loop(
        rd,
        Decoder::new(settings.format),
        shared.clone(),
        ctx.tx.clone(),
        out_tx,
        size.clone(),
        scale.clone(),
        bw.clone(),
        settings.clone(),
        tail.clone(),
        drain_notify.clone(),
    );
    tokio::pin!(server);
    // The independent output drain, driven as a select branch. While healthy
    // it parks on `notify` (the branch only polls it, running drain batches
    // when woken); it completes with `Err` only when a send fails (the client
    // is gone), which the branch below returns to the session.
    let drain_fut = output_drain(
        shared.clone(),
        ctx.tx.clone(),
        bw.clone(),
        tail.clone(),
        drain_notify.clone(),
    );
    tokio::pin!(drain_fut);
    let mut heartbeat = tokio::time::interval_at(Instant::now() + HEARTBEAT, HEARTBEAT);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        // Snapshot of the shared deadlines; the branches below mutate them. The
        // message loop arms the tail right before it sends the next update
        // request, so the `out_rx` write below always gives this select an
        // iteration that registers (or refreshes) the timer. The scale deadline
        // is re-snapshotted every iteration too; `scale_wake` forces an extra
        // iteration when a request arrives while the loop would otherwise be
        // parked.
        let tail_at = tail.lock().unwrap().deadline();
        let tail_due = async {
            match tail_at {
                Some(t) => tokio::time::sleep_until(t).await,
                None => std::future::pending().await,
            }
        };
        let scale_at = scale.deadline();
        let scale_due = async {
            match scale_at {
                Some(t) => tokio::time::sleep_until(t).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            _ = ctx.tx.cancelled() => {
                return Ok(());
            },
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
            // The transport-scale rate-window deadline elapsed: apply the merged
            // request by resampling the decoded framebuffer locally — no extra
            // full update request to the RFB server, so even a static desktop
            // re-renders at the new resolution. If the display lock is busy the
            // message loop is running and will apply the request on its next
            // update (or the first frame is still pending); re-arm a short retry
            // rather than strand the request — a static desktop parks within a
            // few ms, so the retry then succeeds.
            _ = scale_due => {
                let handled = apply_scale_locally(
                    &shared,
                    &scale,
                    &ctx.tx,
                    &bw,
                    &tail,
                    &drain_notify,
                )
                .await?;
                if handled {
                    scale.clear_deadline();
                } else {
                    scale.set_deadline(Instant::now() + SCALE_RETRY_DELAY);
                    let _ = scale_wake_tx.try_send(());
                }
            }
            // A request set a deadline; re-loop so the timer above registers it
            // (the message loop may be parked on a static desktop, so no RFB
            // message would otherwise re-loop this select).
            _ = scale_wake_rx.recv() => {}
            result = &mut server => {
                return result;
            },
            // Drive the independent output drain: polling this branch runs
            // the saver's bounded batch loop (when woken) and yields back to
            // the select on every quota wait / send, so decode, the tail, the
            // transport-scale deadline, input and the heartbeat all keep
            // making progress while the drain streams. While healthy it parks
            // on `notify` (the handler is not reached); it completes with
            // `Err` only when a send fails (the client is gone), which is
            // returned to the session explicitly rather than swallowed.
            res = &mut drain_fut => {
                return res;
            },
            Some(message) = out_rx.recv() => {
                write(&mut wr, &message).await?;
            },
            event = ctx.events.recv() => {
                let Some(event) = event else {
                    return Ok(());
                };
                match event {
                    // VNC transport-scale control: not an RFB message. Validate
                    // and merge it (the latest wins), then wake the select so
                    // the rate-window deadline is applied locally at the
                    // deadline. Gated on the negotiated `vscale` capability, so
                    // a client that did not opt in cannot trigger a
                    // reconfiguration. No update request is sent to the RFB
                    // server: the local resample reuses the decoded framebuffer.
                    InputEvent::Scale { mode, target } => {
                        if ctx.tx.caps().vscale
                            && note_scale_request(&scale, &mode, target).is_some()
                        {
                            let _ = scale_wake_tx.try_send(());
                        }
                    }
                    // The geometry the client confirms it is displaying. Pointer
                    // mapping prefers it, so a pointer during a geometry crossing
                    // maps with the frame the client actually shows.
                    InputEvent::Geometry { width, height } => {
                        if ctx.tx.caps().vscale && width > 0 && height > 0 {
                            scale.note_displayed(width, height);
                        }
                    }
                    // VNC bandwidth-cap control: the 3 Mbps data-saving
                    // mode's runtime on/off. Gated on the negotiated `bwcap`
                    // capability, so a client that did not opt in cannot
                    // trigger it (and an old client never sends it). The
                    // shaping itself rides the binary channel; a text-channel
                    // session stays on the explicitly reserved unshaped path
                    // (logged once per enable attempt).
                    InputEvent::Bandwidth { enabled } => {
                        if ctx.tx.caps().bwcap {
                            bw.set_enabled(enabled);
                            tracing::info!(
                                enabled,
                                "VNC bandwidth cap (3 Mbps data-saving mode) toggled"
                            );
                            if enabled && !ctx.tx.caps().binary_frames {
                                tracing::warn!(
                                    "bwcap shaping requires the binary image channel; this session stays on the reserved unshaped text path"
                                );
                            }
                        } else {
                            tracing::debug!(
                                "ignoring a bandwidth-cap control without the bwcap capability"
                            );
                        }
                    }
                    InputEvent::Key { keysym, pressed } if !settings.read_only => {
                        write(&mut wr, &messages::key_event(keysym, pressed)).await?;
                    }
                    InputEvent::Mouse { x, y, mask } if !settings.read_only => {
                        // Pointer coordinates arrive in the declared (output)
                        // space. Map them onto the native desktop once when
                        // scaling is active, using the geometry the client
                        // *confirmed it is displaying* (falling back to the
                        // applied output before the first confirmation) — so a
                        // pointer during a geometry crossing lands on the frame
                        // the client actually shows, not the not-yet-drawn one.
                        // pointer_event then clamps to the native bounds, so
                        // stale or edge input stays inside.
                        let native = unpack(size.load(Ordering::Relaxed));
                        let displayed = scale.displayed_output();
                        let applied = scale.applied_output();
                        let geom = if displayed.0 > 0 { displayed } else { applied };
                        let (x, y) = if geom.0 > 0 && geom != native {
                            map_output_to_native(x, y, geom, native)
                        } else {
                            (x, y)
                        };
                        write(
                            &mut wr,
                            &messages::pointer_event(mask, x, y, native),
                        )
                        .await?;
                    }
                    InputEvent::Clipboard(text)
                        if !settings.read_only && !settings.disable_paste =>
                    {
                        write(&mut wr, &messages::cut_text(&text, settings.clipboard)).await?;
                    }
                    // Resize and everything else: the desktop keeps the server's
                    // size; the browser scales the display. Transport scaling is
                    // handled by the Scale branch above.
                    _ => {}
                }
            }
            _ = heartbeat.tick() => {
                // The heartbeat sync commits whatever was still in flight; the
                // cadence and tail clocks restart here like any other sync. On
                // the negotiated-saver path it must respect the same hard ACK
                // cap as the cadence — a client at the inflight limit is not
                // keeping up, so the heartbeat sync must not leak past it
                // (defer; the tail/cadence commit once the client acks). The
                // gate rides the SAME stable predicate that pins the output
                // owner (`saver_owner`), NOT the runtime `bw.is_enabled()`: a
                // saver session's heartbeat therefore respects the cap whether
                // the mode is on or off, so toggling off (uncapped) can never
                // accumulate unacked syncs that are already over the limit when
                // the mode is toggled back on. A truly legacy session (no
                // `bwcap`/`binary`) is unaffected — its heartbeat syncs as
                // before.
                let saver = saver_owner(&ctx.tx);
                if !saver || !ctx.tx.unacked_at_least(SYNC_INFLIGHT_LIMIT) {
                    tail.lock().unwrap().note_sync(Instant::now());
                    ctx.tx.sync().await?;
                }
            }
        }
    }
}

/// The stable predicate that pins the negotiated saver's single output owner.
///
/// A session that negotiated BOTH the bandwidth-cap and binary-frame
/// capabilities routes its image output through the decoupled drain (the
/// owner); the runtime `bwcap on|off` toggle only switches that drain's
/// rate-limit strategy, never who owns the output. Every other session (text
/// channel, or no `bwcap`) keeps the original `flush_display` / explicit-sync
/// path. The predicate is handshake-negotiated and therefore stable for the
/// session's life, and the SAME predicate constrains the server Update
/// branch, the local refit and the output drain — so the owner can never
/// change mid-session and two output consumers can never run together.
fn saver_owner(tx: &SessionTx) -> bool {
    let caps = tx.caps();
    caps.bwcap && caps.binary_frames
}

/// Apply the merged transport-scale request locally (the rate-window deadline
/// branch): resample the decoded framebuffer onto the capped output, then
/// route it to the single output owner. This is what makes a quality switch
/// on a *static* desktop re-render without an extra full update request to
/// the RFB server.
///
/// The output route follows [`saver_owner`] — the same stable predicate that
/// pins the drain as the owner:
/// * **Owner** (negotiated saver, `bwcap && binary`): resample and wake the
///   independent drain to flush it (capped or uncapped per the runtime mode).
///   The refit does NOT flush on its own and does NOT wait for the whole
///   drain — only for a batch gap via `try_lock` — and the drain's
///   batch-split cadence commits the resampled frame as the boundary.
/// * **Non-owner** (text channel, or no `bwcap`): the original path — flush
///   here (`flush_shaped` → `flush_display`, which honours the binary/text
///   capability) and commit an explicit `sync` boundary so the client's
///   canvas and pointer-geometry confirmation line up. A vscale-only refit
///   therefore never emits binary frames and never becomes a second owner
///   beside the message loop's flush.
///
/// Skipped while an update is in progress (`in_progress`) — the message loop
/// holds the lock for its whole apply — and while the first frame has not
/// been applied (`painted`): resampling an unpainted (all-black) buffer would
/// send a black frame.
async fn apply_scale_locally(
    shared: &Arc<AsyncMutex<SharedDisplay>>,
    scale: &ScaleCoordination,
    tx: &SessionTx,
    bw: &BandwidthState,
    tail: &Mutex<SyncTail>,
    drain_notify: &Notify,
) -> Result<bool, SessionError> {
    // Only apply locally when the display lock is *free* — on a static
    // desktop that means the message loop is parked in the (lock-free) read
    // phase. A non-blocking `try_lock` is the key: if the message loop or the
    // output drain holds the lock it is actively running, so this branch
    // defers (returns `false`, the caller re-arms a short retry) instead of
    // blocking the select loop (which would stall the RFB request drain and
    // deadlock both). The request stays pending either way.
    let Ok(mut guard) = shared.try_lock() else {
        return Ok(false);
    };
    // An update is in progress (the message loop holds this lock for its
    // whole apply): never re-fit onto a half-updated framebuffer. The held
    // lock already prevents this; the flag makes the invariant explicit.
    if guard.in_progress {
        return Ok(false);
    }
    if !guard.painted {
        // The first frame has not been applied: the message loop applies the
        // seed (or this request) on the first update; resampling an unpainted
        // buffer would send a black frame. Defer.
        return Ok(false);
    }
    // ACK backpressure: a client sitting at the inflight limit is not keeping
    // up. Do not pile another full resample on top — a control that never
    // acks would otherwise queue a large resample every rate window. Defer
    // instead (the merged request stays pending and the latest mode wins);
    // the caller retries, and once the client acks the next attempt applies
    // the latest mode. This is the same bounded-ACK gate the tail sync uses.
    if tx.unacked_at_least(SYNC_INFLIGHT_LIMIT) {
        return Ok(false);
    }
    let applied = apply_scale_config(&mut guard, scale, tx.caps().supports_jpeg(), false)?;
    let resampled = matches!(applied, ScaleApply::Scaled);
    if saver_owner(tx) {
        // Owner: the drain flushes the resampled output (capped or uncapped
        // per the runtime mode). No own flush, no explicit sync — the
        // drain's batch-split cadence commits the boundary. Wake it only
        // when there is actually a resample to send.
        drop(guard);
        if resampled {
            drain_notify.notify_one();
        }
    } else {
        // Non-owner: the original path — flush the resampled output here
        // (under the lock, as before) and commit an explicit boundary.
        if resampled {
            if let Some(p) = guard.pipeline.as_mut() {
                flush_shaped(tx, bw, p.output_mut(), tail).await?;
            }
        }
        drop(guard);
        if resampled {
            // Commit the new-size frame as a boundary so the client's canvas
            // and its pointer-geometry confirmation line up. Respect the
            // same hard ACK cap: defer when at the limit (leave the tail
            // deadline armed so the tail commits once the client acks);
            // otherwise record on the tail tracker and emit.
            if tx.unacked_at_least(SYNC_INFLIGHT_LIMIT) {
                tail.lock().unwrap().note_unsynced_flush(Instant::now());
            } else {
                tail.lock().unwrap().note_sync(Instant::now());
                tx.sync().await?;
            }
        }
    }
    Ok(true)
}

/// The result of a display drain: `flushed` whether any image went out, and
/// `cadence_done` whether the drain already ran the sync-cadence decision for
/// its batches. The shaped loops hook the existing cadence + ACK cap per
/// image batch (batch-split sync), so their caller must not re-decide; the
/// unshaped path leaves the decision to the caller's Update-branch tail.
#[derive(Debug, Clone, Copy)]
struct DrainReport {
    flushed: bool,
    cadence_done: bool,
}

/// The batch-split cadence hook: after a batch carrying image bytes went out,
/// run the existing sync-cadence decision ([`SyncTail::due_sync`] /
/// `note_sync` / `note_unsynced_flush`) and, when due, emit the `sync` under a
/// hard ACK cap — check `unacked_at_least(SYNC_INFLIGHT_LIMIT)` *before*
/// sending (the same gate the tail sync uses) and defer at the cap.
///
/// The first batch is sent before any cadence decision runs (no slow first
/// batch): the due decision after it commits the first batch while the
/// remaining tiles keep streaming, so the first batch is no longer left
/// uncommitted until the whole rate-limited drain ends. A trailing non-due
/// batch (or a deferred one at the cap) arms the tail deadline, which the
/// select loop's tail branch commits once the client acks (and `note_sync`
/// clears it whenever a due sync already committed, so no duplicate tail sync
/// is sent). Checking the cap before `tx.sync()` — rather than the old
/// send-then-`wait_lag` order — is what makes the cap hard and never obstructs
/// cancellation; the lag outcome is not fed to the pacer here (the drain's
/// spacing is quota-driven, and the unshaped path's Update-branch cadence
/// still feeds the pacer).
async fn cadence_sync(tx: &SessionTx, tail: &Mutex<SyncTail>) -> Result<(), SessionError> {
    let now = Instant::now();
    // Hard ACK cap (the same gate the tail sync uses): a client sitting at the
    // inflight limit is not keeping up, so do NOT leak another sync past it.
    // Defer: leave the tail deadline armed (the trailing flush stays
    // uncommitted) so the tail branch commits it once the client acks. The old
    // send-then-`wait_lag` order let the 4th sync out before the wait could
    // hold it and kept leaking one per give-up timeout; a non-blocking check
    // neither leaks nor obstructs cancellation.
    if tx.unacked_at_least(SYNC_INFLIGHT_LIMIT) {
        tail.lock().unwrap().note_unsynced_flush(now);
        return Ok(());
    }
    let due = {
        let mut t = tail.lock().unwrap();
        if t.due_sync(now) {
            t.note_sync(now);
            true
        } else {
            t.note_unsynced_flush(now);
            false
        }
    };
    if !due {
        return Ok(());
    }
    tx.sync().await?;
    Ok(())
}

/// Flush `display` under the 3 Mbps data-saving cap, or plain when the mode
/// is off / not negotiated.
///
/// The cap counts the **image WebSocket bytes** the session streams toward the
/// browser: every binary image frame contributes its full wire length — the
/// 17-byte [`guac_protocol::FRAME_HEADER_LEN`] header plus the PNG/JPEG encoded
/// payload ([`guac_protocol::BinaryFrame::payload_len`]), which is exactly one
/// WebSocket binary message on the web bridge. Not counted: control items
/// (`sync`, `size`, `copy`), the reserved text channel's base64 (a text-channel
/// session stays on the explicitly reserved unshaped path), and WebSocket/TCP/TLS
/// framing. The token bucket refills at
/// [`crate::bandwidth::BW_RATE_BPS`] (decimal 3 Mbps) with a bounded burst of
/// [`crate::bandwidth::BW_BURST_CAPACITY`] (one
/// [`crate::bandwidth::BW_BURST_WINDOW`] of the rate); see the
/// [`crate::bandwidth`] module docs for the full definition.
///
/// The loop's shape, and why each constraint holds:
///
/// * **No unbounded queue.** A band is encoded into row-group tiles **once**
///   and the unemitted tiles are cached in the display's `DeferredTile`
///   buffer, then replayed (never re-encoded) on the next refill. That buffer
///   is bounded by the current update's dirty region — `flush_shaped` drains
///   it before returning, so it is empty between updates and can never grow
///   without limit. (The earlier "defer the raw region and re-encode it next
///   time" design buffered nothing but re-encoded a shrinking-but-still-large
///   region on every call — O(region²/budget) codec work that made a large
///   first frame take minutes in a debug build.) The only other queues in the
///   path are the session's existing bounded channels.
/// * **Byte-based, not FPS-based.** The gate is the encoded byte count, not
///   the flush interval; the existing [`FramePacer`] still rides on top for
///   congestion, but the cap itself is exact bytes per second.
/// * **Nothing promised is dropped.** Every dirty pixel is eventually encoded
///   (the deferred tiles are drained by the loop or by any unlimited flush);
///   `sync`, `size` and `copy` items keep their exact ordering and are never
///   counted or delayed by the image budget.
/// * **No unbounded wait on a big frame.** A band larger than the budget is
///   split geometrically into row-group tiles (each at most [`BW_TILE_TARGET`]
///   bytes, or one row); the loop only attempts a flush with at least
///   [`BW_TILE_TARGET`] available — above the worst-case single-row tile — so
///   every attempt emits at least one tile and the wait between tiles is
///   bounded by the refill time. A large first frame streams in tiles at the
///   capped rate instead of stalling on one quota.
/// * **Merging while deferred.** Later updates land in the framebuffer while
///   the cap drains it; a drain holds the framebuffer lock, so the tiles it
///   encodes are the current truth at tile time, and the next update is
///   re-encoded fresh after the drain. Intermediate states merge rather than
///   accumulate, and each pixel is encoded exactly once per drain.
/// * **Sync, input and cancellation keep their deadlines.** The wait is a
///   `sleep` inside the message-loop future: `run_established`'s select still
///   polls cancellation, input, heartbeat and tail branches, and the
///   framebuffer lock is held only for the (bounded) duration of the flush —
///   the same contract as a plain flush, stretched by the cap.
///
/// The shaping rides the binary frame channel: a session without the
/// `binary` capability (the reserved text path) falls through to the plain
/// flush, exactly like a session that never negotiated `bwcap`.
async fn flush_shaped(
    tx: &SessionTx,
    bw: &BandwidthState,
    display: &mut Display,
    tail: &Mutex<SyncTail>,
) -> Result<DrainReport, SessionError> {
    if !bw.is_enabled() || !tx.caps().bwcap || !tx.caps().binary_frames {
        // Unshaped path (the cap off / not negotiated): the caller's
        // Update-branch cadence owns the sync decision — byte-for-byte the
        // old behavior.
        let flushed = tx.flush_display(display).await?;
        return Ok(DrainReport {
            flushed,
            cadence_done: false,
        });
    }
    let mut flushed = false;
    loop {
        if !display.is_dirty() {
            break;
        }
        let avail = bw.available();
        // A flush attempt needs budget for at least one full tile *including
        // its 17-byte wire header*: the packer charges each tile's exact wire
        // cost (header + payload), and a tile is at most BW_TILE_TARGET bytes
        // of payload, so the wire budget must reach BW_TILE_TARGET +
        // FRAME_HEADER_LEN before a selected tile is guaranteed to fit. The
        // wait is bounded by construction: the refill time for that target.
        let target = BW_TILE_TARGET + FRAME_HEADER_LEN;
        if avail < target {
            let wait = bw.wait_ms(target).max(1);
            tokio::time::sleep(Duration::from_millis(wait)).await;
            continue;
        }
        let items = display.flush_binary_limited(avail);
        let mut sent_bytes = 0usize;
        for item in &items {
            if let FlushItem::Frame(frame) = item {
                // Count the frame's full WebSocket wire length (the 17-byte
                // binary-frame header plus the encoded payload), the exact
                // unit the web bridge emits as one binary message. The packer
                // already charged this same wire cost against the budget, so
                // `sent_bytes` never exceeds `avail` and the bucket is never
                // clamped — an overspend that clamps to zero would silently
                // lose the debt and let the real wire rate drift above the cap.
                sent_bytes += frame.payload_len();
            }
        }
        if !items.is_empty() {
            tx.send_flush_items(items).await?;
            bw.consume(sent_bytes);
            flushed = true;
            // Batch-split sync: hook the existing cadence + ACK cap after
            // every image-carrying batch, so the first batch is committed
            // mid-drain instead of only after the whole rate-limited drain.
            if sent_bytes > 0 {
                cadence_sync(tx, tail).await?;
            }
        } else {
            // Unreachable under the tile-target policy (a ≥
            // BW_TILE_TARGET + FRAME_HEADER_LEN wire budget always emits at
            // least one tile of a dirty band); the backoff guard keeps a
            // pathological state from spinning.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    Ok(DrainReport {
        flushed,
        cadence_done: true,
    })
}

/// The outcome of selecting one batch under the framebuffer lock.
enum SaverSelection {
    /// The framebuffer was clean: the drain is done.
    Clean,
    /// A budget-limited batch of flush items, ready to emit outside the lock.
    Batch(Vec<FlushItem>),
}

/// Select one budget-limited batch from the shared display: the dirty check
/// plus the tile encode — the locked critical section of a saver drain.
///
/// The caller holds the framebuffer lock; the emission runs after it is
/// released (see [`saver_batch`]). The display source follows the configured
/// pipeline: a scaling pipeline owns the output layer (even a
/// native-equivalent output), otherwise the native framebuffer is flushed —
/// the same ownership rule the shaped flush applies.
fn select_saver_batch(shared: &mut SharedDisplay, avail: usize) -> SaverSelection {
    // One mutable deref, then disjoint field borrows: `pipeline` for the
    // output layer, `screen` for the native display.
    let this = &mut *shared;
    let display = match this.pipeline.as_mut() {
        Some(p) => p.output_mut(),
        None => &mut this.screen.display,
    };
    if !display.is_dirty() {
        SaverSelection::Clean
    } else {
        SaverSelection::Batch(display.flush_binary_limited(avail))
    }
}

/// The outcome of one [`saver_batch`] call.
enum SaverBatchResult {
    /// The framebuffer was clean: the drain is done.
    Clean,
    /// One batch was emitted (the exact WebSocket wire bytes were charged
    /// against the bucket inside the call).
    Emitted,
    /// Pathological: the selection produced no items at all; the caller
    /// backs off and retries (unreachable under the tile-target policy).
    Empty,
}

/// One bounded batch of a binary-saver drain.
///
/// The split is the point: the selection — the dirty check and the
/// budget-limited tile encode of the **current truth** (a partial update
/// merged mid-drain is already in the framebuffer) — runs **inside** the
/// framebuffer lock, which this helper acquires and releases itself. The
/// emission — send, exact wire-byte accounting, the batch-split cadence sync
/// — runs **outside** it, so a slow client or a quota wait never parks the
/// framebuffer. The caller loops: each call emits at most one batch and a
/// `Clean` result ends the drain.
///
/// This is the per-batch building block of the decoupled drain. The native
/// saver drain ([`drain_saver`]) already runs it per batch; the scaled
/// (Web) path will run the same helper as an independently advancing pass.
async fn saver_batch(
    tx: &SessionTx,
    bw: &BandwidthState,
    shared: &Arc<AsyncMutex<SharedDisplay>>,
    tail: &Mutex<SyncTail>,
    avail: usize,
    capped: bool,
) -> Result<SaverBatchResult, SessionError> {
    // Selection under the lock. When capped, `avail` was checked affordable
    // by the caller (>= BW_TILE_TARGET + FRAME_HEADER_LEN) so the selected
    // batch is guaranteed to fit the wire budget; when uncapped the caller
    // passes an unlimited budget and the whole dirty region is selected.
    let selection = {
        let mut guard = shared.lock().await;
        select_saver_batch(&mut guard, avail)
    };
    // The lock is released here: everything below runs without it.
    let items = match selection {
        SaverSelection::Clean => return Ok(SaverBatchResult::Clean),
        SaverSelection::Batch(items) => items,
    };
    if items.is_empty() {
        return Ok(SaverBatchResult::Empty);
    }
    // Count the frames' full WebSocket wire length (the 17-byte binary-frame
    // header plus the encoded payload), the exact unit the web bridge emits
    // as one binary message. Control items (size/copy) are not counted —
    // the same accounting as the shaped flush.
    let wire_bytes: usize = items.iter().fold(0, |acc, item| match item {
        FlushItem::Frame(frame) => acc + frame.payload_len(),
        _ => acc,
    });
    tx.send_flush_items(items).await?;
    // Charge the bucket only when the cap is on. When it is off (uncapped)
    // the bucket is left untouched so it stays full — the rate then returns
    // to the cap immediately when the mode is toggled back on.
    if capped {
        bw.consume(wire_bytes);
    }
    // Batch-split sync: hook the existing cadence + ACK cap after every
    // image-carrying batch, so the first batch is committed mid-drain
    // instead of only after the whole rate-limited drain.
    if wire_bytes > 0 {
        cadence_sync(tx, tail).await?;
    }
    Ok(SaverBatchResult::Emitted)
}

/// The negotiated binary saver's decoupled drain — the single output owner
/// of a saver session (the native path awaits it inline; the scaled/Web path
/// runs it inside the [`output_drain`] future).
///
/// Where [`flush_shaped`] holds the framebuffer lock across the whole
/// rate-limited drain, this holds it only for the bounded selection of one
/// batch; the token wait, the send and the byte accounting all run outside
/// the lock (each batch goes through [`saver_batch`]).
///
/// The runtime `bwcap on|off` toggle switches only this drain's rate-limit
/// strategy — it does NOT change who owns the output (that is pinned to the
/// session's negotiated capabilities, stable for the session's life). With
/// the mode ON each batch is charged against the token bucket (capped, with
/// a bounded quota wait); with it OFF the whole dirty region is emitted with
/// no quota wait and the bucket is not charged, so it stays full and the
/// rate returns to the cap the moment the mode is toggled back on. Already
/// selected batches are never overtaken by new output: each batch is
/// selected and emitted in order, and an update that re-dirties a region
/// invalidates the stale deferred tiles covering it (`mark_dirty`), so the
/// latest pixels win without a stale tile re-emitting over them.
async fn drain_saver(
    tx: &SessionTx,
    bw: &BandwidthState,
    shared: &Arc<AsyncMutex<SharedDisplay>>,
    tail: &Mutex<SyncTail>,
) -> Result<DrainReport, SessionError> {
    let mut flushed = false;
    loop {
        // The runtime mode picks the rate-limit strategy only; the owner
        // (this drain) is unchanged by the toggle.
        let capped = bw.is_enabled();
        let avail = if capped {
            // Same target as `flush_shaped`: one full tile plus its wire
            // header must be affordable before a selected batch is
            // guaranteed to fit. The wait is bounded by construction: the
            // refill time for the target. The framebuffer lock is NOT held
            // here.
            let a = bw.available();
            let target = BW_TILE_TARGET + FRAME_HEADER_LEN;
            if a < target {
                let wait = bw.wait_ms(target).max(1);
                tokio::time::sleep(Duration::from_millis(wait)).await;
                continue;
            }
            a
        } else {
            // Uncapped (mode off): emit the whole dirty region with no
            // quota wait. `saver_batch` leaves the bucket uncharged in this
            // case, so it stays full for the mode toggling back on.
            usize::MAX
        };
        // One batch per iteration: `saver_batch` selects under the
        // framebuffer lock and emits outside it. A clean framebuffer ends
        // the drain (same shape as `flush_shaped`'s loop).
        match saver_batch(tx, bw, shared, tail, avail, capped).await? {
            SaverBatchResult::Clean => break,
            SaverBatchResult::Emitted => flushed = true,
            // Unreachable under the tile-target policy; keep a backoff guard
            // so a pathological state cannot spin.
            SaverBatchResult::Empty => {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }
    Ok(DrainReport {
        flushed,
        cadence_done: true,
    })
}

/// The negotiated binary Web saver's (scaled path) independent output drain.
///
/// This future is pinned into `run_established`'s select loop and driven by
/// being polled. While idle it parks on `notify` — yielding the select to the
/// decode side and every other branch — and when the message loop (or a local
/// refit) wakes it, it runs [`drain_saver`]: the bounded batch loop that
/// acquires and releases the framebuffer lock per batch through [`saver_batch`]
/// and Pends on quota waits and sends, so the message loop reads the next
/// update while this drain streams. The framebuffer lock is never held across
/// a quota wait, a send or an ACK.
///
/// This is the single output owner of a saver session. The owner is pinned to
/// the session's negotiated capabilities (stable for the session's life); the
/// runtime `bwcap on|off` toggle only switches [`drain_saver`]'s rate-limit
/// strategy, never who sends. A local transport-scale refit updates the
/// framebuffer and wakes this future rather than flushing on its own, so the
/// output Display is never consumed by two owners.
///
/// A send error is propagated explicitly to the session: the future completes
/// with `Err` when [`drain_saver`] fails (e.g. the client is gone) and the
/// select loop returns it like any other failure. The earlier version
/// swallowed it, leaving a dead client looking like a healthy session.
async fn output_drain(
    shared: Arc<AsyncMutex<SharedDisplay>>,
    tx: SessionTx,
    bw: Arc<BandwidthState>,
    tail: Arc<Mutex<SyncTail>>,
    notify: Arc<Notify>,
) -> Result<(), SessionError> {
    loop {
        // Park until the message loop wakes the drain. A permit is stored
        // if `notify_one` fires while a drain is already running, so a
        // signal during a drain is never lost — it re-runs after the
        // current one ends and picks up the merged framebuffer.
        notify.notified().await;
        // The drain is the output owner only for a negotiated saver session —
        // the SAME stable predicate (`saver_owner`) that pins it, the server
        // Update branch and the local refit. A non-owner session never wakes
        // it (both notify sources are gated on `saver_owner`), but the check
        // makes the constraint explicit and guards against a stray wake ever
        // emitting binary frames to a text-channel client.
        if saver_owner(&tx) {
            // A send error here means the session is tearing down (the client
            // is gone): propagate it to the select loop instead of swallowing
            // it.
            drain_saver(&tx, &bw, &shared, &tail).await?;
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
// The shared framebuffer + output pipeline ([`SharedDisplay`]), the sync-tail
// tracker ([`SyncTail`]) and the transport-scale coordination
// ([`ScaleCoordination`]) are shared with `run_established`'s select loop, so
// they are passed in rather than folded into existing parameters.
#[allow(clippy::too_many_arguments)]
async fn server_loop<R: AsyncRead + Unpin>(
    mut rd: R,
    mut decoder: Decoder,
    shared: Arc<AsyncMutex<SharedDisplay>>,
    tx: SessionTx,
    out: mpsc::Sender<Vec<u8>>,
    size: Arc<AtomicU64>,
    scale: Arc<ScaleCoordination>,
    bw: Arc<BandwidthState>,
    settings: VncSettings,
    tail: Arc<Mutex<SyncTail>>,
    drain_notify: Arc<Notify>,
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
    let (init_w, init_h) = shared.lock().await.screen.size();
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
        // Network phase: read the message head *without* the screen lock and
        // without buffering the update's rectangles. The read never touches
        // the framebuffer, so on a static desktop — where this parks waiting
        // for the next RFB message — the lock stays free and the
        // transport-scale branch in `run_established` can resample the decoded
        // framebuffer locally. A plain await: no select wraps it, so a
        // partially-read message is never discarded. The tail deadline lives in
        // `run_established`'s select.
        let head = decoder.read_message_head(&mut rd).await?;
        let mut next_request: Option<Vec<u8>> = None;
        let mut media_sleep = false;
        let mut do_sync = false;
        let mut clipboard: Option<String> = None;
        // Set by the decoupled native-saver drain, which sends the next RFB
        // request before its quota waits; the shared tail must not re-send it.
        let mut early_request_sent = false;
        match head {
            Head::Update { count } => {
                // Hold the framebuffer lock for the whole update. The
                // rectangles are applied with the original validate-first,
                // row-by-row / tile-by-tile decoder (`read_rect`), so no
                // whole-rectangle buffer is ever allocated and each rectangle
                // is bounds-checked against the live framebuffer before its
                // payload is read. `in_progress` blocks the transport-scale
                // branch from re-fitting onto a half-updated framebuffer: a
                // local re-fit only runs once this complete update has been
                // applied and flushed. The lock is released only while waiting
                // for the next message header (above).
                let mut guard = shared.lock().await;
                guard.in_progress = true;
                let mut resized = false;
                for _ in 0..count {
                    resized |= decoder.read_rect(&mut rd, &mut guard.screen).await?;
                }
                // Flush under the same lock acquisition: the pacing sleep, the
                // flush and the cadence decision are bounded. The cadence sync,
                // the lag valve, the next update request and the clipboard all
                // run *after* the lock is released, so a slow client or a lag
                // check never holds the framebuffer (and the scaling branch)
                // hostage.
                if webrtc_video {
                    if resized {
                        let (w, h) = guard.screen.size();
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
                    let (w, h) = guard.screen.size();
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
                    let (w, h) = guard.screen.size();
                    // The framebuffer is the full desktop (w*h*4 RGBA bytes);
                    // VideoPipeline pads an odd geometry with black.
                    let frame = video
                        .as_mut()
                        .expect("pipeline initialized above")
                        .encode_frame(guard.screen.display.framebuffer(), w as usize, h as usize)
                        .await
                        .map_err(|e| video_error(format!("H.264 encoding failed: {e}")))?;
                    // Await every encoded access unit in order; later P-frames may depend on it.
                    tx.send_media(Bytes::from(frame.data)).await?;
                    media_sleep = true;
                } else {
                    // Apply any pending transport-scale request first; when one
                    // was applied the full resample already covered every pixel,
                    // so this update's incremental projection is skipped.
                    // Scaling is active only when a pipeline exists and its
                    // output differs from the native desktop; the native fast
                    // path below is byte-for-byte the old behavior.
                    let applied =
                        apply_scale_config(&mut guard, &scale, tx.caps().supports_jpeg(), resized)?;
                    if let Some(t) = last_flush {
                        tokio::time::sleep_until(t + pacer.interval()).await;
                    }
                    // A configured pipeline owns the flush whenever it exists —
                    // including a native-equivalent output (see
                    // `apply_scale_config`): the output layer is what carries a
                    // size change to the client. The native fast path is only
                    // for a session that never configured scaling (no pipeline).
                    // Both flush sites go through the shaped flush, so the
                    // 3 Mbps cap (when enabled) bounds the image payload of
                    // either path; with the mode off it is the plain flush,
                    // byte-for-byte the old behavior.
                    let scaling = guard.pipeline.is_some();
                    // The output owner is pinned to the session's negotiated
                    // capabilities — stable for the session's whole life. A
                    // saver session (`bwcap && binary_frames`) always uses the
                    // decoupled drain as its single output owner: native output
                    // (`!scaling`) keeps the inline `drain_saver` that
                    // server_loop awaits (holding the framebuffer lock only for
                    // each bounded tile encode); scaled (Web) output wakes an
                    // *independent* output future instead (the `saver_web`
                    // branch below), so decode keeps reading RFB messages while
                    // the drain streams — a partial update sent mid-drain is
                    // read and merged into the not-yet-sent tiles. The runtime
                    // `bwcap on|off` toggle switches only the drain's
                    // rate-limit strategy (capped vs uncapped) — never who
                    // sends — so there is no window where the legacy flush and
                    // the drain consume the output together. Every other
                    // session (no `bwcap`, or the text channel) keeps the
                    // shaped flush below, byte-for-byte the old path.
                    let saver = saver_owner(&tx);
                    let saver_native = saver && !scaling;
                    let saver_web = saver && scaling;
                    if saver_native {
                        let (w, h) = guard.screen.size();
                        let next_req = messages::update_request(!resized, w, h);
                        drop(guard);
                        out.send(next_req).await.map_err(|_| SessionError::Closed)?;
                        let report = drain_saver(&tx, &bw, &shared, &tail).await?;
                        if report.flushed {
                            last_flush = Some(Instant::now());
                            // The drain ran the batch-split cadence + ACK cap
                            // itself (`cadence_done`): a trailing uncommitted
                            // batch is committed by the select loop's tail
                            // deadline — no duplicate sync here, and the
                            // heartbeat is never what commits the first batch.
                        }
                        // Re-acquire so the shared tail (painted / size /
                        // in_progress) still runs; for this path it is
                        // idempotent. The request already went out, so the tail
                        // must not set `next_request` again.
                        guard = shared.lock().await;
                        early_request_sent = true;
                    } else if saver_web {
                        // Project this update onto the output layer under the
                        // lock (skipped when `apply_scale_config` already did a
                        // full resample), then release the lock, send the next
                        // RFB request and wake the independent output drain.
                        // server_loop does NOT await the drain: it loops back
                        // to the next message head, so a partial update
                        // arriving mid-drain is decoded and projected while the
                        // drain is still streaming the earlier frame.
                        {
                            let this = &mut *guard;
                            let p = this.pipeline.as_mut().expect("scaling implies a pipeline");
                            if !matches!(applied, ScaleApply::Scaled) {
                                p.project(&mut this.screen.display);
                            }
                        }
                        let (w, h) = guard.screen.size();
                        let next_req = messages::update_request(!resized, w, h);
                        drop(guard);
                        out.send(next_req).await.map_err(|_| SessionError::Closed)?;
                        // Wake the independent output future (a select branch,
                        // the single output owner). A permit is stored if a
                        // later update wakes it again mid-drain, so signals
                        // are never lost — the drain re-runs on the merged
                        // framebuffer.
                        drain_notify.notify_one();
                        // Re-acquire so the shared tail (painted / size /
                        // in_progress) still runs; the request already went
                        // out, so the tail must not set `next_request` again.
                        guard = shared.lock().await;
                        early_request_sent = true;
                        // No `last_flush` / `do_sync` here: the drain paces by
                        // quota and runs the batch-split cadence itself, and a
                        // trailing uncommitted batch is committed by the tail
                        // deadline — byte-for-byte the native saver's contract.
                    } else {
                        let report = if scaling {
                            // One mutable deref of the guard, then disjoint field
                            // borrows (`pipeline` for the resample source/target and
                            // `screen` for the native display) — a second
                            // `guard.field` would be a second mutable deref.
                            let this = &mut *guard;
                            let p = this.pipeline.as_mut().expect("scaling implies a pipeline");
                            if !matches!(applied, ScaleApply::Scaled) {
                                p.project(&mut this.screen.display);
                            }
                            flush_shaped(&tx, &bw, p.output_mut(), &tail).await?
                        } else {
                            flush_shaped(&tx, &bw, &mut guard.screen.display, &tail).await?
                        };
                        if report.flushed {
                            last_flush = Some(Instant::now());
                            if !report.cadence_done {
                                // Unshaped path (the cap off / not negotiated):
                                // the caller owns the cadence, byte-for-byte the
                                // old behavior. Sync on a cadence instead of
                                // every frame: the frames in between stay in
                                // flight, so only the sync pays the ack round
                                // trip. The lag valve rides the same cadence.
                                // The cadence decision is recorded here; the
                                // sync itself runs after the lock is released.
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
                                do_sync = synced;
                            }
                        }
                    }
                }
                // The first applied update paints the framebuffer: from here the
                // scaling branch may resample locally (never an unpainted buffer).
                guard.painted = true;
                let (w, h) = guard.screen.size();
                size.store(pack((w, h)), Ordering::Relaxed);
                // After a resize the server has nothing queued for the new
                // geometry: ask for all of it. The decoupled native-saver drain
                // already sent its request before the quota waits, so it must
                // not be sent a second time here.
                if !early_request_sent {
                    next_request = Some(messages::update_request(!resized, w, h));
                }
                // The update is fully applied and flushed: a local re-fit may
                // now run (the scaling branch checks `in_progress` after taking
                // the lock, so it never re-fits onto a half-updated buffer).
                guard.in_progress = false;
            }
            Head::CutText(Some(bytes)) if !settings.disable_copy => {
                clipboard = Some(messages::clipboard_text(&bytes, settings.clipboard));
            }
            Head::CutText(_) | Head::Bell | Head::ColourMap => {}
        }
        if let Some(text) = clipboard {
            send_clipboard(&tx, &text).await?;
        }
        if let Some(req) = next_request {
            out.send(req).await.map_err(|_| SessionError::Closed)?;
        }
        if media_sleep {
            // Delay the next request, not consumption of its reply: a pull-based
            // server can merge changes during the interval.
            tokio::time::sleep(VIDEO_INTERVAL).await;
        }
        if do_sync {
            tx.sync().await?;
            // The lag valve's outcome is the pacer's congestion signal: waiting
            // means the client is falling behind, so the flush spacing grows;
            // clear checks shrink it back. If the session is already tearing
            // down (client gone), wait_lag errors — treat that as congested; the
            // cancelled branch in `run_established` ends the session either way.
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

#[cfg(test)]
mod tests {
    use super::*;

    /// One full tile plus its wire header — the minimum affordable budget a
    /// saver drain waits for before selecting (the same target
    /// `flush_shaped` / `drain_saver` use).
    const AVAIL: usize = BW_TILE_TARGET + FRAME_HEADER_LEN;

    fn shared_without_pipeline(w: u32, h: u32) -> SharedDisplay {
        SharedDisplay {
            screen: Screen::new(w, h).expect("screen budget"),
            pipeline: None,
            painted: true,
            in_progress: false,
        }
    }

    /// Fill a native-framebuffer region with incompressible bytes so the
    /// encoded tiles stay near their raw size (the deferral tests need tiles
    /// that compete for the budget).
    fn fill_noise(display: &mut Display, x0: u32, y0: u32, w: u32, h: u32, seed: u32) {
        let mut state = seed | 1;
        for y in y0..y0 + h {
            for x in x0..x0 + w {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                display.put_pixel_raw(
                    x,
                    y,
                    [
                        (state >> 24) as u8,
                        (state >> 16) as u8,
                        (state >> 8) as u8,
                        state as u8,
                    ],
                );
            }
        }
    }

    /// A fresh display carries the initial size flag, so the first selection
    /// is a batch (the `size` item); once drained, a clean framebuffer ends
    /// the selection.
    #[test]
    fn selection_ends_on_a_clean_framebuffer() {
        let mut shared = shared_without_pipeline(64, 48);
        match select_saver_batch(&mut shared, AVAIL) {
            SaverSelection::Batch(items) => assert!(
                items.iter().any(|i| matches!(i, FlushItem::Size(_, _))),
                "a fresh display must carry the size item in its first batch"
            ),
            SaverSelection::Clean => panic!("a fresh display is dirty (size flag)"),
        }
        assert!(
            matches!(
                select_saver_batch(&mut shared, AVAIL),
                SaverSelection::Clean
            ),
            "a drained framebuffer must end the selection"
        );
    }

    /// A dirty region larger than the budget is split across selections:
    /// each selection with the minimum affordable budget emits at least one
    /// tile and defers the rest, and the drain terminates — nothing is
    /// dropped or re-encoded.
    #[test]
    fn selection_defers_what_the_budget_cannot_hold() {
        let mut shared = shared_without_pipeline(256, 256);
        fill_noise(&mut shared.screen.display, 0, 0, 256, 256, 0x0BADCAFE);
        let mut frames = 0usize;
        let mut selections = 0usize;
        loop {
            selections += 1;
            assert!(selections < 10_000, "the limited drain must terminate");
            match select_saver_batch(&mut shared, AVAIL) {
                SaverSelection::Clean => break,
                SaverSelection::Batch(items) => {
                    let n = items
                        .iter()
                        .filter(|i| matches!(i, FlushItem::Frame(_)))
                        .count();
                    assert!(
                        n >= 1,
                        "a selection with the minimum affordable budget must emit a tile"
                    );
                    frames += n;
                }
            }
        }
        assert!(
            frames > 1,
            "the region must span several budget-limited tiles"
        );
        assert!(
            selections > 1,
            "a region above the budget must be split across selections"
        );
    }

    /// The selection follows the configured pipeline: with a scaling
    /// pipeline, the scaled OUTPUT layer is what gets encoded (tiles stay
    /// inside the output geometry); without one, the native framebuffer is
    /// what gets encoded.
    #[test]
    fn selection_follows_the_pipeline_output() {
        // Native 256x256 downscaled to 64x64. Dirty the native bottom rows
        // (240..256): they project onto the output's bottom rows, so a
        // correctly-pipelined selection emits tiles confined to the 64-high
        // output — a tile at y >= 64 would mean the native layer (256 high)
        // was selected instead.
        let mut shared = SharedDisplay {
            screen: Screen::new(256, 256).expect("screen budget"),
            pipeline: Some(
                ScalePipeline::new_at((256, 256), 64, 64, false).expect("pipeline budget"),
            ),
            painted: true,
            in_progress: false,
        };
        fill_noise(&mut shared.screen.display, 0, 240, 256, 16, 42);
        {
            let this = &mut shared;
            let p = this.pipeline.as_mut().expect("pipeline configured above");
            p.project(&mut this.screen.display);
        }
        match select_saver_batch(&mut shared, AVAIL * 16) {
            SaverSelection::Batch(items) => {
                let frames: Vec<(i32, i32)> = items
                    .iter()
                    .filter_map(|i| match i {
                        FlushItem::Frame(f) => Some((f.x, f.y)),
                        _ => None,
                    })
                    .collect();
                assert!(
                    !frames.is_empty(),
                    "the projected change must leave the output dirty"
                );
                for (x, y) in frames {
                    assert!(
                        y < 64 && x < 64,
                        "tile at ({x}, {y}) escaped the 64x64 output: the native layer was selected"
                    );
                }
            }
            SaverSelection::Clean => panic!("the projected change must leave the output dirty"),
        }
        // Without a pipeline the same native region is selected from the
        // native framebuffer itself (tiles at y >= 200).
        let mut plain = shared_without_pipeline(256, 256);
        fill_noise(&mut plain.screen.display, 0, 240, 256, 16, 42);
        match select_saver_batch(&mut plain, AVAIL * 16) {
            SaverSelection::Batch(items) => assert!(
                items.iter().any(|i| match i {
                    FlushItem::Frame(f) => f.y >= 200,
                    _ => false,
                }),
                "the native layer must be selected without a pipeline"
            ),
            SaverSelection::Clean => panic!("the dirty native region must encode"),
        }
    }
}
