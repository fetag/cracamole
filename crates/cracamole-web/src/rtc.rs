//! Server-side H.264 WebRTC sender session (Phase 3 Stage 0b).
//!
//! [`RtcSession`] wraps a webrtc-rs [`PeerConnection`] configured to send a
//! single constrained-baseline H.264 video track: a browser (or any WebRTC
//! peer) offers, this session answers, and callers push H.264 Annex-B access
//! units produced by `proto_media::VideoEncoder` implementations via
//! [`RtcSession::send_frame`]. RTP packetization (RFC 6184), DTLS-SRTP and
//! ICE are handled by webrtc-rs; this module only owns the session lifecycle
//! and the negotiated payload type.
//!
//! Scope notes for Stage 0b:
//! - No HTTP/WS signaling endpoint yet (Stage 0c): [`RtcSession::answer`]
//!   implements the non-trickle flow from the Stage 0b design — it waits for
//!   ICE gathering to complete so the returned SDP carries every host
//!   candidate. Gathered candidates are additionally exposed through
//!   [`RtcSession::subscribe_ice_candidates`] for callers that want to
//!   trickle them (and for the loopback test).
//! - Binding address is `0.0.0.0:0`; the production address selection belongs
//!   to Stage 0c.
//! - ICE servers: none by default (loopback/LAN host candidates only). When
//!   the operator configured a TURN relay (`crate::TurnConfig`, from
//!   `CRACAMOLE_TURN_*`), the session also gathers relay candidates through
//!   it — the traversal path for browsers behind an NPM that only forwards
//!   TCP/HTTPS.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use rtc::interceptor::Registry;
use rtc::media::Sample;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtc::peer_connection::configuration::media_engine::{MediaEngine, MIME_TYPE_H264};
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RtpCodecKind,
};
use rtc::rtp_transceiver::PayloadType;
use tokio::sync::{broadcast, watch};
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfiguration,
    RTCConfigurationBuilder, RTCIceCandidateInit, RTCIceGatheringState, RTCIceServer,
    RTCPeerConnectionIceEvent, RTCPeerConnectionState,
};
use webrtc::rtp_transceiver::RtpSender;
use webrtc::runtime::default_runtime;

use crate::TurnConfig;

/// RTP packetization frame duration handed to the track: ~30 fps, matching
/// the upstream webrtc-rs H.26x example. Each [`RtcSession::send_frame`]
/// advances the RTP timestamp by `duration * 90 kHz`, which keeps one
/// access unit per RTP timestamp for receivers that regroup by timestamp.
const FRAME_DURATION: Duration = Duration::from_millis(33);

/// Upper bound for waiting on ICE gathering completion inside
/// [`RtcSession::answer`]. Loopback/LAN host-candidate gathering finishes in
/// milliseconds; this only caps pathological stalls.
const GATHER_TIMEOUT: Duration = Duration::from_secs(5);

/// Constrained-baseline H.264 (profile-level-id `42e01f`), the configuration
/// browsers accept for WebRTC video. Payload type 102 and
/// `packetization-mode=1` per the Stage 0b design.
fn h264_codec_parameters() -> RTCRtpCodecParameters {
    RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: 90000,
            channels: 0,
            sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                .to_owned(),
            rtcp_feedback: vec![],
        },
        payload_type: 102,
    }
}

/// Event handler for the session's [`PeerConnection`].
///
/// Every callback runs on the webrtc-rs reactor thread, so all signaling is
/// non-blocking (`try_send` / `send` on watch/broadcast); channels are sized
/// generously and the gathered-candidate stream is best-effort by design —
/// the complete SDP returned by [`RtcSession::answer`] carries the same
/// candidates.
struct SessionHandler {
    gathered: watch::Sender<bool>,
    connection_state: watch::Sender<RTCPeerConnectionState>,
    ice_candidates: broadcast::Sender<RTCIceCandidateInit>,
}

