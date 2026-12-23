//! Active RDP session: server graphics -> Guacamole display, client input -> RDP input.

use crate::clipboard::{self, ClipEvent};
use crate::connect::{establish, Framed};
use crate::image::Image;
use crate::keymap::{self, Key};
use crate::settings::RdpSettings;
use base64::Engine as _;
use bytes::Bytes;
use guac_display::Display;
use guac_protocol::Instruction;
use guac_session::{
    connect_tcp, FramePacer, InputEvent, SessionCtx, SessionError, Status, SyncTail, LAG_GIVE_UP,
    SYNC_INFLIGHT_LIMIT,
};
use ironrdp_cliprdr::pdu::{ClipboardFormat, ClipboardFormatId, FormatDataResponse};
use ironrdp_cliprdr::{CliprdrClient, CliprdrSvcMessages};
use ironrdp_connector::connection_activation::{
    ConnectionActivationFactory, ConnectionActivationSequence, ConnectionActivationState,
};
use ironrdp_input::{Database, MouseButton, MousePosition, Operation, Scancode, WheelRotations};
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput};
use ironrdp_tokio::{single_sequence_step, FramedWrite};
use proto_media::VideoPipeline;
use std::time::Duration;
use tokio::time::Instant;

/// Idle heartbeat: keep the tunnel alive (and prove liveness to the client)
/// even while the desktop is static.
const HEARTBEAT: Duration = Duration::from_secs(5);
/// Full-desktop H.264 encodes are capped at about 30 fps, independently of Guacamole ACKs.
const VIDEO_INTERVAL: Duration = Duration::from_millis(34);
/// Window resizes are coalesced: the desktop is resized once the browser size settles.
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(300);
const RESIZE_RETRY: Duration = Duration::from_millis(500);
/// Pending clipboard events. Further events are dropped, so a hostile server cannot grow memory.
const EVENT_QUEUE: usize = 8;

fn session_error(e: impl std::fmt::Display) -> SessionError {
    SessionError::plugin(Status::UpstreamError, format!("RDP session error: {e}"))
}

/// The video encoder factory wired into every H.264 pipeline the session
/// builds. Production always uses the hardware-or-software auto selector
/// (`proto_media::preferred_video_encoder`); the `test-util` feature
/// swaps in the process-wide override so the cancellation regression
/// test can drive the media path with a deliberately delayed encoder.
#[cfg(not(feature = "test-util"))]
fn video_encoder_factory() -> fn(u32, u32) -> Option<Box<dyn proto_media::VideoEncoder>> {
    proto_media::preferred_video_encoder
}

#[cfg(feature = "test-util")]
fn video_encoder_factory() -> fn(u32, u32) -> Option<Box<dyn proto_media::VideoEncoder>> {
    crate::video_factory_test::get()
}

async fn video_due(dirty: bool, last_frame: Option<Instant>) {
    if !dirty {
        std::future::pending::<()>().await;
    }
    if let Some(last) = last_frame {
        let deadline = last + VIDEO_INTERVAL;
        if Instant::now() < deadline {
            tokio::time::sleep_until(deadline).await;
        }
    }
}

