use crate::{auth, ApiError, App};
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket},
        Json, Path, Query, State, WebSocketUpgrade,
    },
    http::{HeaderMap, StatusCode},
    response::Response,
};
use futures_util::SinkExt;
use guac_protocol::{Instruction, Parser, MAX_BINARY_FRAME_BYTES};
use guac_session::{InstructionReader, SessionInput};
use rtc::peer_connection::sdp::RTCSessionDescription;
use serde::Deserialize;
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf},
    net::TcpStream,
};

trait Pipe: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Pipe for T {}
type BackendStream = Box<dyn Pipe>;

/// Memory bound of one in-process tunnel pipe in each direction.
const PIPE_BYTES: usize = 64 * 1024;

async fn open_stream(
    link: &crate::BackendLink,
    media: Option<tokio::sync::mpsc::Sender<bytes::Bytes>>,
) -> Result<BackendStream, String> {
    match link {
        crate::BackendLink::Tcp(address) => {
            let stream = TcpStream::connect(address)
                .await
                .map_err(|e| e.to_string())?;
            stream.set_nodelay(true).map_err(|e| e.to_string())?;
            // A TCP daemon has no in-process media channel to hand over; the
            // sender (if any) is simply dropped, so the daemon-side plugin
            // sees `has_media() == false` and keeps the classic display path.
            Ok(Box::new(stream))
        }
        crate::BackendLink::Memory(sender) => {
            let (ours, theirs) = tokio::io::duplex(PIPE_BYTES);
            // Phase 3 Stage 0d: when the session opened with `?webrtc=1` the
            // tunnel created the H.264 media channel and passes its sender
            // here (replacing Stage 0c's `None`); the web side keeps the
            // receiver in the media registry and pumps it into the RtcSession.
            sender
                .send((theirs, "web".to_string(), media))
                .await
                .map_err(|_| "daemon is not running".to_string())?;
            Ok(Box::new(ours))
        }
    }
}

#[derive(Deserialize, Clone, Copy)]
pub struct Size {
    #[serde(default = "width")]
    width: u32,
    #[serde(default = "height")]
    height: u32,
    #[serde(default = "dpi")]
    dpi: u32,
    /// `?binary=1` opts the browser into the binary frame channel: image
    /// bands arrive as WebSocket binary messages (raw PNG/JPEG bytes)
    /// instead of `img`/`blob`/`end` text instructions. Any other value
    /// (or absence) keeps the text channel, which every client understands.
    #[serde(default)]
    binary: Option<u8>,
    /// `?webrtc=1` opts the browser into the H.264 WebRTC media path
    /// (Phase 3 Stage 0c): the handshake announces the `webrtc` capability so
    /// the daemon-side plugin may deliver encoded access units over the media
    /// channel instead of Guacamole image instructions. Any other value (or
    /// absence) keeps the classic display path.
    #[serde(default)]
    webrtc: Option<u8>,
}
fn width() -> u32 {
    1024
}
fn height() -> u32 {
    768
}
fn dpi() -> u32 {
    96
}

impl Size {
    fn wants_binary(&self) -> bool {
        self.binary == Some(1)
    }

    fn wants_webrtc(&self) -> bool {
        self.webrtc == Some(1)
    }
}

