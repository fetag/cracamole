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
    connect_tcp, FramePacer, InputEvent, SessionCtx, SessionError, Status, LAG_GIVE_UP,
    SYNC_INFLIGHT_LIMIT, SYNC_INTERVAL,
};
use ironrdp_cliprdr::pdu::{ClipboardFormat, ClipboardFormatId, FormatDataResponse};
use ironrdp_cliprdr::{CliprdrClient, CliprdrSvcMessages};
use ironrdp_connector::connection_activation::{
    ConnectionActivationFactory, ConnectionActivationSequence, ConnectionActivationState,
};
use ironrdp_input::{Database, MouseButton, MousePosition, Operation, Scancode, WheelRotations};
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput};
use ironrdp_tokio::{single_sequence_step, FramedWrite};
use proto_media::{EncodedFrame, MediaError, OpenH264Encoder, VideoEncoder};
use std::time::Duration;
use tokio::time::Instant;

/// Idle heartbeat: keep the tunnel alive (and prove liveness to the client)
/// even while the desktop is static.
const HEARTBEAT: Duration = Duration::from_secs(5);
/// Window resizes are coalesced: the desktop is resized once the browser size settles.
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(300);
const RESIZE_RETRY: Duration = Duration::from_millis(500);
/// Pending clipboard events. Further events are dropped, so a hostile server cannot grow memory.
const EVENT_QUEUE: usize = 8;

fn session_error(e: impl std::fmt::Display) -> SessionError {
    SessionError::plugin(Status::UpstreamError, format!("RDP session error: {e}"))
}

/// H.264 delivery state for the WebRTC media path (Phase 3 Stage 0c): the
/// encoder plus the even-dimensioned RGBA scratch buffer the encoder
/// consumes. Rebuilt whenever the desktop geometry changes, so the encoder
/// and the scratch always agree on dimensions.
struct VideoPipeline {
    encoder: OpenH264Encoder,
    /// `width * height * 4` bytes, zero-filled once at construction: the
    /// padding column/row beyond the real desktop stays black for the
    /// lifetime of the pipeline (no per-frame re-allocation).
    padded: Vec<u8>,
    /// Encoder geometry (both even), fixed at construction.
    width: usize,
    height: usize,
    /// The first frame after (re)construction is forced to be a keyframe so a
    /// fresh WebRTC receiver can resynchronize immediately. Later keyframes
    /// wait for PLI/FIR (Stage 1) or the encoder's own intra-period ceiling.
    need_keyframe: bool,
}

impl VideoPipeline {
    /// Builds a pipeline for a `width`x`height` desktop. I420 requires even
    /// dimensions; odd RDP geometries are rounded up and the extra column and
    /// row are padded with black (zero) pixels. Browsers crop the padding in
    /// Stage 2.
    fn new(width: u32, height: u32) -> Result<Self, MediaError> {
        let width = width.next_multiple_of(2) as usize;
        let height = height.next_multiple_of(2) as usize;
        if width == 0 || height == 0 {
            return Err(MediaError::InvalidDimensions(0, 0));
        }
        Ok(Self {
            encoder: OpenH264Encoder::new(width as u32, height as u32)?,
            padded: vec![0; width * height * 4],
            width,
            height,
            need_keyframe: true,
        })
    }

    /// Encodes one full-desktop RGBA frame (`iw * ih * 4` bytes, row stride
    /// `iw * 4`) into an H.264 Annex-B access unit.
    fn encode_frame(
        &mut self,
        rgba: &[u8],
        iw: usize,
        ih: usize,
    ) -> Result<EncodedFrame, MediaError> {
        if rgba.len() != iw * ih * 4 || iw > self.width || ih > self.height {
            return Err(MediaError::BufferLengthMismatch {
                got: rgba.len(),
                expected: self.width * self.height * 4,
            });
        }
        let src_row = iw * 4;
        let dst_row = self.width * 4;
        for y in 0..ih {
            // Copy the real pixels row by row; the padding column and any
            // padding rows keep their zero (black) fill.
            self.padded[y * dst_row..y * dst_row + src_row]
                .copy_from_slice(&rgba[y * src_row..(y + 1) * src_row]);
        }
        let frame = self.encoder.encode(&self.padded, self.need_keyframe)?;
        self.need_keyframe = false;
        Ok(frame)
    }
}

