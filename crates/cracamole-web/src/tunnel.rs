use crate::{auth, ApiError, App};
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket},
        Json, Path, Query, State, WebSocketUpgrade,
    },
    http::{HeaderMap, StatusCode},
    response::Response,
};
use futures_util::{
    future::poll_fn,
    sink::Sink,
    stream::{SplitSink, Stream, StreamExt},
    SinkExt,
};
use guac_protocol::{Instruction, Parser, MAX_BINARY_FRAME_BYTES};
use guac_session::{InstructionReader, SessionInput};
use rtc::peer_connection::sdp::RTCSessionDescription;
use serde::Deserialize;
use serde_json::json;
use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    task::{Context, Poll},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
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
    /// `?vscale=1` opts the browser into VNC transport scaling: the handshake
    /// announces the `vscale` capability so the daemon-side VNC plugin honours
    /// mid-session `vscale <mode> [w h]` control instructions. VNC-only and
    /// presence-only (like `binary`/`webrtc`); any other value (or absence)
    /// keeps the native output. RDP, terminals and old clients are untouched.
    #[serde(default)]
    vscale: Option<u8>,
    /// `?bwcap=1` opts the browser into the VNC bandwidth-cap control: the
    /// handshake announces the `bwcap` capability so the daemon-side VNC
    /// plugin honours mid-session `bwcap on|off` control instructions (the
    /// 3 Mbps data-saving mode). VNC-only and presence-only (like
    /// `vscale`); any other value (or absence) keeps the unshaped stream.
    /// RDP, terminals and old clients are untouched.
    #[serde(default)]
    bwcap: Option<u8>,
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

    fn wants_vscale(&self) -> bool {
        self.vscale == Some(1)
    }

    fn wants_bwcap(&self) -> bool {
        self.bwcap == Some(1)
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
    // Protocol-level gate (VNC direct WebSocket): web VNC sessions run on
    // the classic display path by design. A stale or saved client that still
    // sends `?webrtc=1` for a VNC connection is gated here: the parameter is
    // ignored, so no media channel and no `webrtc` handshake instruction
    // reach the daemon — the classic frames keep flowing and the client's
    // first-frame cancel is untouched. RDP is unaffected.
    //
    // The server-side WebRTC switch (CRACAMOLE_WEBRTC) is a second hard
    // gate: when it is off, `?webrtc=1` is ignored — no media channel and no
    // `webrtc` handshake instruction — so even a stale client that still
    // sends it gets the classic display path (never a black screen). The
    // browser-side gate (web/js/session/webrtc-gate.js) keeps a current
    // browser from asking in the first place.
    let size = if connection.protocol == "vnc" && size.wants_webrtc() {
        tracing::warn!("ignoring ?webrtc=1 on a VNC connection: the classic display path is used");
        Size {
            webrtc: None,
            ..size
        }
    } else if !app.webrtc.enabled && size.wants_webrtc() {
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

    let (media_tx, media_rx) = if size.wants_webrtc() {
        let (tx, rx) = tokio::sync::mpsc::channel(crate::media::MEDIA_CHANNEL_CAPACITY);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let owner = auth::token(&headers).unwrap_or_default().to_owned();

    let backend = match tokio::time::timeout(
        Duration::from_secs(15),
        connect(&app.backend, &connection, size, media_tx),
    )
    .await
    {
        Ok(Ok(backend)) => backend,
        Ok(Err(error)) => {
            tracing::warn!("web tunnel handshake failed: {error}");
            return Err(ApiError::new(StatusCode::BAD_GATEWAY, "無法建立終端機連線"));
        }
        Err(_elapsed) => {
            return Err(ApiError::new(
                StatusCode::GATEWAY_TIMEOUT,
                "終端機服務握手逾時",
            ));
        }
    };
    let tunnel_id = backend.2.clone();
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
            let media_key = media_key(&connection.id, &tunnel_id, &owner);
            let media_entry = media_rx.map(|rx| {
                let entry = app.media.get_or_create(&media_key);
                entry.attach_rx(rx);
                entry
            });
            let pump = media_entry
                .as_ref()
                .map(|entry| crate::media::spawn_media_pump(Arc::clone(entry)));
            let egress =
                if connection.protocol == "vnc" && size.wants_binary() && size.wants_bwcap() {
                    Some(Arc::new(GatewayEgressShaper::<SystemGatewayClock>::new(
                        SystemGatewayClock,
                    )))
                } else {
                    None
                };
            let result = bridge(
                socket,
                backend,
                expires,
                cancel,
                app.shutdown.clone(),
                egress,
            )
            .await;
            // Phase 3 Stage 0d: tear the media path down when the tunnel ends
            // (AGENTS.md hard requirement — logout / session expiry / shutdown
            // must close the tunnel and its UDP resources). Removing the
            // entry, closing the peer connection and dropping the receiver
            // makes the daemon's next `send_media` report `Closed`, stopping
            // H.264 encoding and releasing the ICE/DTLS/UDP resources.
            if let Some(entry) = &media_entry {
                let _ = app.media.remove(&media_key);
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
    let connection = app
        .store
        .get(&id)
        .await
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "找不到連線"))?;
    // Protocol-level gate (VNC direct WebSocket): a VNC connection never
    // creates a WebRTC media session. The tunnel gate already keeps
    // `?webrtc=1` off the VNC handshake (no media entry can exist for it),
    // so this rejects a stale client's offer before any RtcSession could be
    // built — VNC stays on the classic display path.
    if connection.protocol == "vnc" {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "VNC 連線使用傳統畫面路徑，不建立 WebRTC 媒體工作階段",
        ));
    }
    // The media entry exists only once the tunnel opened with `?webrtc=1`.
    // Signaling without an open tunnel is rejected rather than creating an
    // entry that no tunnel-close would ever clean up (AGENTS.md lifecycle),
    // which also bounds RtcSession (UDP/ICE/DTLS) creation to active tunnels.
    let key = media_key(
        &id,
        body.tunnel_id.as_deref().unwrap_or_default(),
        auth::token(&headers).unwrap_or_default(),
    );
    let entry = app
        .media
        .get(&key)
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
    let answer = match rtc.answer(offer).await {
        Ok(answer) => answer,
        Err(e) => {
            let _ = rtc.close().await;
            tracing::warn!("webrtc signal: answer failed: {e}");
            return Err(ApiError::new(StatusCode::BAD_GATEWAY, "WebRTC 協商失敗"));
        }
    };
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
    tunnel_id: Option<String>,
}

fn media_key(connection: &str, tunnel: &str, owner: &str) -> String {
    // Prefix each variable-width part so it cannot collide at a delimiter.
    format!(
        "{}:{connection}{}:{tunnel}{owner}",
        connection.len(),
        tunnel.len()
    )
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
    if size.wants_vscale() && connection.protocol == "vnc" {
        // Opt the backend into VNC transport scaling for this session; like
        // `binary`/`webrtc`, negotiated by presence with no arguments. Gated
        // on VNC so RDP, terminals and old clients never see the instruction.
        instructions.push(Instruction::new("vscale", Vec::<String>::new()));
    }
    if size.wants_bwcap() && size.wants_binary() && connection.protocol == "vnc" {
        // The 3 Mbps mode shapes image WebSocket bytes. It is available only
        // when the browser also selected the binary image channel; a
        // text-only session stays on the explicitly reserved unshaped path
        // and does not advertise `bwcap`, so it cannot receive a valid
        // toggle. The gateway enforces the same condition at its WS writer
        // boundary (below), making backend and gateway agree exactly.
        instructions.push(Instruction::new("bwcap", Vec::<String>::new()));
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

/// Gateway egress shaping constants. The value and burst match the VNC
/// session producer exactly, but this bucket belongs to the WebSocket writer:
/// it measures the framed application message actually committed to the
/// socket (17-byte binary frame header plus encoded bytes), not RFC6455,
/// TCP or TLS overhead.
pub(crate) const GATEWAY_BW_RATE_BPS: usize = 375_000;
pub(crate) const GATEWAY_BW_BURST_CAPACITY: usize = GATEWAY_BW_RATE_BPS / 4;

#[derive(Debug, Default)]
struct GatewayTokenBucket {
    tokens: f64,
    last_ms: u64,
}

impl GatewayTokenBucket {
    fn new() -> Self {
        Self {
            tokens: GATEWAY_BW_BURST_CAPACITY as f64,
            last_ms: 0,
        }
    }

    fn available(&mut self, now_ms: u64) -> usize {
        let elapsed = now_ms.saturating_sub(self.last_ms) as f64 / 1000.0;
        self.tokens = (self.tokens + elapsed * GATEWAY_BW_RATE_BPS as f64)
            .min(GATEWAY_BW_BURST_CAPACITY as f64);
        self.last_ms = now_ms;
        self.tokens.floor().max(0.0) as usize
    }

    fn consume(&mut self, n: usize, now_ms: u64) {
        let available = self.available(now_ms);
        self.tokens = (available.saturating_sub(n)) as f64;
    }

    fn wait_ms(&self, target: usize, now_ms: u64) -> u64 {
        let elapsed = now_ms.saturating_sub(self.last_ms) as f64 / 1000.0;
        let have = (self.tokens + elapsed * GATEWAY_BW_RATE_BPS as f64)
            .min(GATEWAY_BW_BURST_CAPACITY as f64);
        if have >= target as f64 {
            0
        } else {
            (((target as f64 - have) / GATEWAY_BW_RATE_BPS as f64) * 1000.0).ceil() as u64
        }
    }
}

/// One gateway-owned egress bucket per negotiated VNC binary/bwcap tunnel.
///
/// The bucket is deliberately separate from the VNC producer's bucket: the
/// gateway is the last application boundary before the WebSocket writer, and
/// it must shape the exact framed image message even when the producer sent
/// a frame before the writer saw the first `bwcap on`. Runtime enablement is
/// observed from the browser control instruction and only changes whether
/// this writer waits; it never resets or creates a second bucket. Consequently
/// a paused write does not bank extra credit, and resuming cannot combine a
/// previously consumed credit with a newly refilled credit into an extra
/// burst.
#[derive(Debug)]
pub(crate) struct GatewayEgressShaper<C = SystemGatewayClock> {
    enabled: AtomicBool,
    bucket: Mutex<GatewayTokenBucket>,
    clock: C,
}

pub(crate) trait GatewayClock: Send + Sync + 'static {
    fn now_ms(&self) -> u64;
    fn sleep_ms(&self, ms: u64) -> tokio::time::Sleep;
}

#[derive(Debug, Default)]
pub(crate) struct SystemGatewayClock;

impl GatewayClock for SystemGatewayClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }

    fn sleep_ms(&self, ms: u64) -> tokio::time::Sleep {
        tokio::time::sleep(Duration::from_millis(ms))
    }
}