#[async_trait]
impl PeerConnectionEventHandler for SessionHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        tracing::info!("webrtc ICE gathering state: {state}");
        if state == RTCIceGatheringState::Complete {
            // watch::send stores the value unconditionally; a completion that
            // lands before `answer` starts waiting is still observed.
            let _ = self.gathered.send(true);
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        tracing::info!("webrtc connection state: {state}");
        let _ = self.connection_state.send(state);
    }

    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        if let Ok(init) = event.candidate.to_json() {
            let _ = self.ice_candidates.send(init);
        }
    }
}

/// A server-side WebRTC session that sends one H.264 video track.
///
/// Lifecycle: [`RtcSession::new`] → peer offer in,
/// [`RtcSession::answer`] out (plus optional candidate trickle through
/// [`RtcSession::add_ice_candidate`] / [`RtcSession::subscribe_ice_candidates`])
/// → [`RtcSession::wait_connected`] → [`RtcSession::send_frame`] per encoded
/// frame → [`RtcSession::close`]. All methods return `Result<_, String>`;
/// nothing panics on malformed input or a dead peer.
pub struct RtcSession {
    pc: Arc<dyn PeerConnection>,
    sender: Arc<dyn RtpSender>,
    track: Arc<TrackLocalStaticSample>,
    ssrc: u32,
    /// Negotiated payload type, resolved lazily on the first successful
    /// [`RtcSession::send_frame`] (which happens after `answer`, when the
    /// sender's codecs are settled) and cached thereafter.
    payload_type: std::sync::Mutex<Option<PayloadType>>,
    gathered_rx: watch::Receiver<bool>,
    connection_state_rx: watch::Receiver<RTCPeerConnectionState>,
    ice_candidate_tx: broadcast::Sender<RTCIceCandidateInit>,
}

/// The ICE configuration for a TURN-configured session: one ICE server
/// carrying every configured TURN URL plus its credentials. webrtc-rs parses
/// the URLs and rejects empty TURN credentials during gathering; the startup
/// config (`crate::config::WebRtcConfig`) already refuses those, so this only
/// hands the validated values over.
fn ice_configuration(turn: &TurnConfig) -> RTCConfiguration {
    RTCConfigurationBuilder::new()
        .with_ice_servers(vec![RTCIceServer {
            urls: turn.urls.clone(),
            username: turn.username.clone(),
            credential: turn.credential.clone(),
        }])
        .build()
}

impl RtcSession {
    /// Creates a session that sends a constrained-baseline H.264 video track.
    ///
    /// The peer connection binds `0.0.0.0:0` (loopback UDP for the Stage 0b
    /// test; production address selection is Stage 0c). `turn` is the
    /// operator-configured relay (`None` = host candidates only, the original
    /// behaviour). No offer has been processed yet — call
    /// [`RtcSession::answer`] with the peer's offer.
    pub async fn new(turn: Option<TurnConfig>) -> Result<Self, String> {
        let mut media_engine = MediaEngine::default();
        media_engine
            .register_codec(h264_codec_parameters(), RtpCodecKind::Video)
            .map_err(|e| format!("H.264 codec registration failed: {e}"))?;
        let registry = register_default_interceptors(Registry::new(), &mut media_engine)
            .map_err(|e| format!("interceptor registration failed: {e}"))?;

        let (gathered_tx, gathered_rx) = watch::channel(false);
        let (connection_state_tx, connection_state_rx) =
            watch::channel(RTCPeerConnectionState::New);
        let (ice_candidate_tx, _) = broadcast::channel(64);
        let handler = Arc::new(SessionHandler {
            gathered: gathered_tx,
            connection_state: connection_state_tx,
            ice_candidates: ice_candidate_tx.clone(),
        });

        let runtime = default_runtime()
            .ok_or_else(|| "no WebRTC async runtime compiled in (need runtime-tokio)".to_owned())?;
        let mut builder = PeerConnectionBuilder::new()
            .with_media_engine(media_engine)
            .with_interceptor_registry(registry)
            .with_handler(handler)
            .with_runtime(runtime)
            .with_udp_addrs(vec!["0.0.0.0:0".to_owned()]);
        // TURN relay (internet traversal): with one configured, the session
        // also gathers relay candidates. The log line counts URLs only — the
        // URLs' hostnames identify the relay and the credential is a secret,
        // neither belongs in the log.
        if let Some(turn) = &turn {
            tracing::info!("WebRTC ICE configured with {} TURN URL(s)", turn.urls.len());
            builder = builder.with_configuration(ice_configuration(turn));
        }
        let pc = builder
            .build()
            .await
            .map_err(|e| format!("peer connection build failed: {e}"))?;
        let pc: Arc<dyn PeerConnection> = Arc::new(pc);

        let ssrc = rand::random::<u32>();
        let track = Arc::new(
            TrackLocalStaticSample::new(
                Instant::now(),
                MediaStreamTrack::new(
                    "cracamole-video".to_owned(),
                    "cracamole-video".to_owned(),
                    "cracamole-video".to_owned(),
                    RtpCodecKind::Video,
                    vec![RTCRtpEncodingParameters {
                        rtp_coding_parameters: RTCRtpCodingParameters {
                            ssrc: Some(ssrc),
                            ..Default::default()
                        },
                        codec: h264_codec_parameters().rtp_codec,
                        ..Default::default()
                    }],
                ),
            )
            .map_err(|e| format!("video track construction failed: {e}"))?,
        );
        let sender = pc
            .add_track(Arc::clone(&track) as Arc<dyn TrackLocal>)
            .await
            .map_err(|e| format!("add_track failed: {e}"))?;

        Ok(Self {
            pc,
            sender,
            track,
            ssrc,
            payload_type: std::sync::Mutex::new(None),
            gathered_rx,
            connection_state_rx,
            ice_candidate_tx,
        })
    }