pub async fn run_rdp(mut ctx: SessionCtx, settings: RdpSettings) -> Result<(), SessionError> {
    let run_started = Instant::now();
    let caps = ctx.tx.caps().clone();
    // Phase 3 Stage 0c: the client negotiated the `webrtc` capability AND the
    // session carries a media channel — only then does the decoded desktop go
    // out as H.264. Without a channel (standalone guacd, or a Stage 0c web
    // tunnel that has not wired the RtcSession yet) the classic display path
    // stays in charge, so a `?webrtc=1` client never ends up with a black
    // screen.
    let webrtc_video = caps.webrtc && ctx.tx.has_media();
    let (clip_tx, mut clip_rx) = tokio::sync::mpsc::channel(EVENT_QUEUE);
    let clipboard_enabled = !(settings.disable_copy && settings.disable_paste);
    let connecting = async {
        let tcp_started = Instant::now();
        let stream = connect_tcp(&settings.hostname, settings.port, settings.timeout_secs).await?;
        tracing::info!(
            elapsed_ms = tcp_started.elapsed().as_millis(),
            "RDP TCP connection successful."
        );
        establish(
            &settings,
            stream,
            caps.optimal_width,
            caps.optimal_height,
            clipboard_enabled.then_some(clip_tx),
        )
        .await
    };
    let (mut framed, result) = tokio::select! {
        _ = ctx.tx.cancelled() => return Ok(()),
        result = tokio::time::timeout(Duration::from_secs(settings.timeout_secs), connecting) =>
            result.map_err(|_| SessionError::plugin(Status::UpstreamTimeout, "RDP handshake timed out."))??,
    };
    tracing::info!(
        "RDP session established ({}x{}).",
        result.desktop_size.width,
        result.desktop_size.height
    );

    let factory = result.activation_factory.clone();
    let (io_channel_id, user_channel_id) = (result.io_channel_id, result.user_channel_id);
    let (width, height) = (result.desktop_size.width, result.desktop_size.height);
    let mut image = Image::new(width, height)?;
    let mut stage: ActiveStage = ActiveStageBuilder {
        static_channels: result.static_channels,
        user_channel_id: result.user_channel_id,
        io_channel_id: result.io_channel_id,
        message_channel_id: result.message_channel_id,
        share_id: result.share_id,
        compression_type: None,
        enable_server_pointer: result.enable_server_pointer,
        pointer_software_rendering: result.pointer_software_rendering,
    }
    .build();

    let mut display = Display::new(u32::from(width), u32::from(height));
    // Only take the lossy JPEG path when the client announced image/jpeg in
    // its handshake; everything else stays lossless PNG.
    display.set_jpeg_enabled(caps.supports_jpeg());
    // H.264 delivery state (webrtc_video only); rebuilt on geometry changes.
    let mut video: Option<VideoPipeline> = None;
    let mut input = Database::new();
    let mut buttons: u32 = 0;
    let mut dirty = true;
    // First graphics update from the server: logged once, it separates the
    // server-side session/logon time from the client-side handshake time.
    let mut first_graphics: Option<Instant> = None;
    let mut last_frame: Option<Instant> = None;
    let mut tail = SyncTail::new();
    let mut pacer = FramePacer::new();
    let mut heartbeat = tokio::time::interval_at(Instant::now() + HEARTBEAT, HEARTBEAT);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut pending: Vec<ironrdp_pdu::geometry::InclusiveRectangle> = vec![];
    let mut desktop = (width, height);
    let mut local_clipboard: Option<String> = None;
    let mut clip_stream: u32 = 0x4000_0000;
    let mut resize: Option<((u32, u32), Instant)> = None;

    // The Guacamole client leaves WAITING only upon the first `sync`. On the
    // WebRTC media path the classic flush cadence never runs (frames go to the
    // media channel), so without this the client would sit in WAITING until the
    // 5 s heartbeat — the browser's WebRTC attempt, and with it the first
    // screen, would start seconds late. Commit one sync immediately after
    // establishment, like an early heartbeat.
    ctx.tx.sync().await?;
    tail.note_sync(Instant::now());
    tracing::debug!("RDP initial sync committed.");

    loop {
        let resize_due = async {
            match resize {
                Some((_, t)) => tokio::time::sleep_until(t).await,
                None => std::future::pending().await,
            }
        };
        let next_frame = match (dirty, last_frame) {
            (true, Some(t)) => Some(t + pacer.interval()),
            (true, None) => Some(Instant::now()),
            _ => None,
        };
        let frame_due = async {
            match next_frame {
                Some(t) => tokio::time::sleep_until(t).await,
                None => std::future::pending().await,
            }
        };
        // The tail deadline is a snapshot: the select branches below mutate the
        // tracker while this future is being polled.
        let tail_at = tail.deadline();
        let tail_due = async {
            match tail_at {
                Some(t) => tokio::time::sleep_until(t).await,
                None => std::future::pending().await,
            }
        };

        tokio::select! {
            biased;
            _ = ctx.tx.cancelled() => {
                graceful_shutdown(&mut stage, &mut framed).await;
                return Ok(());
            }
            // The tail is polled before client input on purpose: a sustained
            // input burst keeps `ctx.events` continuously ready (RDP input also
            // `continue`s past ignored events), and in a biased select that
            // would otherwise starve the tail branch, so a due tail frame could
            // wait indefinitely for the heartbeat. Only cancellation outranks it.
            _ = tail_due => {
                // The remote went silent with flushed-but-uncommitted frames:
                // the cadence will not come on its own, so commit the tail now
                // instead of waiting for the heartbeat. The sync carries no
                // lag check — it must not queue behind an ack wait. A client
                // already at the inflight limit is not keeping up: defer to
                // the next cadence slot so the bounded ACK backpressure still
                // owns that stall and no sync leaks past the cap. The WebRTC
                // path never arms the tail (no display flush), so this branch
                // stays dormant there.
                if ctx.tx.unacked_at_least(SYNC_INFLIGHT_LIMIT) {
                    tail.defer_tail(Instant::now());
                } else {
                    ctx.tx.sync().await?;
                    tail.note_sync(Instant::now());
                }
            }
            _ = video_due(dirty, last_frame), if webrtc_video => {
                // Once due, prioritize media over always-ready input or PDUs.
                // Until then graphics updates coalesce in the decoded desktop.
                if video.is_none() {
                    // The hardware factory is lazy and non-blocking: it
                    // hands back an isolated-worker proxy (probe, encoder
                    // construction and every FFI call run off the session
                    // task under bounded timeouts; the probe is cached per
                    // process). Every failure falls back to the built-in
                    // software encoder.
                    video = Some(
                        VideoPipeline::with_preferred_encoder(
                            u32::from(image.width()),
                            u32::from(image.height()),
                            video_encoder_factory(),
                        )
                        .map_err(|e| session_error(format!("H.264 encoder setup failed: {e}")))?,
                    );
                    tracing::debug!(
                        w = image.width(),
                        h = image.height(),
                        "H.264 video pipeline (re)created at image size"
                    );
                }
                // The encode + media handoff runs under its own
                // cancellation gate: once this branch's future completed,
                // the outer select's other branches (including
                // `cancelled`) stop being polled, so an encoder whose
                // response is delayed (the hardware path's bounded
                // budgets: 3 s startup, 2 s per frame) would otherwise
                // hold the session past a cancel. On cancellation the
                // session leaves without queueing another frame on the
                // (possibly wedged) encoder.
                let handoff = async {
                    let frame = video
                        .as_mut()
                        .expect("pipeline initialized above")
                        .encode_frame(
                            image.data(),
                            usize::from(image.width()),
                            usize::from(image.height()),
                        )
                        .await
                        .map_err(|e| session_error(format!("H.264 encoding failed: {e}")))?;
                    // Await every encoded access unit in order; later
                    // P-frames may depend on it.
                    ctx.tx.send_media(Bytes::from(frame.data)).await
                };
                tokio::select! {
                    biased;
                    _ = ctx.tx.cancelled() => {
                        graceful_shutdown(&mut stage, &mut framed).await;
                        return Ok(());
                    }
                    result = handoff => result?,
                }
                last_frame = Some(Instant::now());
                dirty = false;
            }
            event = ctx.events.recv() => {
                let Some(event) = event else { return Ok(()) };
                if let InputEvent::Resize { width, height } = event {
                    // MS-RDPEDISP 2.2.2.2.1: the monitor width MUST NOT be odd
                    // (200..=8192); height has no evenness rule. IronRDP rounds an
                    // odd width down itself (logging a warning), so pre-round width
                    // here for a spec-clean request; height stays unrounded. This
                    // width/height asymmetry is intentional and spec-required.
                    let target = (width.clamp(200, crate::image::MAX_DIMENSION) & !1,
                        height.clamp(200, crate::image::MAX_DIMENSION));
                    if target.0 >= 200 && target.1 >= 200 && target != (u32::from(desktop.0), u32::from(desktop.1)) {
                        resize = Some((target, Instant::now() + RESIZE_DEBOUNCE));
                    }
                    continue;
                }
                if let InputEvent::Clipboard(text) = event {
                    if !settings.read_only && !settings.disable_paste && clipboard_enabled {
                        local_clipboard = Some(clipboard::to_remote(&text));
                        clip_call(&mut stage, &mut framed, |c| {
                            c.initiate_copy(&[ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)])
                        })
                        .await?;
                    }
                    continue;
                }
                if settings.read_only {
                    continue;
                }
                let shift_down = input.is_key_pressed(SHIFT_L) || input.is_key_pressed(SHIFT_R);
                let operations = operations_for(event, &mut buttons, shift_down);
                if operations.is_empty() {
                    continue;
                }
                let events = input.apply(operations);
                if events.is_empty() {
                    continue;
                }
                let outputs = stage
                    .process_fastpath_input(&mut image, &events)
                    .map_err(session_error)?;
                match handle_outputs(
                    outputs,
                    &mut framed,
                    (!webrtc_video).then_some(&mut pending),
                    &mut dirty,
                    run_started,
                    &mut first_graphics,
                )
                .await?
                {
                    Flow::Continue => {}
                    Flow::Terminate => return Ok(()),
                    Flow::Reactivate => {
                        let size = reactivate(&mut stage, &mut framed, &factory, io_channel_id, user_channel_id).await?;
                        image = Image::new(size.0, size.1)?;
                        display.resize(u32::from(size.0), u32::from(size.1));
                        desktop = size;
                        // Geometry changed: the H.264 pipeline is rebuilt from
                        // the new desktop size on the next frame.
                        video = None;
                        dirty = true;
                    }
                }
            }
            frame = framed.read_pdu() => {
                let (action, payload) = frame.map_err(|e| {
                    SessionError::plugin(Status::UpstreamUnavailable, format!("RDP connection lost: {e}"))
                })?;
                let received_at = framed.last_read_at();
                let outputs = stage
                    .process(&mut image, action, &payload, received_at)
                    .map_err(session_error)?;
                match handle_outputs(
                    outputs,
                    &mut framed,
                    (!webrtc_video).then_some(&mut pending),
                    &mut dirty,
                    run_started,
                    &mut first_graphics,
                )
                .await?
                {
                    Flow::Continue => {}
                    Flow::Terminate => return Ok(()),
                    Flow::Reactivate => {
                        let size = reactivate(&mut stage, &mut framed, &factory, io_channel_id, user_channel_id).await?;
                        image = Image::new(size.0, size.1)?;
                        display.resize(u32::from(size.0), u32::from(size.1));
                        desktop = size;
                        // Geometry changed: the H.264 pipeline is rebuilt from
                        // the new desktop size on the next frame.
                        video = None;
                        dirty = true;
                    }
                }
                // A server-side desktop resize (Display Control DesktopSize) makes the
                // server answer with ResetGraphics; IronRDP's graphics pipeline then
                // auto-resizes `image` to the new geometry *without* a
                // Deactivation-Reactivation sequence, so the Flow::Reactivate arm above
                // never runs for a plain resize. Resync the Guacamole display, the size
                // tracker, and the H.264 pipeline to the resized image here — otherwise
                // VideoPipeline keeps the old geometry and rejects (when the new frame is
                // larger) or letterboxes (when smaller) it, leaving a stale, unrefreshed
                // region on screen. When Reactivate did run it already set
                // desktop == image, so this check is a no-op in that case.
                let resized = (image.width(), image.height());
                if resized != desktop {
                    tracing::debug!(
                        new_w = resized.0,
                        new_h = resized.1,
                        old_w = desktop.0,
                        old_h = desktop.1,
                        "RDP desktop geometry changed via pipeline auto-resize; resyncing display + H.264 pipeline"
                    );
                    display.resize(u32::from(resized.0), u32::from(resized.1));
                    desktop = resized;
                    // Geometry changed: rebuild the H.264 pipeline at the new size.
                    video = None;
                    dirty = true;
                }
            }
            Some(clip_event) = clip_rx.recv() => {
                // 只記錄事件種類，不記錄剪貼簿內容。
                tracing::debug!(
                    "RDP clipboard event: {}",
                    match &clip_event {
                        ClipEvent::FormatListRequested => "format-list-requested",
                        ClipEvent::RemoteCopied(_) => "remote-copied",
                        ClipEvent::DataRequested(_) => "data-requested",
                        ClipEvent::RemoteText(_) => "remote-text",
                    }
                );
                match clip_event {
                    ClipEvent::FormatListRequested => {
                        let formats: &[ClipboardFormat] = if local_clipboard.is_some() {
                            &[ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)]
                        } else {
                            &[]
                        };
                        clip_call(&mut stage, &mut framed, |c| c.initiate_copy(formats)).await?;
                    }
                    ClipEvent::RemoteCopied(true) if !settings.disable_copy => {
                        clip_call(&mut stage, &mut framed, |c| {
                            c.initiate_paste(ClipboardFormatId::CF_UNICODETEXT)
                        })
                        .await?;
                    }
                    ClipEvent::RemoteCopied(_) => {}
                    ClipEvent::DataRequested(format) => {
                        let response = match (&local_clipboard, format == ClipboardFormatId::CF_UNICODETEXT) {
                            (Some(text), true) => FormatDataResponse::new_unicode_string(text),
                            _ => FormatDataResponse::new_error(),
                        };
                        clip_call(&mut stage, &mut framed, |c| c.submit_format_data(response)).await?;
                    }
                    ClipEvent::RemoteText(text) => {
                        if !settings.disable_copy {
                            send_clipboard(&ctx, clip_stream, &text).await?;
                            clip_stream += 1;
                        }
                    }
                }
            }
            _ = resize_due => {
                if let Some(((w, h), _)) = resize.take() {
                    // Diagnostic: is the Display Control Virtual Channel ready (has the
                    // server sent its capabilities PDU)? encode_resize returns None when
                    // it is not — which is what happens against servers that do not
                    // support Display Control (e.g. xrdp), leaving the desktop un-resized
                    // and the client letterboxed at the initial ratio.
                    let dc_ready = stage.display_control_capabilities().is_some();
                    match stage.encode_resize(w, h, None, None) {
                        Some(Ok(frame)) => {
                            tracing::debug!(dc_ready, "requesting RDP desktop resize to {w}x{h}");
                            framed.write_all(&frame).await.map_err(|e| {
                                SessionError::plugin(Status::UpstreamUnavailable, format!("RDP write failed: {e}"))
                            })?;
                        }
                        // The Display Control channel is still opening; try again shortly.
                        None => {
                            tracing::debug!(dc_ready, w, h, "RDP resize DEFERRED: encode_resize returned None — Display Control channel not ready (server sent no capabilities PDU); retrying");
                            resize = Some(((w, h), Instant::now() + RESIZE_RETRY));
                        }
                        Some(Err(e)) => tracing::warn!("RDP resize request failed: {e}"),
                    }
                }
            }
            _ = heartbeat.tick() => {
                ctx.tx.sync().await?;
                // The heartbeat sync commits whatever was still in flight; the
                // cadence and tail clocks restart here like any other sync.
                tail.note_sync(Instant::now());
            }
            _ = frame_due, if !webrtc_video => {
                paint(
                    &mut display,
                    image.data(),
                    usize::from(image.width()),
                    usize::from(image.height()),
                    &mut pending,
                );
                if ctx.tx.flush_display(&mut display).await? {
                    last_frame = Some(Instant::now());
                    // Sync on a cadence instead of every frame: the frames in
                    // between stay in flight, so only the sync pays the ack round
                    // trip. The lag valve rides the same cadence.
                    if tail.due_sync(Instant::now()) {
                        ctx.tx.sync().await?;
                        tail.note_sync(Instant::now());
                        // The lag valve's outcome is the pacer's congestion
                        // signal: waiting means the client is falling behind,
                        // so the flush spacing grows; clear checks shrink it
                        // back. If the session is already tearing down
                        // (client gone), wait_lag errors — treat that as
                        // congested; the loop's cancelled branch ends the
                        // session on the next iteration either way.
                        let waited = tokio::select! {
                            r = ctx.tx.wait_lag(SYNC_INFLIGHT_LIMIT) => r.unwrap_or(true),
                            _ = tokio::time::sleep(LAG_GIVE_UP) => {
                                tracing::warn!(
                                    "client did not acknowledge frames for {LAG_GIVE_UP:?}; continuing"
                                );
                                true
                            }
                        };
                        pacer.note_lag_check(waited);
                    } else {
                        // This flush stays in flight without a committed
                        // boundary. Arm the tail deadline (the next cadence
                        // slot) so a remote that goes silent cannot leave the
                        // frame uncommitted until the heartbeat; later flushes
                        // in the same window do not push it back.
                        tail.note_unsynced_flush(Instant::now());
                    }
                }
                dirty = false;
            }
        }
    }
}