impl<C: GatewayClock> GatewayEgressShaper<C> {
    pub(crate) fn new(clock: C) -> Self {
        Self {
            enabled: AtomicBool::new(false),
            bucket: Mutex::new(GatewayTokenBucket::new()),
            clock,
        }
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn available_for_test(&self) -> usize {
        let now = self.clock.now_ms();
        self.bucket.lock().unwrap().available(now)
    }

    /// Non-blocking charge attempt at the real commit boundary.
    ///
    /// This never waits: it charges the bucket only when the budget already
    /// covers `bytes`, and otherwise reports the exact wait without consuming
    /// credit. The shaping adapter ([`ShapingAdapter`]) calls this only after
    /// the real WebSocket sink's `poll_ready` is `Ready`, and immediately
    /// before the real `start_send` in the same poll — so a charge can never
    /// be decoupled from the commit by a later readiness or quota wait.
    /// `Disabled` means the bwcap toggle is off (the browser turned shaping
    /// off, or never turned it on); the adapter commits without charging.
    ///
    /// A message larger than the burst is a contract violation, not a
    /// temporary exception: the negotiated VNC saver tiles every image frame
    /// to at most 32 KiB of payload (well under the burst), so the gateway
    /// never legitimately sees a bigger framed message. The writer rejects an
    /// oversized frame before it reaches the sink; the guard here is
    /// defensive so a direct call is an explicit error, never an unbounded
    /// wait on credit the bucket cannot hold.
    pub(crate) fn try_charge(&self, bytes: usize) -> ChargeResult {
        if !self.is_enabled() {
            return ChargeResult::Disabled;
        }
        if bytes > GATEWAY_BW_BURST_CAPACITY {
            // The writer rejects oversized frames before they reach here; this
            // is a defensive guard so a direct call is an explicit error, never
            // an unbounded wait on credit the bucket cannot hold.
            return ChargeResult::Oversized;
        }
        let now = self.clock.now_ms();
        let mut bucket = self.bucket.lock().unwrap();
        let wait = bucket.wait_ms(bytes, now);
        if wait == 0 {
            bucket.consume(bytes, now);
            ChargeResult::Charged
        } else {
            ChargeResult::Insufficient(wait)
        }
    }

    /// Sleep for `ms` on the shaper's clock. The shaping adapter parks its
    /// quota wait on this so the wait and the token bucket share one time
    /// source.
    pub(crate) fn sleep_ms(&self, ms: u64) -> tokio::time::Sleep {
        self.clock.sleep_ms(ms)
    }
}

/// Outcome of a non-blocking [`GatewayEgressShaper::try_charge`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChargeResult {
    /// Budget covered the frame; credit was consumed.
    Charged,
    /// bwcap shaping is off; commit without charging.
    Disabled,
    /// Budget is short; wait `wait_ms` (without charging), then re-check the
    /// bwcap mode and sink readiness before trying again.
    Insufficient(u64),
    /// The frame exceeds the burst — a contract violation, never committed.
    Oversized,
}

/// Per-message wall-clock budget for genuine browser socket stalls (the
/// inner `poll_ready`/`poll_flush`), restoring the old per-send 5-second
/// browser I/O termination: a browser that stops draining must not hold the
/// daemon session until expiry. Quota waits and idle time never consume this
/// budget — only real socket readiness/flush stalls do.
pub(crate) const BROWSER_IO_STALL_BUDGET: Duration = Duration::from_secs(5);

/// The real-commit-boundary shaping adapter, wrapped around the browser
/// WebSocket *before* `split`, so the write half is shaped while the read half
/// (browser control) passes through untouched.
///
/// The adapter holds at most one pending message. Its `poll_flush` is the only
/// place shaping happens, and it runs the commit boundary as one synchronous
/// sequence with no `await` in between:
///
/// 1. wait for the real inner sink's `poll_ready` to be `Ready`;
/// 2. read the bwcap mode *now* and `try_charge` the framed binary length —
///    non-blocking;
/// 3. if the budget covers it (or shaping is off), `start_send` the message to
///    the real inner sink immediately, in this same poll;
/// 4. if the budget is short, park on a timer *without charging*, and on wake
///    re-check both the inner readiness and the bwcap mode before trying
///    again.
///
/// Because the charge and the real `start_send` happen in the same poll with no
/// await between them, a charge can never be decoupled from the commit by a
/// later readiness or quota wait — the defect the earlier phase machine had.
/// Only complete binary image application messages are charged (the 17-byte
/// binary frame header is part of the message); text/control messages pass
/// through unshaped. RFC6455/TCP/TLS overhead is never counted.
///
/// The inner sink is stored as `Pin<Box<S>>` so the adapter does not require
/// `S: Unpin` (the real `WebSocket` is not guaranteed `Unpin`); every other
/// field is `Unpin`, so the adapter itself is `Unpin` and its methods can take
/// `&mut self` through the pin. The quota wait sleeps on the shaper's clock, so
/// the wait and the token bucket share one time source.
///
/// **Browser I/O deadline.** A message's genuine socket stalls (inner
/// `poll_ready`/`poll_flush` parking) accumulate against a per-message
/// [`BROWSER_IO_STALL_BUDGET`]; once spent, `poll_flush` fails with the old
/// `"browser write timeout"` so the tunnel ends instead of holding the daemon
/// session. Quota waits and idle time never open a stall segment, so they never
/// consume the budget. The stall state lives in the adapter — owned by the
/// bridge's writer chain, not by the per-step `select` future — so it survives
/// branch drops and a deadline is never reset by re-entering `next_step`.
pub(crate) struct ShapingAdapter<S, C = SystemGatewayClock> {
    inner: Pin<Box<S>>,
    shaper: Option<Arc<GatewayEgressShaper<C>>>,
    /// At most one pending message, held until the real commit boundary.
    slot: Option<Message>,
    /// Pending quota wait, kept alive so its timer can wake the task.
    wait: Option<Pin<Box<tokio::time::Sleep>>>,
    /// Wall-clock budget for this message's genuine socket stalls; reset per
    /// message by `start_send` (the old per-send boundary).
    stall_budget: Duration,
    /// When the current stall segment began (wall clock); `None` when not
    /// stalled. A segment is strictly a socket-readiness/flush span: it is
    /// closed before any charging decision, so quota waits never overlap one.
    stall_since: Option<tokio::time::Instant>,
    /// Stall time accumulated for the message in the slot; compared against
    /// `stall_budget`. Reset by `start_send`.
    stall_total: Duration,
    /// Wake-up timer for the current stall segment, armed for the remaining
    /// budget. Held in the adapter so the deadline survives `select` branch
    /// drops; polled once at arming so the runtime registers it.
    stall_timer: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<S, C> ShapingAdapter<S, C> {
    pub(crate) fn new(inner: S, shaper: Option<Arc<GatewayEgressShaper<C>>>) -> Self {
        Self {
            inner: Box::pin(inner),
            shaper,
            slot: None,
            wait: None,
            stall_budget: BROWSER_IO_STALL_BUDGET,
            stall_since: None,
            stall_total: Duration::ZERO,
            stall_timer: None,
        }
    }

    /// Test-only: shorten the stall budget so the deadline tests run fast.
    /// Production always uses [`BROWSER_IO_STALL_BUDGET`] (5 s), pinned by
    /// `browser_io_stall_budget_is_five_seconds`.
    #[cfg(test)]
    pub(crate) fn with_stall_budget(mut self, budget: Duration) -> Self {
        self.stall_budget = budget;
        self
    }

    /// Open (or continue) the current socket stall segment and arm its
    /// deadline timer for the remaining per-message budget. Returns `true`
    /// when the budget is already spent (the timer fires at arming), and the
    /// caller must then fail the message with the old browser-write-timeout
    /// semantics. The timer is polled once here so the runtime registers it —
    /// an unpolled `Sleep` never fires (the same discipline as the quota wait).
    fn begin_stall(&mut self, cx: &mut Context<'_>) -> bool {
        if self.stall_since.is_none() {
            self.stall_since = Some(tokio::time::Instant::now());
        }
        if self.stall_timer.is_some() {
            // Already armed for this segment's remaining budget.
            return false;
        }
        let remaining = self.stall_budget.saturating_sub(self.stall_total);
        let mut timer = Box::pin(tokio::time::sleep(remaining));
        if timer.as_mut().poll(cx).is_ready() {
            self.stall_timer = None;
            return true;
        }
        self.stall_timer = Some(timer);
        false
    }

    /// Close the current stall segment: accumulate its wall-clock time into
    /// the per-message budget and disarm the timer. Quota waits and idle time
    /// never open a segment, so they never accumulate into the budget.
    fn end_stall(&mut self) {
        if let Some(since) = self.stall_since.take() {
            self.stall_total += since.elapsed();
        }
        self.stall_timer = None;
    }
}

impl<S, C> Stream for ShapingAdapter<S, C>
where
    S: Stream,
{
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<S::Item>> {
        let this = &mut *self;
        this.inner.as_mut().poll_next(cx)
    }
}

impl<S, C> Sink<Message> for ShapingAdapter<S, C>
where
    S: Sink<Message>,
    S::Error: std::fmt::Display,
    C: GatewayClock,
{
    type Error = String;

    fn poll_ready(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), String>> {
        let this = &mut *self;
        if this.slot.is_none() {
            Poll::Ready(Ok(()))
        } else {
            // Defensive: a message is already pending. `SplitSink` gates on
            // `poll_ready` before `start_send`, so this should not happen;
            // wait rather than drop the pending message.
            Poll::Pending
        }
    }

    fn start_send(mut self: Pin<&mut Self>, item: Message) -> Result<(), String> {
        let this = &mut *self;
        debug_assert!(
            this.slot.is_none(),
            "start_send called while a message is pending"
        );
        this.slot = Some(item);
        // Per-message stall episode: a fresh budget for this message, the
        // same boundary as the old per-send 5 s browser I/O timeout. Stall
        // state from a previous message never carries over.
        this.stall_total = Duration::ZERO;
        this.stall_since = None;
        this.stall_timer = None;
        Ok(())
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), String>> {
        let this = &mut *self;
        loop {
            // 0. Browser I/O deadline: if the armed stall timer has fired,
            //    this message has spent its genuine socket-stall budget
            //    (readiness/flush only — quota waits and idle never arm this
            //    timer). End the tunnel with the old per-send semantics.
            if let Some(timer) = this.stall_timer.as_mut() {
                if timer.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Err("browser write timeout".to_string()));
                }
            }
            // 1. Drain a pending quota wait. While it has not fired, stay
            //    pending; the timer holds the task's waker. A quota wait never
            //    opens a stall segment, so it never consumes the I/O budget.
            if let Some(wait) = this.wait.as_mut() {
                match wait.as_mut().poll(cx) {
                    Poll::Ready(()) => this.wait = None,
                    Poll::Pending => return Poll::Pending,
                }
            }
            // 2. Nothing pending: flush the inner sink so a previously
            //    committed message reaches the socket, then report its state.
            //    A stalled flush opens a stall segment.
            if this.slot.is_none() {
                return match this.inner.as_mut().poll_flush(cx) {
                    Poll::Ready(result) => {
                        this.end_stall();
                        Poll::Ready(result.map_err(|e| e.to_string()))
                    }
                    Poll::Pending => {
                        if this.begin_stall(cx) {
                            Poll::Ready(Err("browser write timeout".to_string()))
                        } else {
                            Poll::Pending
                        }
                    }
                };
            }
            // 3. Wait for the real inner readiness before any shaping decision.
            //    A stalled readiness opens a stall segment.
            match this.inner.as_mut().poll_ready(cx) {
                Poll::Ready(Ok(())) => this.end_stall(),
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e.to_string())),
                Poll::Pending => {
                    if this.begin_stall(cx) {
                        return Poll::Ready(Err("browser write timeout".to_string()));
                    }
                    return Poll::Pending;
                }
            }
            // 4. Non-blocking charge decision; the bwcap mode is read now.
            let (wait_ms, oversized) = {
                let mut wait_ms = None;
                let mut oversized = None;
                if let Some(shaper) = &this.shaper {
                    if let Some(Message::Binary(bytes)) = this.slot.as_ref() {
                        match shaper.try_charge(bytes.len()) {
                            ChargeResult::Charged | ChargeResult::Disabled => {}
                            ChargeResult::Insufficient(ms) => wait_ms = Some(ms),
                            ChargeResult::Oversized => oversized = Some(bytes.len()),
                        }
                    }
                }
                (wait_ms, oversized)
            };
            if let Some(len) = oversized {
                return Poll::Ready(Err(format!(
                    "egress frame of {len} bytes exceeds the {GATEWAY_BW_BURST_CAPACITY} byte burst capacity"
                )));
            }
            if let Some(ms) = wait_ms {
                // Budget short: park without charging. The sleep must be
                // polled once here to arm its timer with the runtime — an
                // unpolled `Sleep` never registers its deadline, so the task
                // would never wake. On wake, step 1 drains the stored sleep
                // and steps 3-4 re-check the inner readiness and bwcap mode.
                let shaper = this
                    .shaper
                    .as_ref()
                    .expect("an insufficient budget implies a shaper");
                let mut sleep = Box::pin(shaper.sleep_ms(ms));
                match sleep.as_mut().poll(cx) {
                    Poll::Pending => {
                        this.wait = Some(sleep);
                        return Poll::Pending;
                    }
                    Poll::Ready(()) => {
                        // Defensive: the wait already elapsed. Do not park on
                        // a fired timer; loop back to re-check readiness, mode
                        // and budget.
                        continue;
                    }
                }
            }
            // 5. Commit: the real inner `start_send`, immediately, no await.
            let msg = this.slot.take().expect("slot checked present above");
            this.wait = None;
            this.inner
                .as_mut()
                .start_send(msg)
                .map_err(|e| e.to_string())?;
            // Loop: the slot is now empty, so step 2 flushes the inner sink.
        }
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), String>> {
        // The bridge always drains the FIFO and flushes the pending slot before
        // closing, so the slot is empty here; delegate the close handshake.
        let this = &mut *self;
        this.inner
            .as_mut()
            .poll_close(cx)
            .map_err(|e| e.to_string())
    }
}

