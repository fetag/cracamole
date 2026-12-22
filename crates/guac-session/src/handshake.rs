use crate::reader::SessionInput;
use crate::{InstructionReader, Params, SessionError};
use guac_protocol::{Instruction, ProtocolVersion};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

/// guacd waits at most 15 s for each handshake instruction (C `GUACD_TIMEOUT`).
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// What the client told us about itself during the handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientCaps {
    pub optimal_width: u32,
    pub optimal_height: u32,
    pub optimal_dpi: u32,
    pub audio: Vec<String>,
    pub video: Vec<String>,
    pub image: Vec<String>,
    pub timezone: Option<String>,
    /// The client sent the `binary` handshake instruction: image frames may
    /// take the binary channel (raw PNG/JPEG bytes as single units) instead
    /// of `img`/`blob`/`end` text instructions. Off by default — a client
    /// that said nothing gets the text channel, which every Guacamole client
    /// understands.
    pub binary_frames: bool,
    /// The client sent the `webrtc` handshake instruction: the front end can
    /// receive H.264 video over a WebRTC media channel instead of (or in
    /// addition to) Guacamole image instructions. Off by default — a client
    /// that said nothing gets the classic display path. Negotiated like
    /// `binary`: no arguments, presence is opt-in.
    pub webrtc: bool,
    /// The client sent the `vscale` handshake instruction: the front end
    /// understands the VNC transport-scale control and may receive frames at
    /// a capped resolution. Off by default — a client that said nothing (old
    /// web client, the native desktop, a standalone client) is never scaled
    /// and its behaviour is untouched. Negotiated like `binary`: presence is
    /// opt-in. Only the VNC plugin acts on the control instruction; the
    /// capability gates it so a client that did not opt in cannot trigger a
    /// reconfiguration.
    pub vscale: bool,
    /// The client sent the `bwcap` handshake instruction: the front end
    /// understands the VNC bandwidth-cap control (`bwcap on|off`) and may
    /// receive its image payload rate-limited (the 3 Mbps data-saving mode).
    /// Off by default — a client that said nothing is never shaped and its
    /// behaviour is untouched. Negotiated like `vscale`: presence is opt-in,
    /// and only the VNC plugin acts on the control. The shaping itself rides
    /// the binary frame channel (all current web clients announce `binary`);
    /// a text-channel session that somehow negotiated `bwcap` stays on the
    /// explicit reserved path (unshaped, logged) — see the VNC plugin.
    pub bwcap: bool,
}

impl Default for ClientCaps {
    fn default() -> Self {
        Self {
            optimal_width: 1024,
            optimal_height: 768,
            optimal_dpi: 96,
            audio: vec![],
            video: vec![],
            image: vec![],
            timezone: None,
            binary_frames: false,
            webrtc: false,
            vscale: false,
            bwcap: false,
        }
    }
}

impl ClientCaps {
    /// Whether the client announced `image/jpeg` support in its handshake
    /// (`image` instruction). The display layer only takes the lossy JPEG path
    /// when this is true; every other client — including one that announced
    /// nothing — gets lossless PNG, which every Guacamole client understands.
    pub fn supports_jpeg(&self) -> bool {
        self.image.iter().any(|format| format == "image/jpeg")
    }
}

#[derive(Debug)]
pub struct Handshake {
    pub caps: ClientCaps,
    pub params: Params,
    /// Protocol version both sides agreed to speak.
    pub version: ProtocolVersion,
}

/// Server side of the handshake, following C `guac_user_handle_connection`:
/// send `args`; read `size`/`audio`/`video`/`image`/`timezone`/`name`... until `connect`;
/// send `ready`. The `connect` instruction must carry the client version followed by
/// exactly one value per advertised argument.
pub async fn handshake<R, W>(
    reader: &mut InstructionReader<R>,
    writer: &mut W,
    arg_names: &[&str],
    connection_id: &str,
    timeout: Duration,
) -> Result<Handshake, SessionError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut args = vec![ProtocolVersion::LATEST.to_string()];
    args.extend(arg_names.iter().map(|s| s.to_string()));
    writer
        .write_all(&Instruction::new("args", args).encode())
        .await?;
    writer.flush().await?;

    let mut caps = ClientCaps::default();
    let connect = loop {
        let ins = match tokio::time::timeout(timeout, reader.read()).await {
            Err(_) => return Err(SessionError::Timeout),
            Ok(r) => match r?.ok_or(SessionError::Closed)? {
                SessionInput::Instruction(ins) => ins,
                // The binary channel is negotiated by the `binary`
                // instruction below; a frame before that is a protocol
                // violation, not something to silently accept.
                SessionInput::Binary(_) => {
                    return Err(SessionError::Handshake(
                        "binary frame before handshake completed".into(),
                    ))
                }
            },
        };
        let num = |i: usize| ins.args.get(i).and_then(|s| s.parse::<u32>().ok());
        match ins.opcode.as_str() {
            "connect" => break ins,
            "size" => {
                if let (Some(w), Some(h)) = (num(0), num(1)) {
                    caps.optimal_width = w;
                    caps.optimal_height = h;
                }
                if let Some(dpi) = num(2) {
                    caps.optimal_dpi = dpi;
                }
            }
            "audio" => caps.audio = ins.args,
            "video" => caps.video = ins.args,
            "image" => caps.image = ins.args,
            // Presence of the `binary` instruction opts the client into the
            // binary frame channel; arguments are unused (the channel has a
            // single format version).
            "binary" => caps.binary_frames = true,
            // Presence of the `webrtc` instruction opts the client into the
            // H.264 WebRTC media path; like `binary`, arguments are unused.
            "webrtc" => caps.webrtc = true,
            // Presence of the `vscale` instruction opts the client into VNC
            // transport scaling; the mode/target ride a mid-session control
            // instruction, so handshake arguments are unused (presence only).
            "vscale" => caps.vscale = true,
            // Presence of the `bwcap` instruction opts the client into the
            // VNC bandwidth-cap control (3 Mbps data-saving mode); the on/off
            // state rides a mid-session control instruction, so handshake
            // arguments are unused (presence only).
            "bwcap" => caps.bwcap = true,
            "timezone" => caps.timezone = ins.args.into_iter().next().filter(|s| !s.is_empty()),
            // Other handshake-time instructions (e.g. "name") are accepted and ignored.
            other => tracing::debug!(opcode = other, "ignoring handshake instruction"),
        }
    };

    // Same order as C: acknowledge first, then validate the value count.
    writer
        .write_all(&Instruction::new("ready", [connection_id]).encode())
        .await?;
    writer.flush().await?;

    if connect.args.len() != arg_names.len() + 1 {
        return Err(SessionError::Handshake(format!(
            "client returned {} connect values, expected {}",
            connect.args.len(),
            arg_names.len() + 1
        )));
    }

    let client_version =
        ProtocolVersion::parse(&connect.args[0]).unwrap_or(ProtocolVersion::V1_0_0);
    let params = Params::from_pairs(
        arg_names
            .iter()
            .map(|s| s.to_string())
            .zip(connect.args.into_iter().skip(1)),
    );
    Ok(Handshake {
        caps,
        params,
        version: ProtocolVersion::LATEST.negotiate(client_version),
    })
}