pub async fn upgrade(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    Query(size): Query<Size>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let (expires, cancel) = app.auth.authorize(&headers).await?;
    auth::same_origin(&headers)?;
    let connection = app
        .store
        .get(&id)
        .await
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "找不到連線"))?;
    // The server-side WebRTC switch (CRACAMOLE_WEBRTC) is a hard gate: when
    // it is off, `?webrtc=1` is ignored — no media channel and no `webrtc`
    // handshake instruction — so even a stale client that still sends it gets
    // the classic display path (never a black screen). The browser-side gate
    // (web/js/session/webrtc-gate.js) keeps a current browser from asking in
    // the first place.
    let size = if !app.webrtc.enabled && size.wants_webrtc() {
        tracing::warn!("ignoring ?webrtc=1: WebRTC is disabled server-side");
        Size {
            webrtc: None,
            ..size
        }
    } else {
        size
    };
    let permit = app
        .tunnels
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "連線數已達上限"))?;

    // Phase 3 Stage 0d: a `?webrtc=1` session gets a daemon→web H.264 media
    // channel. The sender rides the `BackendLink::Memory` triple into the
    // daemon; the receiver is registered under the connection id and pumped
    // into the `RtcSession` the signaling endpoint builds. The channel is
    // created *before* the handshake so the signaling endpoint can always find
    // the entry once the browser sees the WebSocket open (and so a failed
    // handshake can drop it cleanly).
    let mut media_tx = None;
    let media_entry = if size.wants_webrtc() {
        let (tx, rx) = tokio::sync::mpsc::channel(crate::media::MEDIA_CHANNEL_CAPACITY);
        media_tx = Some(tx);
        let entry = app.media.get_or_create(&connection.id);
        entry.attach_rx(rx);
        tracing::info!("web tunnel requested WebRTC media for {}", connection.id);
        Some(entry)
    } else {
        None
    };

    // `media_tx` is moved into `connect` (consumed by `open_stream`).
    let backend = match tokio::time::timeout(
        Duration::from_secs(15),
        connect(&app.backend, &connection, size, media_tx),
    )
    .await
    {
        Ok(Ok(backend)) => backend,
        Ok(Err(error)) => {
            // Handshake failed: drop the media entry (and its receiver) so the
            // daemon never sees a half-open media path.
            if media_entry.is_some() {
                let _ = app.media.remove(&connection.id);
            }
            tracing::warn!("web tunnel handshake failed: {error}");
            return Err(ApiError::new(StatusCode::BAD_GATEWAY, "無法建立終端機連線"));
        }
        Err(_elapsed) => {
            if media_entry.is_some() {
                let _ = app.media.remove(&connection.id);
            }
            return Err(ApiError::new(
                StatusCode::GATEWAY_TIMEOUT,
                "終端機服務握手逾時",
            ));
        }
    };
    Ok(ws
        .protocols(["guacamole"])
        .read_buffer_size(8192)
        .write_buffer_size(0)
        .max_message_size(64 * 1024)
        .max_frame_size(64 * 1024)
        // tungstenite rejects a single message whose length exceeds
        // `max_write_buffer_size` *before* attempting to write it, so this
        // must be at least the largest legitimate binary frame
        // (guac-protocol's `MAX_BINARY_FRAME_BYTES`) plus a margin for the
        // WebSocket frame header. The receive limits above stay at 64 KiB:
        // the browser→server direction carries only small control text and
        // binary messages are rejected. A stalled browser is still bounded by
        // the 5-second send timeout in `send_binary`/`send`, not by this cap.
        .max_write_buffer_size(MAX_BINARY_FRAME_BYTES + 64 * 1024)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let started = std::time::Instant::now();
            tracing::info!(
                "web tunnel opened: {} ({}, {}x{})",
                connection.id,
                connection.protocol,
                size.width,
                size.height
            );
            // Phase 3 Stage 0d: start the media pump for a `?webrtc=1`
            // session. It waits for the signaling endpoint to build the
            // RtcSession before forwarding, so access units that arrive early
            // buffer in the bounded channel instead of being lost (the first
            // one is the keyframe).
            let pump = media_entry
                .as_ref()
                .map(|entry| crate::media::spawn_media_pump(Arc::clone(entry)));
            let result = bridge(socket, backend, expires, cancel, app.shutdown.clone()).await;
            // Phase 3 Stage 0d: tear the media path down when the tunnel ends
            // (AGENTS.md hard requirement — logout / session expiry / shutdown
            // must close the tunnel and its UDP resources). Removing the
            // entry, closing the peer connection and dropping the receiver
            // makes the daemon's next `send_media` report `Closed`, stopping
            // H.264 encoding and releasing the ICE/DTLS/UDP resources.
            if let Some(entry) = &media_entry {
                let _ = app.media.remove(&connection.id);
                entry.shutdown().await;
                if let Some(pump) = pump {
                    // Bound the wait: the pump exits on the cancel signal, but
                    // a wedged `send_frame` must not stall tunnel teardown.
                    let _ = tokio::time::timeout(Duration::from_secs(2), pump).await;
                }
            }
            let seconds = started.elapsed().as_secs();
            match result {
                Ok(()) => tracing::info!("web tunnel closed: {} after {seconds}s", connection.id),
                Err(error) => tracing::warn!(
                    "web tunnel failed: {} after {seconds}s: {error}",
                    connection.id
                ),
            }
        }))
}