/// One application message on the gateway→browser egress path. The egress
/// bucket measures exactly these framed bytes (a text instruction's UTF-8
/// length, or a binary frame's `encode()` length — the 17-byte frame header
/// is already included by `BinaryFrame::encode`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum GatewayMessage {
    Text(String),
    Binary(Vec<u8>),
}

impl GatewayMessage {
    /// The exact number of bytes this message commits to the socket as one
    /// framed application message — the unit the egress token bucket charges.
    fn framed_len(&self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::Binary(frame) => frame.len(),
        }
    }
}

/// Capacity (in messages) of the gateway→browser egress FIFO. Demand-driven:
/// the single FIFO slot holds the one pending message while the writer holds
/// the in-flight one, and the reader fetches the next on demand (holding it
/// during the `send` handoff). The gateway therefore buffers O(1) messages
/// instead of 256; a full FIFO applies backpressure to the backend (the
/// reader stops consuming) rather than disconnecting a healthy tunnel.
pub(crate) const GATEWAY_EGRESS_QUEUE_CAPACITY: usize = 1;

/// Phases of the egress writer state machine. Shaping (readiness, quota,
/// commit) lives in the [`ShapingAdapter`] beneath the sink; the writer only
/// pulls from the FIFO, hands the message to the sink and flushes it. Each
/// pending step is its own `select` branch, so a slow sink or a quota wait
/// never blocks the control reads, cancellation, shutdown or expiry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EgressPhase {
    /// Nothing selected; pop the next queued message, reject an oversized
    /// frame, and `start_send` it into the sink.
    Idle,
    /// `poll_flush` the committed message through the adapter to the socket.
    Flush,
}

/// Await a sink's `poll_flush` to completion.
async fn sink_flush<S>(sink: &mut S) -> Result<(), String>
where
    S: Sink<GatewayMessage, Error = String> + Unpin,
{
    poll_fn(|cx| Pin::new(&mut *sink).poll_flush(cx)).await
}

/// The single owner of the gateway→browser write half.
///
/// The writer pulls messages from the bridge's bounded mpsc FIFO and hands
/// each to the sink in order. Keeping the queue in the channel is what lets
/// the bridge's `select` stay borrow-clean: producers only ever borrow the
/// channel sender, while the writer-step branch borrows the writer and the
/// receiver. Shaping (readiness, quota, commit) is entirely inside the
/// [`ShapingAdapter`] beneath the sink; the writer's only jobs are ordering
/// and the oversized-frame rejection. A message larger than the burst is a
/// contract violation (the negotiated saver tiles to 32 KiB) and is rejected
/// here, never sent as an oversized backstop.
pub(crate) struct GatewayEgressWriter<S, C = SystemGatewayClock> {
    sink: S,
    shaper: Option<Arc<GatewayEgressShaper<C>>>,
    phase: EgressPhase,
}

/// Outcome of one writer step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EgressStep {
    /// One message was committed (flushed) to the sink.
    Committed,
    /// The FIFO channel closed and every buffered message was committed; the
    /// writer has nothing left to do.
    Closed,
}

impl<S, C> GatewayEgressWriter<S, C>
where
    S: Sink<GatewayMessage, Error = String> + Unpin,
{
    pub(crate) fn new(sink: S, shaper: Option<Arc<GatewayEgressShaper<C>>>) -> Self {
        Self {
            sink,
            shaper,
            phase: EgressPhase::Idle,
        }
    }

    /// Advance the writer by one unit of work, pulling the next message from
    /// `rx` when idle. Returns `Ok(EgressStep::Committed)` when the current
    /// message has been flushed to the sink, `Ok(EgressStep::Closed)` when the
    /// channel is closed and every buffered message was committed, or `Err` on
    /// a sink failure or an oversized framed message (a protocol error). The
    /// future is safe to drop between steps: the phase lives in the writer and
    /// buffered messages stay in the channel.
    pub(crate) async fn next_step(
        &mut self,
        rx: &mut tokio::sync::mpsc::Receiver<GatewayMessage>,
    ) -> Result<EgressStep, String> {
        loop {
            match self.phase {
                EgressPhase::Idle => {
                    let msg = match rx.recv().await {
                        Some(msg) => msg,
                        None => return Ok(EgressStep::Closed),
                    };
                    if self.shaper.is_some() && msg.framed_len() > GATEWAY_BW_BURST_CAPACITY {
                        return Err(format!(
                            "egress frame of {} bytes exceeds the {GATEWAY_BW_BURST_CAPACITY} byte burst capacity",
                            msg.framed_len()
                        ));
                    }
                    Pin::new(&mut self.sink).start_send(msg)?;
                    self.phase = EgressPhase::Flush;
                }
                EgressPhase::Flush => {
                    sink_flush(&mut self.sink).await?;
                    self.phase = EgressPhase::Idle;
                    return Ok(EgressStep::Committed);
                }
            }
        }
    }

    /// Consume the writer and hand back the underlying sink so the bridge can
    /// perform the WebSocket close handshake on it.
    pub(crate) fn finish(self) -> S {
        self.sink
    }
}

/// Production egress sink: adapts the browser-facing split sink to the
/// writer's `GatewayMessage` interface. `A` is the [`ShapingAdapter`] wrapped
/// around the WebSocket; the split sink's error type is already `String` (the
/// adapter maps the raw WebSocket error), so no error mapping is needed here.
/// `SplitSink` is `Unpin`, so the writer can poll it directly.
struct BrowserSink<A> {
    inner: SplitSink<A, Message>,
}

impl<A> Sink<GatewayMessage> for BrowserSink<A>
where
    A: Sink<Message, Error = String>,
{
    type Error = String;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), String>> {
        Pin::new(&mut self.inner).poll_ready(cx)
    }

    fn start_send(mut self: Pin<&mut Self>, item: GatewayMessage) -> Result<(), String> {
        let message = match item {
            GatewayMessage::Text(text) => Message::Text(text.into()),
            GatewayMessage::Binary(frame) => Message::Binary(frame.into()),
        };
        Pin::new(&mut self.inner).start_send(message)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), String>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), String>> {
        Pin::new(&mut self.inner).poll_close(cx)
    }
}

impl<A> BrowserSink<A>
where
    A: Sink<Message, Error = String>,
{
    /// Send the normal-close frame and flush it.
    async fn send_close(&mut self) -> Result<(), String> {
        self.inner
            .send(Message::Close(Some(CloseFrame {
                code: 1000,
                reason: "".into(),
            })))
            .await
    }

    /// Flush the underlying sink (completes tungstenite's automatic close
    /// reply after the peer sent Close).
    async fn flush(&mut self) -> Result<(), String> {
        self.inner.flush().await
    }
}