    /// Processes the peer's offer and returns the answer SDP.
    ///
    /// Implements `set_remote_description` → `create_answer` →
    /// `set_local_description`, then waits (bounded by the 5 s
    /// `GATHER_TIMEOUT`) for ICE gathering to complete so the returned
    /// description carries every gathered host candidate. Candidates
    /// gathered meanwhile are also available through
    /// [`RtcSession::subscribe_ice_candidates`].
    pub async fn answer(
        &self,
        offer: RTCSessionDescription,
    ) -> Result<RTCSessionDescription, String> {
        self.pc
            .set_remote_description(offer)
            .await
            .map_err(|e| format!("set_remote_description failed: {e}"))?;
        let answer = self
            .pc
            .create_answer(None)
            .await
            .map_err(|e| format!("create_answer failed: {e}"))?;
        self.pc
            .set_local_description(answer)
            .await
            .map_err(|e| format!("set_local_description failed: {e}"))?;

        // Wait for ICE gathering to complete. This deliberately uses
        // `changed()` + `borrow_and_update()` rather than `wait_for`:
        // `wait_for` returns a `watch::Ref` (which holds a
        // `std::sync::RwLockReadGuard`) that is not `Send`. Leaking that type
        // into this future would make the Stage 0d signaling handler
        // non-`Send` (axum's `Handler` requires it), so the wait is written so
        // the `Ref` is dereferenced to a plain `bool` and dropped inside the
        // loop, and the wrapped future's output is `Result<(), String>` — no
        // non-`Send` type is ever bound or held across an await. The clone of
        // the receiver checks the current value first (`borrow_and_update`),
        // so a gathering-complete that landed before this call is still
        // observed. The clone is moved into the wrapped future and must outlive
        // the wait.
        let mut gathered_rx = self.gathered_rx.clone();
        let gathered = tokio::time::timeout(GATHER_TIMEOUT, async move {
            loop {
                if *gathered_rx.borrow_and_update() {
                    return Ok::<(), String>(());
                }
                gathered_rx.changed().await.map_err(|e| e.to_string())?;
            }
        })
        .await;
        match gathered {
            Err(_elapsed) => {
                return Err("ICE gathering did not complete within 5s".to_owned());
            }
            Ok(Err(e)) => return Err(e),
            Ok(Ok(())) => {}
        }

        self.pc
            .local_description()
            .await
            .ok_or_else(|| "no local description after answer".to_owned())
    }

    /// Adds one remote ICE candidate (trickle path from the peer).
    pub async fn add_ice_candidate(&self, candidate: RTCIceCandidateInit) -> Result<(), String> {
        self.pc
            .add_ice_candidate(candidate)
            .await
            .map_err(|e| format!("add_ice_candidate failed: {e}"))
    }