/// Phase 3 Stage 0d signaling endpoint: `POST /api/connections/{id}/webrtc`.
///
/// The browser (Stage 0e) opens the tunnel with `?webrtc=1`, creates an
/// RTCPeerConnection offer and posts it here; this endpoint builds the
/// [`RtcSession`], answers the offer and returns the answer SDP. Non-trickle:
/// [`RtcSession::answer`] waits (bounded) for ICE gathering, so the answer
/// carries every gathered host candidate and no separate ICE-candidate
/// messages are needed. The security gate is identical to the tunnel —
/// `authorize` + `same_origin`, neither optional (AGENTS.md: must not bypass).
pub async fn webrtc_signal(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<SignalRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    tracing::info!("webrtc signal received for {id}");
    // Same auth + origin gate as the tunnel.
    app.auth.authorize(&headers).await?;
    auth::same_origin(&headers)?;
    // The server-side switch is a hard gate for signaling too: a stale
    // client that still posts an offer gets a clean rejection (its own
    // fallback reopens the session on the classic display path).
    if !app.webrtc.enabled {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "WebRTC 已由伺服器設定停用",
        ));
    }
    // The connection must exist.
    app.store
        .get(&id)
        .await
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "找不到連線"))?;
    // The media entry exists only once the tunnel opened with `?webrtc=1`.
    // Signaling without an open tunnel is rejected rather than creating an
    // entry that no tunnel-close would ever clean up (AGENTS.md lifecycle),
    // which also bounds RtcSession (UDP/ICE/DTLS) creation to active tunnels.
    let entry = app
        .media
        .get(&id)
        .ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "請先以 webrtc 模式開啟終端機連線"))?;
    // Pilot: no renegotiation. A second offer while a session exists is
    // rejected instead of leaking the first peer connection.
    if entry.rtc().is_some() {
        return Err(ApiError::new(StatusCode::CONFLICT, "WebRTC 協商已在進行中"));
    }
    // Diagnostic: log only candidate/media lines of the offer — never
    // ice-ufrag/ice-pwd (session credentials). An offer without usable
    // candidates starves the server-side ICE agent into silence; the
    // candidate lines say exactly what the browser sent.
    let offer_lines: Vec<&str> = body
        .sdp
        .lines()
        .filter(|l| {
            l.starts_with("a=candidate")
                || l.starts_with("m=")
                || l.starts_with("a=mid")
                || l.starts_with("a=setup")
        })
        .collect();
    tracing::debug!(
        count = offer_lines.len(),
        ?offer_lines,
        "webrtc offer SDP diagnostic lines"
    );
    // Parse the offer eagerly: malformed SDP is a 400 (and no peer connection
    // has been built yet, so nothing leaks).
    let offer = RTCSessionDescription::offer(body.sdp)
        .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "SDP 無效"))?;
    // Build the session and answer. The TURN relay (if the operator
    // configured one) rides along so the answer can carry relay candidates.
    let rtc = Arc::new(
        crate::rtc::RtcSession::new(app.webrtc.turn.clone())
            .await
            .map_err(|e| {
                tracing::warn!("webrtc signal: session build failed: {e}");
                ApiError::new(StatusCode::BAD_GATEWAY, "WebRTC 工作階段建立失敗")
            })?,
    );
    let answer = rtc.answer(offer).await.map_err(|e| {
        tracing::warn!("webrtc signal: answer failed: {e}");
        ApiError::new(StatusCode::BAD_GATEWAY, "WebRTC 協商失敗")
    })?;
    tracing::info!(
        "webrtc answer candidates: host={} srflx={} relay={}",
        answer.sdp.contains("typ host"),
        answer.sdp.contains("typ srflx"),
        answer.sdp.contains("typ relay")
    );
    // Diagnostic: the candidate/media lines the browser actually receives
    // (no ice-ufrag/ice-pwd).
    let answer_lines: Vec<&str> = answer
        .sdp
        .lines()
        .filter(|l| l.starts_with("a=candidate") || l.starts_with("m="))
        .collect();
    tracing::debug!(
        count = answer_lines.len(),
        ?answer_lines,
        "webrtc answer SDP diagnostic lines"
    );
    // Store the session and wake the pump. If a concurrent signal raced us to
    // the same entry, close the session we built and report the conflict.
    if entry.store_rtc(Arc::clone(&rtc)).is_err() {
        let _ = rtc.close().await;
        return Err(ApiError::new(StatusCode::CONFLICT, "WebRTC 協商已在進行中"));
    }
    Ok(Json(json!({"sdp": answer.sdp})))
}