/// Run a CLIPRDR operation and write the resulting channel frame to the server.
async fn clip_call(
    stage: &mut ActiveStage,
    framed: &mut Framed,
    operation: impl FnOnce(
        &mut CliprdrClient,
    ) -> ironrdp_pdu::PduResult<CliprdrSvcMessages<ironrdp_cliprdr::Client>>,
) -> Result<(), SessionError> {
    let Some(channel) = stage.get_svc_processor_mut::<CliprdrClient>() else {
        tracing::debug!("RDP clipboard channel is not available; operation skipped");
        return Ok(());
    };
    let messages = operation(channel).map_err(session_error)?;
    let frame = stage
        .process_svc_processor_messages(messages)
        .map_err(session_error)?;
    framed.write_all(&frame).await.map_err(|e| {
        SessionError::plugin(
            Status::UpstreamUnavailable,
            format!("RDP write failed: {e}"),
        )
    })
}

/// Send remote clipboard text to the Guacamole client (3-byte aligned chunks keep base64 unpadded).
async fn send_clipboard(ctx: &SessionCtx, stream: u32, text: &str) -> Result<(), SessionError> {
    let id = stream.to_string();
    ctx.tx
        .send(Instruction::new(
            "clipboard",
            [id.clone(), "text/plain".into()],
        ))
        .await?;
    for chunk in text.as_bytes().chunks(3072) {
        let b64 = base64::engine::general_purpose::STANDARD.encode(chunk);
        ctx.tx
            .send(Instruction::new("blob", [id.clone(), b64]))
            .await?;
    }
    ctx.tx.send(Instruction::new("end", [id])).await
}