/// What one backend read produced, for the bridge's control flow.
enum BackendOutcome {
    /// The backend closed the stream cleanly.
    Closed,
    /// A `disconnect` instruction was forwarded; the tunnel should end.
    Disconnect,
    /// A unit was forwarded to the egress FIFO.
    Forwarded,
}

/// Demand-driven backend read: reserve a FIFO slot, fetch one unit and
/// commit it — cancel-safe at every await point.
///
/// The reservation is taken *before* the backend is read, so dropping this
/// future — the bridge's `select` serving the writer, control or cancel
/// branch instead — can never lose a unit: while the wait for a slot is
/// pending nothing has been consumed, and once the slot is held the read
/// and the synchronous `Permit::send` complete without an await the
/// `select` could interrupt mid-unit. A full FIFO therefore parks this
/// branch (the backend is not read again and the daemon feels the
/// backpressure) instead of disconnecting a healthy tunnel; control reads,
/// cancellation, shutdown and expiry keep being served while it is parked.
async fn read_and_enqueue<R>(
    reader: &mut InstructionReader<R>,
    egress_tx: &tokio::sync::mpsc::Sender<GatewayMessage>,
) -> Result<BackendOutcome, String>
where
    R: AsyncRead + Unpin,
{
    let permit = egress_tx
        .reserve()
        .await
        .map_err(|_| "egress closed".to_string())?;
    let unit = match reader.read().await {
        Ok(Some(unit)) => unit,
        Ok(None) => return Ok(BackendOutcome::Closed),
        Err(e) => return Err(e.to_string()),
    };
    let (msg, disconnect) = match unit {
        SessionInput::Instruction(instruction) => {
            let text = String::from_utf8(instruction.encode()).map_err(|e| e.to_string())?;
            (
                GatewayMessage::Text(text),
                instruction.opcode == "disconnect",
            )
        }
        SessionInput::Binary(frame) => (GatewayMessage::Binary(frame.encode()), false),
    };
    permit.send(msg);
    Ok(if disconnect {
        BackendOutcome::Disconnect
    } else {
        BackendOutcome::Forwarded
    })
}

/// Forward one encoded instruction to the backend, bounded by the bridge's
/// abort branches: cancellation, shutdown and session expiry end the tunnel
/// promptly even while the write is pending, and the 5 s deadline is a
/// genuine I/O timeout only. This is deliberately distinct from the egress
/// quota wait: the rate limit paces the writer and never carries this
/// deadline (only cancel/shutdown/expiry interrupt it). Returns `Ok(true)`
/// when an abort branch ended the tunnel — a partially written instruction
/// is then simply abandoned, never re-sent.
async fn forward_to_backend(
    backend_writer: &mut WriteHalf<BackendStream>,
    encoded: Vec<u8>,
    expires: std::time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
    shutdown: &tokio_util::sync::CancellationToken,
) -> Result<bool, String> {
    let write_expiry = tokio::time::sleep_until(tokio::time::Instant::from_std(expires));
    tokio::pin!(write_expiry);
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Ok(true),
        _ = shutdown.cancelled() => Ok(true),
        _ = &mut write_expiry => Ok(true),
        result = tokio::time::timeout(Duration::from_secs(5), backend_writer.write_all(&encoded)) => {
            result
                .map_err(|_| "backend write timeout".to_string())?
                .map_err(|e| e.to_string())?;
            Ok(false)
        }
    }
}