/// Request body for the signaling endpoint: the peer's offer SDP.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignalRequest {
    sdp: String,
}

type Backend = (
    InstructionReader<ReadHalf<BackendStream>>,
    WriteHalf<BackendStream>,
    String,
);
async fn connect(
    link: &crate::BackendLink,
    connection: &crate::store::Connection,
    size: Size,
    media: Option<tokio::sync::mpsc::Sender<bytes::Bytes>>,
) -> Result<Backend, String> {
    let stream = open_stream(link, media).await?;
    let (read, mut write) = tokio::io::split(stream);
    let mut reader = InstructionReader::new(read);
    write
        .write_all(&Instruction::new("select", [&connection.protocol]).encode())
        .await
        .map_err(|e| e.to_string())?;
    let args = reader
        .read()
        .await
        .map_err(|e| e.to_string())?
        .and_then(|unit| match unit {
            SessionInput::Instruction(i) => Some(i),
            SessionInput::Binary(_) => None,
        })
        .ok_or("backend closed")?;
    if args.opcode != "args" || args.args.is_empty() {
        return Err("backend did not advertise args".into());
    }
    let mut instructions = vec![
        Instruction::new(
            "size",
            [
                size.width.clamp(1, 4096).to_string(),
                size.height.clamp(1, 4096).to_string(),
                size.dpi.clamp(48, 192).to_string(),
            ],
        ),
        Instruction::new("audio", Vec::<String>::new()),
        Instruction::new("video", Vec::<String>::new()),
        Instruction::new("image", ["image/png", "image/jpeg"]),
    ];
    if size.wants_binary() {
        // Opt the backend into the binary frame channel for this session.
        instructions.push(Instruction::new("binary", Vec::<String>::new()));
    }
    if size.wants_webrtc() {
        // Opt the backend into the H.264 WebRTC media path for this session
        // (Phase 3 Stage 0c); negotiated like `binary`, no arguments.
        instructions.push(Instruction::new("webrtc", Vec::<String>::new()));
    }
    let mut values = vec![args.args[0].clone()];
    values.extend(
        args.args[1..]
            .iter()
            .map(|name| connection.params.get(name).cloned().unwrap_or_default()),
    );
    instructions.push(Instruction::new("connect", values));
    for instruction in instructions {
        write
            .write_all(&instruction.encode())
            .await
            .map_err(|e| e.to_string())?;
    }
    let ready = reader
        .read()
        .await
        .map_err(|e| e.to_string())?
        .and_then(|unit| match unit {
            SessionInput::Instruction(i) => Some(i),
            SessionInput::Binary(_) => None,
        })
        .ok_or("backend closed before ready")?;
    if ready.opcode != "ready" || ready.args.len() != 1 {
        return Err("backend did not acknowledge connection".into());
    }
    Ok((reader, write, ready.args[0].clone()))
}

