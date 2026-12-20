use crate::{auth, ApiError, App};
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket},
        Path, Query, State, WebSocketUpgrade,
    },
    http::{HeaderMap, StatusCode},
    response::Response,
};
use futures_util::SinkExt;
use guac_protocol::{Instruction, Parser, MAX_BINARY_FRAME_BYTES};
use guac_session::{InstructionReader, SessionInput};
use serde::Deserialize;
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

async fn open_stream(link: &crate::BackendLink) -> Result<BackendStream, String> {
    match link {
        crate::BackendLink::Tcp(address) => {
            let stream = TcpStream::connect(address)
                .await
                .map_err(|e| e.to_string())?;
            stream.set_nodelay(true).map_err(|e| e.to_string())?;
            Ok(Box::new(stream))
        }
        crate::BackendLink::Memory(sender) => {
            let (ours, theirs) = tokio::io::duplex(PIPE_BYTES);
            // Phase 3 Stage 0c: no media channel yet — the RtcSession that
            // would consume it is established in Stage 0d, which will create
            // the mpsc here and pass the sender instead of `None`.
            sender
                .send((theirs, "web".to_string(), None))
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
    let permit = app
        .tunnels
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "連線數已達上限"))?;
    let backend = tokio::time::timeout(
        Duration::from_secs(15),
        connect(&app.backend, &connection, size),
    )
    .await
    .map_err(|_| ApiError::new(StatusCode::GATEWAY_TIMEOUT, "終端機服務握手逾時"))?
    .map_err(|e| {
        tracing::warn!("web tunnel handshake failed: {e}");
        ApiError::new(StatusCode::BAD_GATEWAY, "無法建立終端機連線")
    })?;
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
            let result = bridge(socket, backend, expires, cancel, app.shutdown.clone()).await;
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

type Backend = (
    InstructionReader<ReadHalf<BackendStream>>,
    WriteHalf<BackendStream>,
    String,
);
async fn connect(
    link: &crate::BackendLink,
    connection: &crate::store::Connection,
    size: Size,
) -> Result<Backend, String> {
    let stream = open_stream(link).await?;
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