async fn bridge(
    socket: WebSocket,
    (mut reader, mut backend_writer, id): Backend,
    expires: std::time::Instant,
    cancel: tokio_util::sync::CancellationToken,
    shutdown: tokio_util::sync::CancellationToken,
    egress: Option<Arc<GatewayEgressShaper>>,
) -> Result<(), String> {
    // Wrap the WebSocket in the shaping adapter *before* splitting, so the
    // write half is shaped at the real commit boundary while the read half
    // carries browser control (keys, mouse, bwcap, ack, close) in parallel.
    // Neither side's waits can block the other, and neither blocks
    // cancellation, shutdown or expiry.
    let shaped = ShapingAdapter::new(socket, egress.clone());
    let (sink, mut ctrl) = shaped.split();
    let (egress_tx, mut egress_rx) =
        tokio::sync::mpsc::channel::<GatewayMessage>(GATEWAY_EGRESS_QUEUE_CAPACITY);
    let mut writer = GatewayEgressWriter::new(BrowserSink { inner: sink }, egress.clone());

    // The tunnel id is the first egress message; enqueue it so it stays
    // ordered with everything the backend sends afterwards.
    let id_text =
        String::from_utf8(Instruction::new("", [id]).encode()).map_err(|e| e.to_string())?;
    egress_tx
        .try_send(GatewayMessage::Text(id_text))
        .map_err(|_| "egress queue closed before tunnel id".to_string())?;

    let mut parser = Parser::new();
    let mut peer_closed = false;
    let expiry = tokio::time::sleep_until(tokio::time::Instant::from_std(expires));
    tokio::pin!(expiry);
    'bridge: loop {
        tokio::select! {
            _=cancel.cancelled()=>break,
            _=shutdown.cancelled()=>break,
            _=&mut expiry=>break,
            // Egress writer step: commit queued messages one at a time. This
            // branch being pending (readiness, quota, flush or idle) never
            // blocks the control reads, backend reads or cancel branches.
            step=writer.next_step(&mut egress_rx)=>{
                match step? {
                    EgressStep::Committed=>{}
                    EgressStep::Closed=>break,
                }
            }
            // Demand-driven backend read: reserve a FIFO slot, then fetch
            // one unit and commit it synchronously. A full FIFO parks this
            // branch *before* anything is consumed, so the bridge's select
            // serving the writer/control/cancel branch instead can never
            // lose a unit — the backend is not read again and the daemon
            // feels the backpressure instead of a healthy tunnel being
            // disconnected.
            outcome=read_and_enqueue(&mut reader, &egress_tx)=>{
                match outcome? {
                    BackendOutcome::Closed | BackendOutcome::Disconnect => break,
                    BackendOutcome::Forwarded => {}
                }
            }
            message=ctrl.next()=>{
                let Some(message)=message else {break};
                match message.map_err(|e|e.to_string())? {
                    Message::Text(text)=>{
                        parser.feed(text.as_bytes()).map_err(|e|e.to_string())?;
                        while let Some(instruction)=parser.next_instruction() {
                            if instruction.opcode.is_empty() && instruction.args.len()==2 && instruction.args[0]=="ping" {
                                let text=String::from_utf8(instruction.encode()).map_err(|e|e.to_string())?;
                                // A keepalive reply is bounded and never
                                // disconnects a healthy tunnel: if the egress
                                // FIFO is momentarily full (a stalled or busy
                                // browser), drop this one reply rather than
                                // tear down the connection — the browser
                                // pings again. Backend units and image frames
                                // are never dropped; they get demand-driven
                                // backpressure instead.
                                if egress_tx.try_send(GatewayMessage::Text(text)).is_err() {
                                    tracing::debug!("dropped ping reply: egress FIFO momentarily full");
                                }
                            } else if matches!(instruction.opcode.as_str(),"key"|"mouse"|"size"|"clipboard"|"blob"|"end"|"sync"|"ack"|"nop"|"vscale"|"vsgeom"|"bwcap"|"disconnect") {
                                // Negotiation effectiveness boundary: only a session
                                // that actually negotiated bwcap (the gateway built an
                                // egress shaper for it) observes and forwards the
                                // control. A non-negotiated session drops it — neither
                                // forwarded to the backend nor effective at the
                                // gateway — so a stale or probing client's `bwcap` is a
                                // no-op. A legacy client never sends it at all and is
                                // byte-for-byte unchanged.
                                if instruction.opcode == "bwcap" && egress.is_none() {
                                    continue;
                                }
                                if instruction.opcode == "bwcap" {
                                    if let Some(shaper) = &egress {
                                        match instruction.args.first().map(String::as_str) {
                                            Some("on") => shaper.set_enabled(true),
                                            Some("off") => shaper.set_enabled(false),
                                            _ => {}
                                        }
                                    }
                                }
                                // Forwarding to the backend carries an
                                // explicit I/O deadline (5s — a genuine
                                // stall ends the tunnel), but
                                // cancel/shutdown/expiry also abort the
                                // write promptly; a partially written
                                // instruction is abandoned, never re-sent.
                                // The egress quota wait is a rate limit and
                                // never carries this deadline.
                                let encoded = instruction.encode();
                                if forward_to_backend(
                                    &mut backend_writer,
                                    encoded,
                                    expires,
                                    &cancel,
                                    &shutdown,
                                )
                                .await?
                                {
                                    break 'bridge;
                                }
                                if instruction.opcode == "disconnect" { break 'bridge; }
                            } else {return Err("unsupported browser instruction".into())}
                        }
                    }
                    Message::Close(_)=>{
                        // The browser initiated the close. Tungstenite 自動排入
                        // 回覆，post-loop 的 flush 完成關閉交握。
                        peer_closed = true;
                        break
                    },
                    // tungstenite answers a raw WebSocket ping itself (it
                    // writes and flushes the pong reply), so a manual reply
                    // here would be redundant.
                    Message::Ping(_)=>{}
                    Message::Pong(_)=>{},
                    Message::Binary(_)=>return Err("binary messages are unsupported".into()),
                }
            }
        }
    }
    let _ = backend_writer.shutdown().await;
    // Close the egress FIFO so the writer drains the messages already read
    // from the backend, then hands the sink back for the close handshake. The
    // drain is bounded by cancellation, shutdown and a 2s cap so teardown
    // never wedges on a stalled browser.
    drop(egress_tx);
    let drain_deadline = tokio::time::sleep(Duration::from_secs(2));
    tokio::pin!(drain_deadline);
    'drain: loop {
        tokio::select! {
            _=cancel.cancelled()=>break,
            _=shutdown.cancelled()=>break,
            _=&mut drain_deadline=>break 'drain,
            step=writer.next_step(&mut egress_rx)=>{
                match step {
                    Ok(EgressStep::Committed)=>{}
                    Ok(EgressStep::Closed) | Err(_)=>break 'drain,
                }
            }
        }
    }
    let mut browser_sink = writer.finish();
    if peer_closed {
        // Flush tungstenite's automatic close reply to finish the handshake.
        let _ = browser_sink.flush().await;
    } else if browser_sink.send_close().await.is_ok() {
        // Wait for the peer's close reply before dropping the TCP stream. The client
        // may have sent its close frame immediately after the disconnect instruction.
        let _ = tokio::time::timeout(Duration::from_secs(1), async {
            while let Some(message) = ctrl.next().await {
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

#[cfg(test)]
mod tests {
    use super::*;
    use guac_protocol::{BinaryFrame, Mime};
    use std::sync::Mutex as StdMutex;
    use tokio::io::AsyncReadExt;

    #[derive(Debug, Clone)]
    struct ManualClock {
        now_ms: Arc<StdMutex<u64>>,
    }

    impl ManualClock {
        fn new(start: u64) -> Self {
            Self {
                now_ms: Arc::new(StdMutex::new(start)),
            }
        }

        fn advance(&self, ms: u64) {
            *self.now_ms.lock().unwrap() += ms;
        }
    }

    impl GatewayClock for ManualClock {
        fn now_ms(&self) -> u64 {
            *self.now_ms.lock().unwrap()
        }

        fn sleep_ms(&self, ms: u64) -> tokio::time::Sleep {
            // The deterministic test advances this clock from the task that
            // observes each planned wait; the sleep itself is never awaited.
            let _ = ms;
            tokio::time::sleep(Duration::ZERO)
        }
    }

    #[test]
    fn gateway_bucket_uses_the_documented_rate_and_burst() {
        assert_eq!(GATEWAY_BW_RATE_BPS, 375_000);
        assert_eq!(GATEWAY_BW_BURST_CAPACITY, 93_750);
        let clock = ManualClock::new(0);
        let shaper = GatewayEgressShaper::new(clock);
        assert_eq!(shaper.available_for_test(), GATEWAY_BW_BURST_CAPACITY);
    }

    #[test]
    fn pending_waits_use_the_exact_refill_and_do_not_bank_extra_burst() {
        let clock = ManualClock::new(1_000);
        let shaper = GatewayEgressShaper::new(clock.clone());
        shaper.set_enabled(true);
        let mut bucket = shaper.bucket.lock().unwrap();

        // A full burst is available immediately. Spending it leaves the
        // bucket empty; the next 37,500-byte window must wait exactly 100 ms.
        assert_eq!(bucket.wait_ms(93_750, 1_000), 0);
        bucket.consume(93_750, 1_000);
        assert_eq!(bucket.wait_ms(37_500, 1_000), 100);

        // Advancing by the planned wait produces exactly the refill. The
        // clock never jumps by more than the wait, so a paused write cannot
        // combine old credit with a full new burst.
        clock.advance(100);
        assert_eq!(bucket.available(1_100), 37_500);
        assert_eq!(bucket.wait_ms(37_500, 1_100), 0);
    }

    #[test]
    fn disabled_shaper_does_not_consume_or_reset_credit() {
        let clock = ManualClock::new(1_000);
        let shaper = GatewayEgressShaper::new(clock);
        shaper.set_enabled(false);
        assert!(!shaper.is_enabled());
        assert_eq!(shaper.available_for_test(), GATEWAY_BW_BURST_CAPACITY);
        shaper.set_enabled(true);
        assert!(shaper.is_enabled());
        assert_eq!(shaper.available_for_test(), GATEWAY_BW_BURST_CAPACITY);
    }

    /// A clock backed by tokio's monotonic time, with `now_ms` relative to
    /// the instant the clock was created. The shaper paces commits through
    /// its sleeps on this clock. The sliding-window invariant the tests
    /// assert — bytes committed in a window no greater than the burst plus
    /// rate × window — is a property of the token bucket itself, so it holds
    /// regardless of wall-clock jitter (an over-long sleep only widens the
    /// window and loosens the limit), keeping these tests deterministic in
    /// their assertions.
    #[derive(Debug, Clone)]
    struct VirtualClock {
        epoch: tokio::time::Instant,
    }

    impl VirtualClock {
        fn new() -> Self {
            Self {
                epoch: tokio::time::Instant::now(),
            }
        }
    }

    impl GatewayClock for VirtualClock {
        fn now_ms(&self) -> u64 {
            tokio::time::Instant::now()
                .checked_duration_since(self.epoch)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0)
        }

        fn sleep_ms(&self, ms: u64) -> tokio::time::Sleep {
            tokio::time::sleep(Duration::from_millis(ms))
        }
    }

    #[derive(Debug, Default)]
    struct SinkState {
        blocked: bool,
        /// Only `poll_flush` pends (readiness stays `Ready`): simulates a
        /// socket that accepts the message but cannot flush it to the browser.
        flush_blocked: bool,
        waker: Option<std::task::Waker>,
        /// Real inner commit events: (virtual commit time, message). Recorded
        /// only in `start_send` — the adapter's outer `start_send` never
        /// records, so timing by the outer slot does not count.
        commits: Vec<(u64, Message)>,
        /// `poll_ready` returned `Ready` (the inner sink is willing to accept).
        ready_ok_polls: usize,
        /// `poll_ready` returned `Pending` (the inner sink is blocked) — a
        /// re-check that found the inner not ready.
        ready_pending_polls: usize,
    }

    /// The mock of the real WebSocket sink beneath the [`ShapingAdapter`]. It
    /// simulates the real sink's slot/readiness behaviour: `poll_ready` can be
    /// made `Pending` on demand (a stalled socket), and the *real* commit is
    /// recorded in `start_send` with the virtual commit time. Clones share the
    /// recorded state, so a test drives one and inspects the other. It also
    /// implements `Stream` (never yielding) so the adapter can be `split`.
    #[derive(Debug, Clone)]
    struct ControllableSink {
        state: Arc<StdMutex<SinkState>>,
        clock: VirtualClock,
    }

    impl ControllableSink {
        fn new(clock: VirtualClock) -> Self {
            Self {
                state: Arc::new(StdMutex::new(SinkState::default())),
                clock,
            }
        }

        fn block(&self) {
            self.state.lock().unwrap().blocked = true;
        }

        fn block_flush(&self) {
            self.state.lock().unwrap().flush_blocked = true;
        }

        fn release(&self) {
            let mut state = self.state.lock().unwrap();
            state.blocked = false;
            state.flush_blocked = false;
            if let Some(waker) = state.waker.take() {
                waker.wake();
            }
        }

        fn commits(&self) -> Vec<(u64, Message)> {
            self.state.lock().unwrap().commits.clone()
        }

        fn ready_ok_polls(&self) -> usize {
            self.state.lock().unwrap().ready_ok_polls
        }

        fn ready_pending_polls(&self) -> usize {
            self.state.lock().unwrap().ready_pending_polls
        }
    }

    impl Sink<Message> for ControllableSink {
        type Error = String;

        fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), String>> {
            let mut state = self.state.lock().unwrap();
            if state.blocked {
                state.ready_pending_polls += 1;
                state.waker = Some(cx.waker().clone());
                return Poll::Pending;
            }
            state.ready_ok_polls += 1;
            Poll::Ready(Ok(()))
        }

        fn start_send(mut self: Pin<&mut Self>, item: Message) -> Result<(), String> {
            let this = &mut *self;
            let now_ms = this.clock.now_ms();
            this.state.lock().unwrap().commits.push((now_ms, item));
            Ok(())
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), String>> {
            let mut state = self.state.lock().unwrap();
            if state.blocked || state.flush_blocked {
                state.waker = Some(cx.waker().clone());
                return Poll::Pending;
            }
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), String>> {
            Poll::Ready(Ok(()))
        }
    }

    impl Stream for ControllableSink {
        type Item = Message;

        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Message>> {
            // The tests never read the control half; it never yields.
            Poll::Pending
        }
    }

    /// Token-bucket sliding-window invariant over the *real inner commit
    /// events*: for every pair of charged (binary) commits, the bytes committed
    /// between them may not exceed the burst plus what the rate allows in that
    /// window. Only binary image messages are charged, so non-binary commits
    /// are skipped. `GATEWAY_BW_RATE_BPS / 1000 == 375`, so `rate * ms / 1000`
    /// is exact; a small tolerance absorbs integer-ms rounding without masking
    /// a genuine stacked burst (which would be an order of the burst larger).
    fn assert_sliding_window(commits: &[(u64, Message)]) {
        let charged: Vec<(u64, i64)> = commits
            .iter()
            .filter_map(|(t, m)| match m {
                Message::Binary(b) => Some((*t, b.len() as i64)),
                _ => None,
            })
            .collect();
        assert!(!charged.is_empty(), "expected at least one charged commit");
        let burst = GATEWAY_BW_BURST_CAPACITY as i64;
        let per_ms = (GATEWAY_BW_RATE_BPS / 1000) as i64;
        let tol = 375i64;
        for i in 0..charged.len() {
            let mut window_bytes = 0i64;
            for j in i..charged.len() {
                window_bytes += charged[j].1;
                let window_ms = (charged[j].0 - charged[i].0) as i64;
                let limit = burst + per_ms * window_ms + tol;
                assert!(
                    window_bytes <= limit,
                    "sliding window violated: {window_bytes} bytes in {window_ms} ms exceeds burst+rate limit {limit}"
                );
            }
        }
    }

    type TestAdapter = ShapingAdapter<ControllableSink, VirtualClock>;
    type TestWriter = GatewayEgressWriter<BrowserSink<TestAdapter>, VirtualClock>;

    /// Build the full production-shaped chain — writer → BrowserSink →
    /// SplitSink → ShapingAdapter → ControllableSink — for integration-style
    /// tests. Returns the writer and a clone of the sink that records the real
    /// inner commit events.
    fn build_writer(
        clock: VirtualClock,
        shaper: Arc<GatewayEgressShaper<VirtualClock>>,
    ) -> (TestWriter, ControllableSink) {
        let sink = ControllableSink::new(clock);
        let recorder = sink.clone();
        let adapter = TestAdapter::new(sink, Some(shaper.clone()));
        let (split_sink, _ctrl) = adapter.split();
        let writer = TestWriter::new(BrowserSink { inner: split_sink }, Some(shaper));
        (writer, recorder)
    }

    /// Like [`build_writer`], but with an injectable browser-I/O stall budget
    /// so the deadline tests run fast. Production always uses the 5 s default
    /// ([`BROWSER_IO_STALL_BUDGET`]), pinned by
    /// `browser_io_stall_budget_is_five_seconds`.
    fn build_writer_with_budget(
        clock: VirtualClock,
        shaper: Arc<GatewayEgressShaper<VirtualClock>>,
        budget: Duration,
    ) -> (TestWriter, ControllableSink) {
        let sink = ControllableSink::new(clock);
        let recorder = sink.clone();
        let adapter = TestAdapter::new(sink, Some(shaper.clone())).with_stall_budget(budget);
        let (split_sink, _ctrl) = adapter.split();
        let writer = TestWriter::new(BrowserSink { inner: split_sink }, Some(shaper));
        (writer, recorder)
    }

    /// Drive a writer to completion after `tx` is dropped, returning the number
    /// of committed messages.
    async fn drive_to_completion(
        writer: &mut TestWriter,
        rx: &mut tokio::sync::mpsc::Receiver<GatewayMessage>,
    ) -> usize {
        let mut committed = 0;
        while let EgressStep::Committed = writer.next_step(rx).await.expect("writer step succeeds")
        {
            committed += 1;
        }
        committed
    }

    /// Feed one message through the adapter directly (start_send + flush), for
    /// adapter-level tests.
    async fn feed(adapter: &mut TestAdapter, msg: Message) {
        Pin::new(&mut *adapter).start_send(msg).unwrap();
        poll_fn(|cx| Pin::new(&mut *adapter).poll_flush(cx))
            .await
            .unwrap();
    }

    #[test]
    fn try_charge_oversized_is_rejected_without_waiting() {
        // A frame larger than the burst is a contract violation: try_charge
        // reports it explicitly without waiting on credit the bucket cannot
        // hold, and without consuming any.
        let shaper = GatewayEgressShaper::new(ManualClock::new(0));
        shaper.set_enabled(true);
        assert_eq!(
            shaper.try_charge(GATEWAY_BW_BURST_CAPACITY + 1),
            ChargeResult::Oversized
        );
        assert_eq!(
            shaper.available_for_test(),
            GATEWAY_BW_BURST_CAPACITY,
            "an oversized frame must not consume credit"
        );
        assert_eq!(shaper.try_charge(1_000), ChargeResult::Charged);
    }

    #[tokio::test]
    async fn writer_rejects_oversized_frame_as_protocol_error() {
        let clock = VirtualClock::new();
        let shaper = Arc::new(GatewayEgressShaper::new(clock.clone()));
        shaper.set_enabled(true);
        let (mut writer, _recorder) = build_writer(clock, shaper);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<GatewayMessage>(8);
        // One byte over the burst: a negotiated saver tiles to 32 KiB, so this
        // is a contract violation the writer must reject, not commit.
        tx.try_send(GatewayMessage::Binary(vec![
            0u8;
            GATEWAY_BW_BURST_CAPACITY + 1
        ]))
        .unwrap();
        let result = writer.next_step(&mut rx).await;
        assert!(
            result.is_err(),
            "the writer must reject an oversized frame, not send it"
        );
    }

    #[tokio::test]
    async fn writer_preserves_order_through_the_chain() {
        let clock = VirtualClock::new();
        let shaper = Arc::new(GatewayEgressShaper::new(clock.clone()));
        shaper.set_enabled(false);
        let (mut writer, recorder) = build_writer(clock, shaper);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<GatewayMessage>(8);
        tx.try_send(GatewayMessage::Text("size 100x100".into()))
            .unwrap();
        tx.try_send(GatewayMessage::Binary(vec![0xCD; 64])).unwrap();
        tx.try_send(GatewayMessage::Text("sync".into())).unwrap();
        drop(tx);
        assert_eq!(drive_to_completion(&mut writer, &mut rx).await, 3);
        let commits = recorder.commits();
        assert_eq!(commits.len(), 3);
        match &commits[0].1 {
            Message::Text(t) => {
                assert!(t.as_str().contains("size"), "first must be size, got {t:?}");
            }
            other => panic!("first must be the size instruction, got {other:?}"),
        }
        match &commits[1].1 {
            Message::Binary(b) => assert_eq!(b.len(), 64, "second must be the frame"),
            other => panic!("second must be the binary frame, got {other:?}"),
        }
        match &commits[2].1 {
            Message::Text(t) => {
                assert!(t.as_str().contains("sync"), "third must be sync, got {t:?}");
            }
            other => panic!("third must be the sync instruction, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn adapter_image_in_slot_while_inner_pending_does_not_charge() {
        let clock = VirtualClock::new();
        let shaper = Arc::new(GatewayEgressShaper::new(clock.clone()));
        shaper.set_enabled(true);
        let sink = ControllableSink::new(clock.clone());
        let recorder = sink.clone();
        let mut adapter = TestAdapter::new(sink, Some(shaper.clone()));
        // The real inner sink is stalled (pending).
        recorder.block();
        // An image sits in the adapter slot while the inner sink is pending.
        Pin::new(&mut adapter)
            .start_send(Message::Binary(bytes::Bytes::from(vec![0u8; 32_768])))
            .unwrap();
        // One poll: the adapter waits for the real inner readiness, so it stays
        // pending and charges nothing.
        let waker = futures_util::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        match Pin::new(&mut adapter).poll_flush(&mut cx) {
            Poll::Pending => {}
            other => {
                panic!("adapter must stay pending while the inner sink is not ready, got {other:?}")
            }
        }
        assert_eq!(
            shaper.available_for_test(),
            GATEWAY_BW_BURST_CAPACITY,
            "no charge while the inner sink is pending"
        );
        assert!(
            recorder.commits().is_empty(),
            "no commit while the inner sink is pending"
        );
        // Release the inner sink: the charge and the real commit happen together.
        recorder.release();
        poll_fn(|cx| Pin::new(&mut adapter).poll_flush(cx))
            .await
            .unwrap();
        assert_eq!(
            recorder.commits().len(),
            1,
            "the image commits once the inner sink is ready"
        );
        assert!(
            shaper.available_for_test() < GATEWAY_BW_BURST_CAPACITY,
            "the frame is charged at the commit boundary"
        );
    }

    #[tokio::test]
    async fn adapter_rechecks_readiness_after_quota_wait() {
        let clock = VirtualClock::new();
        let shaper = Arc::new(GatewayEgressShaper::new(clock.clone()));
        shaper.set_enabled(true);
        let sink = ControllableSink::new(clock.clone());
        let recorder = sink.clone();
        let mut adapter = TestAdapter::new(sink, Some(shaper.clone()));
        // Frame 1: burst-sized, inner ready → Charged → commit (drains the
        // bucket to ~0).
        feed(
            &mut adapter,
            Message::Binary(bytes::Bytes::from(vec![0u8; GATEWAY_BW_BURST_CAPACITY])),
        )
        .await;
        assert_eq!(recorder.commits().len(), 1);
        // Conductor: once the adapter has passed readiness for frame 2 (the
        // second Ready readiness poll), block the inner. Frame 2's quota sleep
        // (~250 ms) then fires during the block, the adapter re-checks
        // readiness, finds the inner pending and stays pending. Release after a
        // margin longer than the quota wait.
        let conductor = recorder.clone();
        tokio::spawn(async move {
            while conductor.ready_ok_polls() < 2 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            conductor.block();
            tokio::time::sleep(Duration::from_millis(400)).await;
            conductor.release();
        });
        // Frame 2: burst-sized → Insufficient (~250 ms). It parks on the quota
        // sleep, then re-checks readiness.
        feed(
            &mut adapter,
            Message::Binary(bytes::Bytes::from(vec![0u8; GATEWAY_BW_BURST_CAPACITY])),
        )
        .await;
        assert!(
            recorder.ready_pending_polls() >= 1,
            "readiness re-checked after the quota wait"
        );
        let commits = recorder.commits();
        assert_eq!(commits.len(), 2);
        assert_sliding_window(&commits);
    }

    #[tokio::test]
    async fn adapter_backlog_commits_within_sliding_window_after_recovery() {
        let clock = VirtualClock::new();
        let shaper = Arc::new(GatewayEgressShaper::new(clock.clone()));
        shaper.set_enabled(true);
        let (mut writer, recorder) = build_writer(clock, shaper);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<GatewayMessage>(64);
        const FRAME: usize = 32_768;
        const COUNT: usize = 8;
        for _ in 0..COUNT {
            tx.try_send(GatewayMessage::Binary(vec![0u8; FRAME]))
                .unwrap();
        }
        drop(tx);
        // Stall the inner sink, then recover: the queued backlog must commit
        // with pacing at the real inner commit times.
        recorder.block();
        let releaser = recorder.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            releaser.release();
        });
        let committed = drive_to_completion(&mut writer, &mut rx).await;
        assert_eq!(committed, COUNT);
        let commits = recorder.commits();
        assert_eq!(commits.len(), COUNT);
        let total: usize = commits
            .iter()
            .filter_map(|(_, m)| match m {
                Message::Binary(b) => Some(b.len()),
                _ => None,
            })
            .sum();
        assert!(total > GATEWAY_BW_BURST_CAPACITY, "pacing was needed");
        assert_sliding_window(&commits);
    }

    #[tokio::test]
    async fn adapter_off_to_on_before_inner_commit_shapes_at_commit() {
        let clock = VirtualClock::new();
        let shaper = Arc::new(GatewayEgressShaper::new(clock.clone()));
        shaper.set_enabled(false);
        let (writer, recorder) = build_writer(clock, shaper.clone());
        let (tx, rx) = tokio::sync::mpsc::channel::<GatewayMessage>(64);
        const FRAME: usize = 32_768;
        const COUNT: usize = 6;
        for _ in 0..COUNT {
            tx.try_send(GatewayMessage::Binary(vec![0u8; FRAME]))
                .unwrap();
        }
        drop(tx);
        recorder.block();
        // Drive the writer in a spawned task so frame 1 can sit in the slot
        // while OFF (the inner is blocked, so nothing commits).
        let driver = tokio::spawn(async move {
            let mut writer = writer;
            let mut rx = rx;
            let mut committed = 0;
            while let EgressStep::Committed = writer
                .next_step(&mut rx)
                .await
                .expect("writer step succeeds")
            {
                committed += 1;
            }
            committed
        });
        // Let the driver park with frame 1 in the slot (no commit), then turn
        // shaping ON — an off→on transition that happens before the inner
        // commit. The charge decision must read the mode at commit time.
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            recorder.commits().is_empty(),
            "no commit while the inner sink is blocked"
        );
        shaper.set_enabled(true);
        recorder.release();
        let committed = tokio::time::timeout(Duration::from_secs(5), driver)
            .await
            .expect("driver completes")
            .unwrap();
        assert_eq!(committed, COUNT);
        let commits = recorder.commits();
        assert_eq!(commits.len(), COUNT);
        assert_sliding_window(&commits);
    }

    #[tokio::test]
    async fn writer_pending_does_not_block_control_or_cancel() {
        let clock = VirtualClock::new();
        let shaper = Arc::new(GatewayEgressShaper::new(clock.clone()));
        shaper.set_enabled(false);
        let (mut writer, recorder) = build_writer(clock, shaper);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<GatewayMessage>(8);
        tx.try_send(GatewayMessage::Binary(vec![0u8; 100])).unwrap();
        drop(tx);
        recorder.block();
        let (key_tx, mut key_rx) = tokio::sync::mpsc::channel::<usize>(8);
        let cancel = tokio_util::sync::CancellationToken::new();
        // The writer is parked on the blocked inner sink (readiness). Control
        // events and cancellation must still be served while it is pending.
        for expected in 1..=3 {
            key_tx.try_send(expected).unwrap();
            tokio::select! {
                result = writer.next_step(&mut rx) => {
                    panic!("writer completed while the inner sink is blocked: {result:?}");
                }
                key = key_rx.recv() => {
                    assert_eq!(key, Some(expected), "control event served while pending");
                }
            }
        }
        cancel.cancel();
        tokio::select! {
            result = writer.next_step(&mut rx) => {
                panic!("writer completed while the inner sink is blocked: {result:?}");
            }
            _ = cancel.cancelled() => {}
        }
        assert!(
            recorder.commits().is_empty(),
            "nothing commits while the inner sink is blocked"
        );
    }

    #[test]
    fn egress_fifo_capacity_is_demand_driven() {
        // The coordinator's ruling: the queue is demand-driven (one slot),
        // never grown back toward the old 256 — a larger queue only delays
        // the backpressure without adding throughput, and the old
        // try_send-full disconnect misread a legitimate burst as a stall.
        assert_eq!(GATEWAY_EGRESS_QUEUE_CAPACITY, 1);
    }

    /// A ping reply must succeed while the backend is idle. The parked
    /// reader branch holds a reserved FIFO slot while it waits for backend
    /// data; when the control branch wins the `select`, tokio drops the
    /// losing reader future (releasing the slot) *before* running the
    /// winner's handler, so the ping's `try_send` sees the freed slot. This
    /// pins the idle-tunnel keepalive property the demand-driven FIFO must
    /// not regress.
    #[tokio::test]
    async fn idle_backend_ping_reply_is_not_blocked_by_reserved_slot() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<GatewayMessage>(1);
        // An idle backend: a duplex whose peer is held open but never
        // written, so `read()` parks forever holding the reserved slot.
        let (ours, _peer) = tokio::io::duplex(64);
        let boxed: BackendStream = Box::new(ours);
        let (read_half, _write_half) = tokio::io::split(boxed);
        let mut reader = InstructionReader::new(read_half);
        tokio::select! {
            outcome = read_and_enqueue(&mut reader, &tx) => {
                let _ = outcome;
                panic!("the idle backend must never produce a unit");
            }
            // The browser's ping arrives while the reader is parked.
            _ = tokio::time::sleep(Duration::from_millis(30)) => {
                let reply = tx.try_send(GatewayMessage::Text("pong".into()));
                assert!(
                    reply.is_ok(),
                    "the ping reply must succeed while the backend is idle"
                );
            }
        }
        // The pong landed in the FIFO.
        assert_eq!(rx.recv().await, Some(GatewayMessage::Text("pong".into())));
    }

    /// One steal cycle: the FIFO is full, the branch parks on the slot
    /// reservation and is dropped (the bridge's select serving the writer,
    /// control or cancel branch instead). Nothing may be consumed by the
    /// drop; the unit must arrive exactly once, in order, afterwards.
    #[tokio::test]
    async fn full_fifo_branch_steal_loses_no_unit_and_preserves_order() {
        let image = BinaryFrame {
            stream: 0,
            x: 0,
            y: 0,
            mime: Mime::Png,
            data: vec![7; 16],
        };
        let size = Instruction::new("size", ["0", "320", "160"]);
        let sync = Instruction::new("sync", Vec::<String>::new());
        // One backend byte source carrying all three units in stream order
        // (a wire-framed binary image followed by text, exactly what the
        // raw daemon↔web stream may do).
        let mut source = Vec::new();
        image.encode_wire_into(&mut source);
        source.extend_from_slice(&size.encode());
        source.extend_from_slice(&sync.encode());
        let image_msg = GatewayMessage::Binary(image.encode());
        let size_msg = GatewayMessage::Text(String::from_utf8(size.encode()).unwrap());
        let sync_msg = GatewayMessage::Text(String::from_utf8(sync.encode()).unwrap());

        let (tx, mut rx) =
            tokio::sync::mpsc::channel::<GatewayMessage>(GATEWAY_EGRESS_QUEUE_CAPACITY);
        // The single FIFO slot is occupied by a filler.
        let filler = GatewayMessage::Binary(vec![0; 4]);
        tx.try_send(filler.clone()).unwrap();

        let mut reader = InstructionReader::new(&source[..]);
        let mut prev = filler;
        for expected in [&image_msg, &size_msg, &sync_msg] {
            // The branch parks while the FIFO is full; dropping the parked
            // future (the select serving another branch) consumes nothing.
            let parked = tokio::time::timeout(
                Duration::from_millis(50),
                read_and_enqueue(&mut reader, &tx),
            )
            .await;
            assert!(
                parked.is_err(),
                "the branch must park while the FIFO is full"
            );
            // The writer drains the one occupied slot.
            assert_eq!(rx.recv().await.unwrap(), prev);
            // The next attempt reserves, reads and commits synchronously.
            let outcome =
                tokio::time::timeout(Duration::from_secs(2), read_and_enqueue(&mut reader, &tx))
                    .await
                    .expect("the commit completes once a slot is free")
                    .expect("no error");
            assert!(matches!(outcome, BackendOutcome::Forwarded));
            prev = expected.clone();
        }
        // The last committed unit arrives exactly once; nothing extra.
        assert_eq!(rx.recv().await.unwrap(), prev);
        assert!(rx.try_recv().is_err(), "no duplicates");
    }

    /// The same steal cycle for a `disconnect` instruction: the backend's
    /// farewell must be forwarded (and reported as a disconnect) even when
    /// the FIFO was full and the branch was stolen while parked.
    #[tokio::test]
    async fn full_fifo_steal_does_not_lose_disconnect() {
        let disconnect = Instruction::new("disconnect", Vec::<String>::new());
        let source = disconnect.encode();
        let expected = GatewayMessage::Text(String::from_utf8(source.clone()).unwrap());
        let (tx, mut rx) =
            tokio::sync::mpsc::channel::<GatewayMessage>(GATEWAY_EGRESS_QUEUE_CAPACITY);
        let filler = GatewayMessage::Binary(vec![0; 4]);
        tx.try_send(filler.clone()).unwrap();

        let mut reader = InstructionReader::new(&source[..]);
        let parked = tokio::time::timeout(
            Duration::from_millis(50),
            read_and_enqueue(&mut reader, &tx),
        )
        .await;
        assert!(
            parked.is_err(),
            "the branch must park while the FIFO is full"
        );
        assert_eq!(rx.recv().await.unwrap(), filler);
        let outcome =
            tokio::time::timeout(Duration::from_secs(2), read_and_enqueue(&mut reader, &tx))
                .await
                .expect("the commit completes once a slot is free")
                .expect("no error");
        assert!(
            matches!(outcome, BackendOutcome::Disconnect),
            "the disconnect instruction must be reported as a disconnect"
        );
        assert_eq!(rx.recv().await.unwrap(), expected);
        assert!(rx.try_recv().is_err(), "no duplicates");
    }

    /// A legitimate legacy burst of 300 units — more than the old 256-slot
    /// queue — flows through the demand-driven path with the consumer
    /// draining one message per millisecond (the shaped writer commits one
    /// at a time): every unit arrives exactly once, in order, and the
    /// producer never sees an error (no disconnect).
    #[tokio::test]
    async fn burst_over_the_old_queue_capacity_arrives_in_order() {
        const UNITS: usize = 300;
        let mut source = Vec::new();
        let mut expected = Vec::with_capacity(UNITS);
        for index in 0..UNITS {
            let instruction = Instruction::new("burst", [index.to_string()]);
            source.extend_from_slice(&instruction.encode());
            expected.push(GatewayMessage::Text(
                String::from_utf8(instruction.encode()).unwrap(),
            ));
        }
        let (tx, rx) = tokio::sync::mpsc::channel::<GatewayMessage>(GATEWAY_EGRESS_QUEUE_CAPACITY);
        let mut reader = InstructionReader::new(&source[..]);
        // The consumer drains slowly so the FIFO is repeatedly full and the
        // producer's reservation wait is genuinely exercised.
        let consumer = tokio::spawn(async move {
            let mut rx = rx;
            let mut got = Vec::with_capacity(UNITS);
            while let Some(message) = rx.recv().await {
                got.push(message);
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            got
        });
        for _ in 0..UNITS {
            let outcome =
                tokio::time::timeout(Duration::from_secs(10), read_and_enqueue(&mut reader, &tx))
                    .await
                    .expect("the producer keeps up with the draining consumer")
                    .expect("a full FIFO parks the branch, it never errors");
            assert!(matches!(outcome, BackendOutcome::Forwarded));
        }
        drop(tx);
        let got = consumer.await.expect("the consumer task completes");
        assert_eq!(got, expected, "every unit arrives exactly once, in order");
    }

    /// Stall the backend pipe (the peer never reads) so a forwarded write
    /// pends mid-way; the given abort branch (handed clones of the tokens,
    /// typically spawning a task that cancels after a short delay) must end
    /// it promptly — well before the 5 s I/O deadline.
    async fn stalled_write_abort_case(
        abort: impl FnOnce(tokio_util::sync::CancellationToken, tokio_util::sync::CancellationToken),
        expiry_ms: u64,
    ) -> Result<bool, String> {
        let (ours, _theirs) = tokio::io::duplex(PIPE_BYTES);
        let boxed: BackendStream = Box::new(ours);
        let (_read, mut write) = tokio::io::split(boxed);
        // Fill the pipe so the forwarded write pends after 8 bytes.
        write.write_all(&vec![0u8; PIPE_BYTES - 8]).await.unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let shutdown = tokio_util::sync::CancellationToken::new();
        abort(cancel.clone(), shutdown.clone());
        let expires = std::time::Instant::now() + Duration::from_millis(expiry_ms);
        tokio::time::timeout(
            Duration::from_secs(2),
            forward_to_backend(&mut write, vec![0xCD; 64], expires, &cancel, &shutdown),
        )
        .await
        .expect("the abort branch must fire well before the 5s I/O deadline")
    }

    #[tokio::test]
    async fn backend_write_aborts_promptly_on_cancel_mid_write() {
        let aborted = stalled_write_abort_case(
            |cancel, _shutdown| {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    cancel.cancel();
                });
            },
            60_000,
        )
        .await
        .unwrap();
        assert!(aborted, "the cancelled write must report an abort");
    }

    #[tokio::test]
    async fn backend_write_aborts_promptly_on_shutdown_mid_write() {
        let aborted = stalled_write_abort_case(
            |_cancel, shutdown| {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    shutdown.cancel();
                });
            },
            60_000,
        )
        .await
        .unwrap();
        assert!(aborted, "the shutdown must abort the stalled write");
    }

    /// A write aborted mid-way leaves exactly the bytes that fit in the
    /// pipe: the rest of the instruction is abandoned — the tunnel ends and
    /// the instruction is never re-sent.
    #[tokio::test]
    async fn partial_write_is_abandoned_never_resent() {
        let (ours, mut theirs) = tokio::io::duplex(PIPE_BYTES);
        let boxed: BackendStream = Box::new(ours);
        let (_read, mut write) = tokio::io::split(boxed);
        let prefill = vec![0u8; PIPE_BYTES - 8];
        write.write_all(&prefill).await.unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let token = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            token.cancel();
        });
        let expires = std::time::Instant::now() + Duration::from_secs(60);
        let payload = vec![0xCD; 64];
        let aborted = tokio::time::timeout(
            Duration::from_secs(2),
            forward_to_backend(&mut write, payload.clone(), expires, &cancel, &shutdown),
        )
        .await
        .expect("cancel aborts the stalled write promptly")
        .unwrap();
        assert!(aborted);
        // The peer sees exactly the pre-fill plus the 8 bytes of the
        // instruction that fit in the pipe.
        let mut got = vec![0u8; PIPE_BYTES];
        tokio::time::timeout(Duration::from_secs(2), theirs.read_exact(&mut got))
            .await
            .expect("the buffered bytes are readable")
            .unwrap();
        assert_eq!(&got[..PIPE_BYTES - 8], &prefill[..]);
        assert_eq!(&got[PIPE_BYTES - 8..], &payload[..8]);
        // Never re-sent: after the abort, no further bytes ever appear.
        let mut extra = [0u8; 1];
        let more = tokio::time::timeout(Duration::from_millis(200), theirs.read(&mut extra)).await;
        assert!(
            more.is_err(),
            "the abandoned instruction must never be re-sent: {more:?}"
        );
    }

    #[tokio::test]
    async fn backend_write_aborts_at_session_expiry_not_the_io_deadline() {
        // The stall is the same; only the expiry (100 ms out) ends it. The
        // abort must come from the expiry branch, not the 5 s I/O deadline:
        // the two waits are deliberately distinct.
        let started = tokio::time::Instant::now();
        let aborted = stalled_write_abort_case(|_c, _s| {}, 100).await.unwrap();
        let elapsed = started.elapsed();
        assert!(aborted, "the expiry must abort the stalled write");
        assert!(
            elapsed >= Duration::from_millis(90),
            "the expiry branch waits for its deadline: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "expiry aborts well before the 5s I/O deadline: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn backend_write_commits_when_the_pipe_is_willing() {
        let (ours, mut theirs) = tokio::io::duplex(PIPE_BYTES);
        let boxed: BackendStream = Box::new(ours);
        let (_read, mut write) = tokio::io::split(boxed);
        let cancel = tokio_util::sync::CancellationToken::new();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let expires = std::time::Instant::now() + Duration::from_secs(60);
        let payload = b"0.,5.hello,1.x;".to_vec();
        let aborted = tokio::time::timeout(
            Duration::from_secs(2),
            forward_to_backend(&mut write, payload.clone(), expires, &cancel, &shutdown),
        )
        .await
        .expect("a willing pipe commits without waiting")
        .unwrap();
        assert!(!aborted, "a committed write reports no abort");
        let mut got = vec![0u8; payload.len()];
        tokio::time::timeout(Duration::from_secs(2), theirs.read_exact(&mut got))
            .await
            .expect("the peer receives the instruction")
            .unwrap();
        assert_eq!(got, payload);
    }

    #[tokio::test]
    async fn backend_write_hits_the_io_deadline_when_the_backend_stalls() {
        // No abort token, expiry far out: a genuinely stalled backend write
        // must end the tunnel with the I/O deadline error after 5 s — the
        // deadline is real, and distinct from the rate limiter's waits (the
        // egress quota wait never carries it; only this I/O path does).
        let (ours, _theirs) = tokio::io::duplex(PIPE_BYTES);
        let boxed: BackendStream = Box::new(ours);
        let (_read, mut write) = tokio::io::split(boxed);
        write.write_all(&vec![0u8; PIPE_BYTES - 8]).await.unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let expires = std::time::Instant::now() + Duration::from_secs(60);
        let started = tokio::time::Instant::now();
        let inner = tokio::time::timeout(
            Duration::from_secs(8),
            forward_to_backend(&mut write, vec![0xCD; 64], expires, &cancel, &shutdown),
        )
        .await
        .expect("the I/O deadline must fire before the test guard");
        let Err(message) = inner else {
            panic!("a stalled write must end with the I/O deadline error, got {inner:?}");
        };
        assert_eq!(message, "backend write timeout");
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_secs(5),
            "the I/O deadline is the full 5s: {elapsed:?}"
        );
    }

    #[test]
    fn browser_io_stall_budget_is_five_seconds() {
        // The coordinator's requirement: restore the old per-send 5-second
        // browser I/O termination. Production uses this budget; the deadline
        // tests inject a shorter one via `with_stall_budget`.
        assert_eq!(BROWSER_IO_STALL_BUDGET, Duration::from_secs(5));
    }

    #[tokio::test]
    async fn browser_readiness_stall_hits_the_io_deadline() {
        let clock = VirtualClock::new();
        let shaper = Arc::new(GatewayEgressShaper::new(clock.clone()));
        shaper.set_enabled(false);
        let (mut writer, recorder) =
            build_writer_with_budget(clock, shaper, Duration::from_millis(50));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<GatewayMessage>(1);
        tx.try_send(GatewayMessage::Text("0.,4.sync;".into()))
            .unwrap();
        drop(tx);
        // The browser never becomes ready (a stalled socket): readiness parks
        // and the per-message stall budget must end the tunnel.
        recorder.block();
        let started = tokio::time::Instant::now();
        let outcome = tokio::time::timeout(Duration::from_secs(2), writer.next_step(&mut rx)).await;
        let inner = outcome.expect("the deadline must fire well before the 2s guard");
        match inner {
            Err(message) => assert_eq!(message, "browser write timeout"),
            Ok(step) => panic!("a stalled readiness must hit the deadline, got {step:?}"),
        }
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(20),
            "the deadline waited for the injected budget, not fired immediately: {elapsed:?}"
        );
        recorder.release();
    }

    #[tokio::test]
    async fn browser_flush_stall_hits_the_io_deadline() {
        let clock = VirtualClock::new();
        let shaper = Arc::new(GatewayEgressShaper::new(clock.clone()));
        shaper.set_enabled(false);
        let (mut writer, recorder) =
            build_writer_with_budget(clock, shaper, Duration::from_millis(50));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<GatewayMessage>(1);
        tx.try_send(GatewayMessage::Text("0.,4.sync;".into()))
            .unwrap();
        drop(tx);
        // Readiness is Ready (the message commits) but the flush to the socket
        // stalls; the old per-send timeout covered the flush too.
        recorder.block_flush();
        let started = tokio::time::Instant::now();
        let outcome = tokio::time::timeout(Duration::from_secs(2), writer.next_step(&mut rx)).await;
        let inner = outcome.expect("the deadline must fire well before the 2s guard");
        match inner {
            Err(message) => assert_eq!(message, "browser write timeout"),
            Ok(step) => panic!("a stalled flush must hit the deadline, got {step:?}"),
        }
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(20),
            "the deadline waited for the injected budget, not fired immediately: {elapsed:?}"
        );
        recorder.release();
    }

    #[tokio::test]
    async fn quota_wait_does_not_consume_the_io_stall_budget() {
        let clock = VirtualClock::new();
        let shaper = Arc::new(GatewayEgressShaper::new(clock.clone()));
        shaper.set_enabled(true);
        // Budget 50 ms; frame 1 drains the bucket, frame 2's quota wait is
        // ~250 ms (> budget). The socket never stalls (readiness/flush Ready),
        // so the quota wait must NOT trip the stall deadline.
        let (mut writer, recorder) =
            build_writer_with_budget(clock, shaper, Duration::from_millis(50));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<GatewayMessage>(4);
        tx.try_send(GatewayMessage::Binary(vec![0u8; GATEWAY_BW_BURST_CAPACITY]))
            .unwrap();
        tx.try_send(GatewayMessage::Binary(vec![0u8; GATEWAY_BW_BURST_CAPACITY]))
            .unwrap();
        drop(tx);
        let committed = tokio::time::timeout(Duration::from_secs(3), async {
            let mut committed = 0;
            while let EgressStep::Committed = writer
                .next_step(&mut rx)
                .await
                .expect("a quota wait must not trip the stall deadline")
            {
                committed += 1;
            }
            committed
        })
        .await
        .expect("both frames commit within the guard");
        assert_eq!(
            committed, 2,
            "both frames commit despite the >budget quota wait"
        );
        assert_eq!(recorder.commits().len(), 2);
    }

    #[tokio::test]
    async fn stall_budget_accumulates_across_branch_drops() {
        let clock = VirtualClock::new();
        let shaper = Arc::new(GatewayEgressShaper::new(clock.clone()));
        shaper.set_enabled(false);
        let (mut writer, recorder) =
            build_writer_with_budget(clock, shaper, Duration::from_millis(80));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<GatewayMessage>(1);
        tx.try_send(GatewayMessage::Text("0.,4.sync;".into()))
            .unwrap();
        drop(tx);
        // The browser never becomes ready. The bridge's select may drop the
        // writer-step future (serving control/cancel instead); the stall
        // budget lives in the adapter, so it accumulates across drops instead
        // of resetting. A fresh timer per drop would let a permanently stalled
        // browser hold the session until expiry.
        recorder.block();
        let mut hit_deadline = false;
        for _ in 0..12 {
            match tokio::time::timeout(Duration::from_millis(30), writer.next_step(&mut rx)).await {
                Ok(Err(message)) => {
                    assert_eq!(message, "browser write timeout");
                    hit_deadline = true;
                    break;
                }
                Ok(Ok(step)) => panic!("a stalled readiness must not commit: {step:?}"),
                Err(_) => {} // still stalled; the future is dropped, retry
            }
        }
        assert!(
            hit_deadline,
            "the stall budget must accumulate across branch drops (80ms < 12x30ms)"
        );
        recorder.release();
    }
}