async fn send(socket: &mut WebSocket, instruction: Instruction) -> Result<(), String> {
    let text = String::from_utf8(instruction.encode()).map_err(|e| e.to_string())?;
    tokio::time::timeout(
        Duration::from_secs(5),
        socket.send(Message::Text(text.into())),
    )
    .await
    .map_err(|_| "browser write timeout".to_string())?
    .map_err(|e| e.to_string())
}

/// Send one binary image frame: the 17-byte frame header plus the raw
/// encoded bytes, as a single WebSocket binary message. The browser's
/// tunnel parses the header and draws the band; no base64 anywhere.
async fn send_binary(socket: &mut WebSocket, payload: Vec<u8>) -> Result<(), String> {
    tokio::time::timeout(
        Duration::from_secs(5),
        socket.send(Message::Binary(payload.into())),
    )
    .await
    .map_err(|_| "browser write timeout".to_string())?
    .map_err(|e| e.to_string())
}

async fn bridge(
    mut socket: WebSocket,
    (mut reader, mut writer, id): Backend,
    expires: std::time::Instant,
    cancel: tokio_util::sync::CancellationToken,
    shutdown: tokio_util::sync::CancellationToken,
) -> Result<(), String> {
    send(&mut socket, Instruction::new("", [id])).await?;
    let mut parser = Parser::new();
    let mut peer_closed = false;
    let expiry = tokio::time::sleep_until(tokio::time::Instant::from_std(expires));
    tokio::pin!(expiry);
    'bridge: loop {
        tokio::select! {
            _=cancel.cancelled()=>break,
            _=shutdown.cancelled()=>break,
            _=&mut expiry=>break,
            unit=reader.read()=>{
                let Some(unit)=unit.map_err(|e|e.to_string())? else {break};
                match unit {
                    SessionInput::Instruction(instruction)=>{
                        let closed=instruction.opcode=="disconnect";
                        send(&mut socket,instruction).await?;
                        if closed {break}
                    }
                    SessionInput::Binary(frame)=>{
                        send_binary(&mut socket, frame.encode()).await?;
                    }
                }
            }
            message=socket.recv()=>{
                let Some(message)=message else {break};
                match message.map_err(|e|e.to_string())? {
                    Message::Text(text)=>{
                        parser.feed(text.as_bytes()).map_err(|e|e.to_string())?;
                        while let Some(instruction)=parser.next_instruction() {
                            if instruction.opcode.is_empty() && instruction.args.len()==2 && instruction.args[0]=="ping" {
                                send(&mut socket,instruction).await?;
                            } else if matches!(instruction.opcode.as_str(),"key"|"mouse"|"size"|"clipboard"|"blob"|"end"|"sync"|"ack"|"nop"|"disconnect") {
                                tokio::time::timeout(Duration::from_secs(5),writer.write_all(&instruction.encode())).await
                                    .map_err(|_|"backend write timeout".to_string())?.map_err(|e|e.to_string())?;
                                if instruction.opcode == "disconnect" { break 'bridge; }
                            } else {return Err("unsupported browser instruction".into())}
                        }
                    }
                    Message::Close(_)=>{
                        // Tungstenite 自動排入回覆，必須 flush 才能完成關閉交握。
                        socket.flush().await.map_err(|e|e.to_string())?;
                        peer_closed = true;
                        break
                    },
                    Message::Ping(bytes)=>{socket.send(Message::Pong(bytes)).await.map_err(|e|e.to_string())?;}
                    Message::Pong(_)=>{},
                    Message::Binary(_)=>return Err("binary messages are unsupported".into()),
                }
            }
        }
    }
    let _ = writer.shutdown().await;
    if !peer_closed
        && socket
            .send(Message::Close(Some(CloseFrame {
                code: 1000,
                reason: "".into(),
            })))
            .await
            .is_ok()
    {
        // Wait for the peer's close reply before dropping the TCP stream. The client
        // may have sent its close frame immediately after the disconnect instruction.
        let _ = tokio::time::timeout(Duration::from_secs(1), async {
            while let Some(message) = socket.recv().await {
                match message {
                    Ok(Message::Close(_)) | Err(_) => break,
                    _ => {}
                }
            }
        })
        .await;
    }
    Ok(())
}