enum Flow {
    Continue,
    Terminate,
    Reactivate,
}

/// Deactivation-Reactivation Sequence: renegotiate capabilities after a server-side resize.
async fn reactivate(
    stage: &mut ActiveStage,
    framed: &mut Framed,
    factory: &ConnectionActivationFactory,
    io_channel_id: u16,
    user_channel_id: u16,
) -> Result<(u16, u16), SessionError> {
    let mut sequence: ConnectionActivationSequence = factory.create();
    let mut buf = ironrdp_core::WriteBuf::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        tokio::time::timeout_at(
            deadline,
            single_sequence_step(framed, &mut sequence, &mut buf),
        )
        .await
        .map_err(|_| SessionError::plugin(Status::UpstreamTimeout, "RDP reactivation timed out."))?
        .map_err(session_error)?;
        if let ConnectionActivationState::Finalized {
            desktop_size,
            share_id,
            static_channel_chunk_size,
            enable_server_pointer,
            pointer_software_rendering,
            ..
        } = sequence.connection_activation_state()
        {
            if !stage.reactivate(
                io_channel_id,
                user_channel_id,
                share_id,
                enable_server_pointer,
                pointer_software_rendering,
                static_channel_chunk_size,
            ) {
                return Err(session_error("invalid virtual channel chunk size"));
            }
            tracing::info!(
                "RDP desktop is now {}x{}",
                desktop_size.width,
                desktop_size.height
            );
            return Ok((desktop_size.width, desktop_size.height));
        }
    }
}