    /// Subscribes to the session's own gathered ICE candidates, for callers
    /// that trickle them to the peer (Stage 0c signaling) or test them.
    ///
    /// Best-effort: a slow subscriber may miss candidates (the broadcast
    /// channel drops for lagging receivers). The SDP from
    /// [`RtcSession::answer`] carries the same candidates, so completeness
    /// does not depend on this stream.
    pub fn subscribe_ice_candidates(&self) -> broadcast::Receiver<RTCIceCandidateInit> {
        self.ice_candidate_tx.subscribe()
    }

    /// Resolves once the peer connection reaches `Connected`.
    ///
    /// Callers own the timeout (the Stage 0b loopback test wraps this in a
    /// 10 s budget); the watch itself waits indefinitely, so a peer that
    /// never connects is the caller's failure to bound.
    pub async fn wait_connected(&self) -> Result<(), String> {
        let mut rx = self.connection_state_rx.clone();
        rx.wait_for(|state| matches!(state, RTCPeerConnectionState::Connected))
            .await
            .map(|_state| ())
            .map_err(|e| format!("connection state watch closed: {e}"))
    }

    /// Sends one H.264 Annex-B access unit (a complete encoded frame, e.g.
    /// from `proto_media::VideoEncoder::encode_async`).
    ///
    /// webrtc-rs packetizes it per RFC 6184 (single-NALU / FU-A fragmentation
    /// is handled by the track's built-in H.264 payloader); callers pass the
    /// bitstream unfragmented. The payload type is resolved from the
    /// negotiated sender codecs on first use (i.e. after `answer`) and
    /// cached.
    pub async fn send_frame(&self, h264: Bytes) -> Result<(), String> {
        let payload_type = self.negotiated_payload_type().await?;
        self.track
            .sample_writer(self.ssrc, payload_type)
            .write_sample(&Sample {
                data: h264,
                duration: FRAME_DURATION,
                ..Sample::new(Instant::now())
            })
            .await
            .map_err(|e| format!("write_sample failed: {e}"))
    }

    /// Closes the peer connection (idempotent; pending sends fail).
    pub async fn close(&self) -> Result<(), String> {
        self.pc
            .close()
            .await
            .map_err(|e| format!("peer connection close failed: {e}"))
    }

    /// The negotiated payload type for the video track, resolved lazily and
    /// cached. Errors until `answer` has settled the sender's codecs.
    async fn negotiated_payload_type(&self) -> Result<PayloadType, String> {
        {
            let cached = *self
                .payload_type
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(payload_type) = cached {
                return Ok(payload_type);
            }
        }
        let payload_type = self
            .sender
            .get_parameters()
            .await
            .map_err(|e| format!("sender get_parameters failed: {e}"))?
            .rtp_parameters
            .codecs
            .first()
            .map(|codec| codec.payload_type)
            .ok_or_else(|| "sender has no negotiated codec (answer first?)".to_owned())?;
        *self
            .payload_type
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(payload_type);
        Ok(payload_type)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The TURN configuration must reach the peer connection's ICE servers
    /// verbatim (URLs, username, credential) — a dropped credential would
    /// surface as webrtc-rs' `ErrNoTurnCredentials` during gathering, far
    /// from the misconfiguration that caused it.
    #[test]
    fn ice_configuration_carries_the_turn_server() {
        let turn = TurnConfig {
            urls: vec![
                "turn:turn.example.com:3478?transport=udp".to_owned(),
                "turns:turn.example.com:5349".to_owned(),
            ],
            username: "relay-user".to_owned(),
            credential: "relay-cred".to_owned(),
        };
        let configuration = ice_configuration(&turn);
        let servers = configuration.ice_servers();
        assert_eq!(servers.len(), 1, "one ICE server carries every URL");
        assert_eq!(
            servers[0],
            RTCIceServer {
                urls: vec![
                    "turn:turn.example.com:3478?transport=udp".to_owned(),
                    "turns:turn.example.com:5349".to_owned(),
                ],
                username: "relay-user".to_owned(),
                credential: "relay-cred".to_owned(),
            }
        );
    }
}