pub async fn run_rdp(mut ctx: SessionCtx, settings: RdpSettings) -> Result<(), SessionError> {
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
        let stream = connect_tcp(&settings.hostname, settings.port, settings.timeout_secs).await?;
        tracing::info!("RDP TCP connection successful.");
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
    let mut last_frame: Option<Instant> = None;
    let mut last_sync: Option<Instant> = None;
    let mut pacer = FramePacer::new();
    let mut heartbeat = tokio::time::interval_at(Instant::now() + HEARTBEAT, HEARTBEAT);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut pending: Vec<ironrdp_pdu::geometry::InclusiveRectangle> = vec![];
    let mut desktop = (width, height);
    let mut local_clipboard: Option<String> = None;
    let mut clip_stream: u32 = 0x4000_0000;
    let mut resize: Option<((u32, u32), Instant)> = None;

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

        tokio::select! {
            biased;
            _ = ctx.tx.cancelled() => {
                graceful_shutdown(&mut stage, &mut framed).await;
                return Ok(());
            }
            event = ctx.events.recv() => {
                let Some(event) = event else { return Ok(()) };
                if let InputEvent::Resize { width, height } = event {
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
                match handle_outputs(outputs, &mut framed, &mut pending).await? {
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
                dirty |= !pending.is_empty();
            }
            frame = framed.read_pdu() => {
                let (action, payload) = frame.map_err(|e| {
                    SessionError::plugin(Status::UpstreamUnavailable, format!("RDP connection lost: {e}"))
                })?;
                let received_at = framed.last_read_at();
                let outputs = stage
                    .process(&mut image, action, &payload, received_at)
                    .map_err(session_error)?;
                match handle_outputs(outputs, &mut framed, &mut pending).await? {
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
                dirty |= !pending.is_empty();
            }
            Some(clip_event) = clip_rx.recv() => {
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
                    match stage.encode_resize(w, h, None, None) {
                        Some(Ok(frame)) => {
                            tracing::debug!("requesting RDP desktop resize to {w}x{h}");
                            framed.write_all(&frame).await.map_err(|e| {
                                SessionError::plugin(Status::UpstreamUnavailable, format!("RDP write failed: {e}"))
                            })?;
                        }
                        // The Display Control channel is still opening; try again shortly.
                        None => resize = Some(((w, h), Instant::now() + RESIZE_RETRY)),
                        Some(Err(e)) => tracing::warn!("RDP resize request failed: {e}"),
                    }
                }
            }
            _ = heartbeat.tick() => {
                ctx.tx.sync().await?;
            }
            _ = frame_due => {
                if webrtc_video {
                    // Phase 3 Stage 0c: the client announced WebRTC and the
                    // session has a media channel, so the decoded full desktop
                    // goes out as H.264 Annex-B access units — no Guacamole
                    // image instructions on this path. The dirty rectangles
                    // exist only for the display flush; drop them so they
                    // cannot accumulate.
                    pending.clear();
                    if video.is_none() {
                        video = Some(
                            VideoPipeline::new(u32::from(image.width()), u32::from(image.height()))
                                .map_err(|e| {
                                    session_error(format!("H.264 encoder setup failed: {e}"))
                                })?,
                        );
                    }
                    let pipeline = video.as_mut().expect("pipeline initialized above");
                    let frame = pipeline
                        .encode_frame(
                            image.data(),
                            usize::from(image.width()),
                            usize::from(image.height()),
                        )
                        .map_err(|e| session_error(format!("H.264 encoding failed: {e}")))?;
                    ctx.tx.send_media(Bytes::from(frame.data)).await?;
                } else {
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
                        if last_sync.is_none_or(|t| t.elapsed() >= SYNC_INTERVAL) {
                            ctx.tx.sync().await?;
                            last_sync = Some(Instant::now());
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
                        }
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
    pending: &mut Vec<ironrdp_pdu::geometry::InclusiveRectangle>,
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
            ActiveStageOutput::GraphicsUpdate(rect) => pending.push(rect),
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
        InputEvent::Resize { .. } | InputEvent::Clipboard(_) => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    // ---- Phase 3 Stage 0c: H.264 video pipeline ----

    use openh264::decoder::Decoder;
    use openh264::formats::YUVSource as _;

    /// Deterministic frame: a bright block centred on a dark background, so
    /// geometry and padding assertions can tell real pixels from padding.
    fn video_frame(width: usize, height: usize) -> Vec<u8> {
        let mut rgba = vec![0u8; width * height * 4];
        for y in 0..height {
            for x in 0..width {
                let i = (y * width + x) * 4;
                let inside = x >= width / 4
                    && x < (3 * width) / 4
                    && y >= height / 4
                    && y < (3 * height) / 4;
                if inside {
                    rgba[i] = 0xd2;
                    rgba[i + 1] = 0x71;
                    rgba[i + 2] = 0x19;
                }
                rgba[i + 3] = 0xff;
            }
        }
        rgba
    }

    #[test]
    fn video_pipeline_rounds_odd_dimensions_up_and_pads_with_black() {
        // 321x241 is odd in both dimensions: I420 needs even geometry, so the
        // pipeline must encode at 322x242 and keep the extra column and row
        // black (zero) for the lifetime of the pipeline.
        let mut pipeline = VideoPipeline::new(321, 241).expect("pipeline builds");
        assert_eq!((pipeline.width, pipeline.height), (322, 242));

        let frame = video_frame(321, 241);
        let encoded = pipeline
            .encode_frame(&frame, 321, 241)
            .expect("encode succeeds");
        assert!(encoded.keyframe, "first frame must be a forced keyframe");
        assert!(!pipeline.need_keyframe, "keyframe flag must clear");

        let mut decoder = Decoder::new().expect("decoder builds");
        let image = decoder
            .decode(&encoded.data)
            .expect("decode succeeds")
            .expect("keyframe decodes immediately");
        assert_eq!(image.dimensions(), (322, 242));

        // Luma sanity, using thresholds that hold under both full-range
        // (black=0) and limited-range (black=16) conversions: the block
        // interior is bright, the background and the padding column
        // (x=321, one past the real desktop) and padding row (y=241) are
        // dark. The block ends well before the padding, so lossy encoding
        // cannot bleed into it.
        let (stride, _, _) = image.strides();
        let y = image.y();
        let luma = |x: usize, row: usize| y[row * stride + x] as i32;
        assert!(luma(160, 120) > 60, "block interior must be bright");
        assert!(
            luma(321, 120) < 40,
            "padding column must stay black, got {}",
            luma(321, 120)
        );
        assert!(
            luma(160, 241) < 40,
            "padding row must stay black, got {}",
            luma(160, 241)
        );
    }

    #[test]
    fn video_pipeline_rejects_degenerate_geometry() {
        assert!(VideoPipeline::new(0, 240).is_err());
        assert!(VideoPipeline::new(320, 0).is_err());

        let mut pipeline = VideoPipeline::new(64, 64).expect("pipeline builds");

        // A slice whose length disagrees with the declared geometry is a
        // caller bug, rejected without panicking.
        let mismatched = video_frame(8, 8); // len 8*8*4
        assert!(pipeline.encode_frame(&mismatched, 8, 9).is_err());

        // A desktop larger than the allocated geometry is rejected too.
        let oversized = vec![0u8; 65 * 64 * 4];
        assert!(pipeline.encode_frame(&oversized, 65, 64).is_err());

        // A frame smaller than the geometry is legitimate — it is padded
        // with black, exactly like an odd-dimensioned desktop.
        let tiny = video_frame(8, 8);
        assert!(pipeline.encode_frame(&tiny, 8, 8).is_ok());
    }
}