/// Writes response frames to the server and reports whether the session continues.
async fn handle_outputs(
    outputs: Vec<ActiveStageOutput>,
    framed: &mut Framed,
    mut pending: Option<&mut Vec<ironrdp_pdu::geometry::InclusiveRectangle>>,
    dirty: &mut bool,
    run_started: Instant,
    first_graphics: &mut Option<Instant>,
) -> Result<Flow, SessionError> {
    for output in outputs {
        match output {
            ActiveStageOutput::ResponseFrame(frame) => {
                framed.write_all(&frame).await.map_err(|e| {
                    SessionError::plugin(
                        Status::UpstreamUnavailable,
                        format!("RDP write failed: {e}"),
                    )
                })?;
            }
            ActiveStageOutput::GraphicsUpdate(rect) => {
                if first_graphics.is_none() {
                    let now = Instant::now();
                    *first_graphics = Some(now);
                    tracing::info!(
                        since_session_start_ms = (now - run_started).as_millis(),
                        "RDP first graphics update received"
                    );
                }
                *dirty = true;
                // Only the classic path needs rectangles; media samples the full desktop.
                if let Some(pending) = &mut pending {
                    pending.push(rect);
                }
            }
            ActiveStageOutput::Terminate(reason) => {
                tracing::info!("RDP server ended the session: {reason}");
                return Ok(Flow::Terminate);
            }
            ActiveStageOutput::DeactivateAll => return Ok(Flow::Reactivate),
            _ => {}
        }
    }
    Ok(Flow::Continue)
}

async fn graceful_shutdown(stage: &mut ActiveStage, framed: &mut Framed) {
    if let Ok(outputs) = stage.graceful_shutdown() {
        for output in outputs {
            if let ActiveStageOutput::ResponseFrame(frame) = output {
                let _ = framed.write_all(&frame).await;
            }
        }
    }
}

/// Copy updated rectangles from the decoded RGBA desktop into the Guacamole
/// framebuffer. `data` is the full decoded desktop (RGBA, stride `iw * 4`);
/// every rectangle is read from its own position in the source, so a rectangle
/// that does not start at the left edge must not read from column 0.
fn paint(
    display: &mut Display,
    data: &[u8],
    iw: usize,
    ih: usize,
    pending: &mut Vec<ironrdp_pdu::geometry::InclusiveRectangle>,
) {
    for rect in pending.drain(..) {
        let (x0, y0) = (usize::from(rect.left), usize::from(rect.top));
        let (x1, y1) = (
            (usize::from(rect.right) + 1).min(iw),
            (usize::from(rect.bottom) + 1).min(ih),
        );
        if x0 >= x1 || y0 >= y1 {
            continue;
        }
        for y in y0..y1 {
            let row = y * iw * 4;
            // One memcpy per row instead of one framebuffer write per pixel;
            // the source slice starts at this row's x0 column, and
            // put_row_raw forces alpha to 255, matching the old RGB+255 write.
            if let Some(src) = data.get(row + x0 * 4..row + x1 * 4) {
                display.put_row_raw(x0 as u32, y as u32, src);
            }
        }
        display.mark_dirty(guac_display::Rect::new(
            x0 as i32,
            y0 as i32,
            (x1 - x0) as u32,
            (y1 - y0) as u32,
        ));
    }
}

const SHIFT_L: Scancode = Scancode::from_u8(false, 0x2a);
const SHIFT_R: Scancode = Scancode::from_u8(false, 0x36);

fn operations_for(event: InputEvent, buttons: &mut u32, shift_down: bool) -> Vec<Operation> {
    match event {
        InputEvent::Key { keysym, pressed } => match keymap::map(keysym) {
            Some(Key::Scan(code)) if pressed => {
                // Clients that send a shifted symbol without a Shift key event (on-screen
                // keyboards, scripted input) still get the right character.
                if keymap::needs_shift(keysym) && !shift_down {
                    vec![
                        Operation::KeyPressed(SHIFT_L),
                        Operation::KeyPressed(code),
                        Operation::KeyReleased(code),
                        Operation::KeyReleased(SHIFT_L),
                    ]
                } else {
                    vec![Operation::KeyPressed(code)]
                }
            }
            Some(Key::Scan(code)) => vec![Operation::KeyReleased(code)],
            Some(Key::Unicode(c)) => vec![if pressed {
                Operation::UnicodeKeyPressed(c)
            } else {
                Operation::UnicodeKeyReleased(c)
            }],
            None => vec![],
        },
        InputEvent::Mouse { x, y, mask } => {
            let mut ops = vec![Operation::MouseMove(MousePosition {
                x: x.clamp(0, i32::from(u16::MAX)) as u16,
                y: y.clamp(0, i32::from(u16::MAX)) as u16,
            })];
            let changed = *buttons ^ mask;
            for (bit, button) in [
                (1, MouseButton::Left),
                (2, MouseButton::Middle),
                (4, MouseButton::Right),
            ] {
                if changed & bit != 0 {
                    ops.push(if mask & bit != 0 {
                        Operation::MouseButtonPressed(button)
                    } else {
                        Operation::MouseButtonReleased(button)
                    });
                }
            }
            // Wheel "buttons" fire on the press edge only.
            for (bit, units) in [(8, 120i16), (16, -120i16)] {
                if changed & bit != 0 && mask & bit != 0 {
                    ops.push(Operation::WheelRotations(WheelRotations {
                        is_vertical: true,
                        rotation_units: units,
                    }));
                }
            }
            *buttons = mask;
            ops
        }
        // VNC transport scaling is meaningless here; ignored like the other
        // non-input events (a client that never opted in never sends it).
        InputEvent::Resize { .. }
        | InputEvent::Clipboard(_)
        | InputEvent::Scale { .. }
        | InputEvent::Geometry { .. }
        | InputEvent::Bandwidth { .. } => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn media_frame_is_due_only_when_dirty_and_paced() {
        use std::future::Future;
        use std::task::{Context, Waker};

        let due = |dirty, last| {
            std::pin::pin!(video_due(dirty, last))
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_ready()
        };
        assert!(due(true, None));
        let last = Instant::now();
        tokio::time::advance(VIDEO_INTERVAL - Duration::from_millis(1)).await;
        assert!(!due(true, Some(last)));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(due(true, Some(last)));
        assert!(!due(false, Some(last)));
    }

    /// Source pixel (x, y) is `[x, y, 0x30, 0xff]`: the red channel encodes the
    /// source column, so any horizontal shift of a copied row is visible.
    fn source(iw: usize, ih: usize) -> Vec<u8> {
        let mut data = Vec::with_capacity(iw * ih * 4);
        for y in 0..ih {
            for x in 0..iw {
                data.extend_from_slice(&[x as u8, y as u8, 0x30, 0xff]);
            }
        }
        data
    }

    fn rect(
        left: u16,
        top: u16,
        right: u16,
        bottom: u16,
    ) -> ironrdp_pdu::geometry::InclusiveRectangle {
        ironrdp_pdu::geometry::InclusiveRectangle {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn paint_reads_each_rectangle_from_its_own_source_columns() {
        const IW: usize = 32;
        const IH: usize = 8;
        let src = source(IW, IH);
        let mut display = Display::new(IW as u32, IH as u32);
        let mut pending = vec![
            // A rectangle that does not start at the left edge: reading the row
            // from column 0 instead of x0 would shift every pixel of it.
            rect(10, 2, 21, 5),
            // The left-edge rectangle keeps working unchanged.
            rect(0, 0, 7, 1),
            // A rectangle past the right/bottom edge clamps to the image size.
            rect(24, 6, IW as u16 + 8, IH as u16 + 8),
        ];
        paint(&mut display, &src, IW, IH, &mut pending);
        assert!(pending.is_empty(), "rectangles must be drained");
        let fb = display.framebuffer();
        for y in 0..IH {
            for x in 0..IW {
                let o = (y * IW + x) * 4;
                let covered = ((10..=21).contains(&x) && (2..=5).contains(&y))
                    || ((0..=7).contains(&x) && (0..=1).contains(&y))
                    || (x >= 24 && y >= 6);
                if covered {
                    assert_eq!(
                        &fb[o..o + 4],
                        &[x as u8, y as u8, 0x30, 255],
                        "pixel ({x},{y}) did not come from source column {x}"
                    );
                } else {
                    assert_eq!(
                        &fb[o..o + 4],
                        &[0, 0, 0, 0],
                        "pixel ({x},{y}) outside every rectangle must stay untouched"
                    );
                }
            }
        }
    }
}
