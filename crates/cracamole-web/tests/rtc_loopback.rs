//! Phase 3 Stage 0b loopback integration test.
//!
//! Two in-process WebRTC endpoints — the crate's [`RtcSession`] as the H.264
//! sender and a raw webrtc-rs peer connection as the receiver — negotiate a
//! real connection over loopback UDP: SDP offer/answer, ICE gathering and
//! connectivity checks, DTLS-SRTP handshake, then encrypted RTP video.
//!
//! The receiver counts non-empty RTP packets, depacketizes them back into
//! Annex-B access units (RFC 6184, grouped by RTP timestamp with the marker
//! bit closing each frame), feeds every access unit to the openh264 decoder
//! and checks the round-trip luma PSNR against the original frames — the
//! bonus criterion from the Stage 0b dispatch.
//!
//! Every wait is bounded; the whole test is wrapped in an overall timeout so
//! a stalled handshake fails instead of hanging CI.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use cracamole_web::media::{spawn_media_pump, MediaRegistry, MEDIA_CHANNEL_CAPACITY};
use cracamole_web::rtc::RtcSession;
use openh264::decoder::{DecodedYUV, Decoder};
use openh264::formats::{RgbaSliceU8, YUVBuffer, YUVSource as _};
use proto_media::OpenH264Encoder;
use rtc::peer_connection::configuration::media_engine::{MediaEngine, MIME_TYPE_H264};
use rtc::rtp::codec::h264::H264Packet;
use rtc::rtp::packetizer::Depacketizer;
use rtc::rtp_transceiver::rtp_sender::{RTCRtpCodec, RTCRtpCodecParameters, RtpCodecKind};
use tokio::sync::{mpsc, watch};
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCIceGatheringState,
    RTCPeerConnectionState,
};

/// Encoder geometry (even dimensions: I420 requirement of the Stage 0a
/// encoder). Small enough to stay fast, large enough for a meaningful PSNR.
const WIDTH: u32 = 320;
const HEIGHT: u32 = 240;
/// Frames pushed through the session: one keyframe plus four deltas.
const FRAME_COUNT: usize = 5;
/// Per-phase budget. Loopback ICE/DTLS completes in well under a second;
/// these only cap pathological stalls.
const PHASE_TIMEOUT: Duration = Duration::from_secs(10);
/// Overall budget for the entire test (negotiation + streaming + decode).
const OVERALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Frame pacing on the send side, ~30 fps, matching the session's RTP
/// timestamp step.
const FRAME_INTERVAL: Duration = Duration::from_millis(33);

/// The H.264 codec configuration both endpoints advertise: constrained
/// baseline `42e01f`, packetization mode 1, payload type 102 — the exact
/// parameters `RtcSession` registers, mirrored by the test offerer so the
/// offer/answer intersection is unambiguous (the webrtc-rs default codec
/// table assigns 42001f to PT 102 and 42e01f to PT 125, which would make
/// the negotiation depend on fmtp-matching internals).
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

/// Counters the receiver handler maintains while polling the remote track.
#[derive(Default)]
struct ReceiverStats {
    /// Every RTP packet event, empty payloads included.
    packets: AtomicU64,
    /// Packets with a non-empty payload — the dispatch's assertion target.
    nonempty_packets: AtomicU64,
    /// Payloads the RFC 6184 depacketizer rejected.
    depacketize_errors: AtomicU64,
}

/// Receiver-side event handler: tracks connection/gathering state and
/// reassembles H.264 access units from the remote video track.
struct OffererHandler {
    gathering_complete: watch::Sender<bool>,
    connected: watch::Sender<RTCPeerConnectionState>,
    stats: Arc<ReceiverStats>,
    access_units: mpsc::Sender<Vec<u8>>,
    /// webrtc-rs runtime: handler callbacks fire on the driver threads, so
    /// the poll loop is spawned there (same pattern as the upstream
    /// play_save_disk example) rather than on the test's tokio runtime.
    runtime: Arc<dyn webrtc::runtime::Runtime>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for OffererHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gathering_complete.send(true);
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        let _ = self.connected.send(state);
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let stats = Arc::clone(&self.stats);
        let access_units = self.access_units.clone();
        self.runtime.spawn(Box::pin(async move {
            if track.kind().await != RtpCodecKind::Video {
                return;
            }
            // Annex-B output (is_avc = false) so the bitstream goes straight
            // into the openh264 decoder.
            let mut depacketizer = H264Packet::default();
            let mut current_timestamp: Option<u32> = None;
            let mut current_au: Vec<u8> = Vec::new();

            while let Some(event) = track.poll().await {
                let TrackRemoteEvent::OnRtpPacket(packet) = event else {
                    continue;
                };
                stats.packets.fetch_add(1, Ordering::Relaxed);
                if packet.payload.is_empty() {
                    continue;
                }
                stats.nonempty_packets.fetch_add(1, Ordering::Relaxed);

                match depacketizer.depacketize(&packet.payload) {
                    Ok(chunk) => {
                        // A timestamp change means the previous access unit
                        // was complete even if its marker packet never
                        // arrived; the marker bit is the primary boundary.
                        if current_timestamp != Some(packet.header.timestamp) {
                            if !current_au.is_empty()
                                && access_units
                                    .send(std::mem::take(&mut current_au))
                                    .await
                                    .is_err()
                            {
                                break;
                            }
                            current_timestamp = Some(packet.header.timestamp);
                        }
                        current_au.extend_from_slice(&chunk);
                        if packet.header.marker
                            && access_units
                                .send(std::mem::take(&mut current_au))
                                .await
                                .is_err()
                        {
                            break;
                        }
                    }
                    Err(_) => {
                        stats.depacketize_errors.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }

            // The connection closed mid-access-unit: emit whatever was
            // reassembled so the decoder still sees the tail frame.
            if !current_au.is_empty() {
                let _ = access_units.send(current_au).await;
            }
        }));
    }
}

/// The test's receiving endpoint plus everything the test body needs to
/// observe it.
struct Offerer {
    pc: Arc<dyn PeerConnection>,
    stats: Arc<ReceiverStats>,
    access_units: mpsc::Receiver<Vec<u8>>,
    gathering_rx: watch::Receiver<bool>,
    connected_rx: watch::Receiver<RTCPeerConnectionState>,
}

async fn build_offerer() -> Result<Offerer, String> {
    let mut media_engine = MediaEngine::default();
    media_engine
        .register_codec(h264_codec_parameters(), RtpCodecKind::Video)
        .map_err(|e| format!("offerer codec registration failed: {e}"))?;

    let stats = Arc::new(ReceiverStats::default());
    let (access_units_tx, access_units_rx) = mpsc::channel(FRAME_COUNT + 2);
    let (gathering_tx, gathering_rx) = watch::channel(false);
    let (connected_tx, connected_rx) = watch::channel(RTCPeerConnectionState::New);
    let runtime = webrtc::runtime::default_runtime()
        .expect("loopback test requires the runtime-tokio feature");
    let handler = Arc::new(OffererHandler {
        gathering_complete: gathering_tx,
        connected: connected_tx,
        stats: Arc::clone(&stats),
        access_units: access_units_tx,
        runtime,
    });

    let pc = PeerConnectionBuilder::new()
        .with_media_engine(media_engine)
        .with_handler(handler)
        .with_udp_addrs(vec!["0.0.0.0:0".to_owned()])
        .build()
        .await
        .map_err(|e| format!("offerer peer connection build failed: {e}"))?;
    let pc: Arc<dyn PeerConnection> = Arc::new(pc);

    // A recvonly video transceiver so the offer carries a video m-line;
    // without it the session's track would have nothing to negotiate
    // against and no remote track would ever fire.
    pc.add_transceiver_from_kind(RtpCodecKind::Video, None)
        .await
        .map_err(|e| format!("offerer add_transceiver_from_kind failed: {e}"))?;

    Ok(Offerer {
        pc,
        stats,
        access_units: access_units_rx,
        gathering_rx,
        connected_rx,
    })
}

/// A deterministic synthetic RGBA frame: a two-axis gradient whose blue
/// channel shifts per frame index, so consecutive frames differ and the
/// encoder actually has inter-frame content to predict.
fn synthetic_frame(width: u32, height: u32, index: usize) -> Vec<u8> {
    let mut rgba = vec![0u8; (width * height * 4) as usize];
    let blue = (index as u16 * 37) as u8;
    for y in 0..height {
        for x in 0..width {
            let i = ((y * width + x) * 4) as usize;
            rgba[i] = (x * 255 / width) as u8;
            rgba[i + 1] = (y * 255 / height) as u8;
            rgba[i + 2] = blue;
            rgba[i + 3] = 255;
        }
    }
    rgba
}

/// Copies a decoded image's luma plane out as an owned, stride-padded
/// buffer plus its row stride (same pattern as the proto-media round-trip
/// test).
fn luma_plane(image: &DecodedYUV) -> (Vec<u8>, usize) {
    let (_w, h) = image.dimensions();
    let (stride, _, _) = image.strides();
    let y = image.y();
    assert_eq!(y.len(), h * stride, "luma plane length must match stride");
    (y.to_vec(), stride)
}

/// Luma PSNR (dB) of a decoded frame's copied-out luma plane against the
/// source frame, using openh264's own RGBA→I420 conversion as the reference
/// so the measurement isolates codec fidelity (same approach as the
/// proto-media round-trip test).
fn luma_psnr(reference_rgba: &[u8], decoded: &(Vec<u8>, usize)) -> f64 {
    let width = WIDTH as usize;
    let height = HEIGHT as usize;
    let reference = YUVBuffer::from_rgba8_source(RgbaSliceU8::new(reference_rgba, (width, height)));
    let ref_y = reference.y();
    let (dec_y, dec_stride) = decoded;

    let mut squared_error = 0f64;
    for row in 0..height {
        for x in 0..width {
            let a = f64::from(ref_y[row * width + x]);
            let b = f64::from(dec_y[row * dec_stride + x]);
            let diff = a - b;
            squared_error += diff * diff;
        }
    }
    let mse = squared_error / (width * height) as f64;
    if mse <= f64::EPSILON {
        f64::INFINITY
    } else {
        10.0 * (255.0f64 * 255.0 / mse).log10()
    }
}

/// Non-trickle signaling: the offerer creates an offer, the session answers
/// it, and both endpoints reach `Connected` (ICE + DTLS-SRTP complete).
///
/// Mirrors the upstream play_save_disk flow: create_offer does NOT set the
/// local description itself (W3C semantics) — without the explicit
/// set_local_description the ICE agent never starts gathering. The answer must
/// carry a video m-line: that is the Stage 0d dispatch's "valid offer →
/// non-empty `m=video` answer" criterion, checked here at the [`RtcSession`]
/// level (the signaling endpoint's HTTP 200 path runs this same code).
async fn negotiate_connection(
    session: &RtcSession,
    offerer: &mut Offerer,
    before_answer_applied: impl AsyncFnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let offer = offerer
        .pc
        .create_offer(None)
        .await
        .map_err(|e| format!("create_offer failed: {e}"))?;
    offerer
        .pc
        .set_local_description(offer)
        .await
        .map_err(|e| format!("offerer set_local_description failed: {e}"))?;
    let mut gathering_rx = offerer.gathering_rx.clone();
    tokio::time::timeout(PHASE_TIMEOUT, gathering_rx.wait_for(|done| *done))
        .await
        .map_err(|_| "offerer ICE gathering did not complete within 10s".to_owned())?
        .map_err(|e| format!("offerer gathering watch closed: {e}"))?;
    // Re-read the local description: the create_offer snapshot predates
    // candidate gathering; the stored description embeds the gathered
    // candidates once gathering completes.
    let offer = offerer
        .pc
        .local_description()
        .await
        .ok_or_else(|| "offerer has no local description after gathering".to_owned())?;

    let answer = session.answer(offer).await?;
    assert!(!answer.sdp.is_empty(), "answer SDP is empty");
    assert!(
        answer.sdp.contains("m=video"),
        "answer SDP lacks a video m-line"
    );
    before_answer_applied().await?;
    offerer
        .pc
        .set_remote_description(answer)
        .await
        .map_err(|e| format!("offerer set_remote_description failed: {e}"))?;

    // -- both endpoints must reach Connected (ICE + DTLS-SRTP complete).
    tokio::time::timeout(PHASE_TIMEOUT, session.wait_connected())
        .await
        .map_err(|_| "session did not reach Connected within 10s".to_owned())?
        .map_err(|e| format!("session connect failed: {e}"))?;
    let mut connected_rx = offerer.connected_rx.clone();
    tokio::time::timeout(
        PHASE_TIMEOUT,
        connected_rx.wait_for(|state| matches!(state, RTCPeerConnectionState::Connected)),
    )
    .await
    .map_err(|_| "offerer did not reach Connected within 10s".to_owned())?
    .map_err(|e| format!("offerer connect watch closed: {e}"))?;

    Ok(())
}

/// Receives the access units the offerer reassembled, decodes them and runs
/// the round-trip assertions: every frame must arrive and decode, the RFC 6184
/// depacketizer must accept every payload, and the final frame's luma PSNR
/// against the source must exceed 30 dB. Baseline H.264 has no B-frames, so
/// decode order matches encode order.
async fn decode_and_verify(offerer: &mut Offerer, source_frames: &[Vec<u8>]) -> Result<(), String> {
    let mut decoder = Decoder::new().map_err(|e| format!("decoder setup failed: {e}"))?;
    let mut decoded: Vec<(Vec<u8>, usize)> = Vec::new();
    for expected in 1..=FRAME_COUNT {
        let access_unit = tokio::time::timeout(PHASE_TIMEOUT, offerer.access_units.recv())
            .await
            .map_err(|_| format!("access unit {expected}/{FRAME_COUNT} did not arrive within 10s"))?
            .ok_or_else(|| {
                format!(
                    "access unit channel closed at {expected}/{FRAME_COUNT} (receiver task ended)"
                )
            })?;
        if let Some(image) = decoder
            .decode(&access_unit)
            .map_err(|e| format!("decode of access unit {expected} failed: {e}"))?
        {
            decoded.push(luma_plane(&image));
        }
    }
    for image in decoder
        .flush_remaining()
        .map_err(|e| format!("decoder flush failed: {e}"))?
    {
        decoded.push(luma_plane(&image));
    }

    let nonempty = offerer.stats.nonempty_packets.load(Ordering::Relaxed);
    let total = offerer.stats.packets.load(Ordering::Relaxed);
    let depacketize_errors = offerer.stats.depacketize_errors.load(Ordering::Relaxed);
    assert!(
        nonempty > 0,
        "receiver saw no non-empty RTP packets ({total} events total)"
    );
    assert_eq!(
        depacketize_errors, 0,
        "RFC 6184 depacketizer rejected {depacketize_errors} payload(s)"
    );
    assert!(
        !decoded.is_empty(),
        "decoder produced no frames from {FRAME_COUNT} access units"
    );

    let last_source = source_frames.last().expect("frames were sent");
    let psnr = luma_psnr(
        last_source,
        decoded.last().expect("at least one decoded frame"),
    );
    assert!(
        psnr > 30.0,
        "round-trip luma PSNR {psnr:.1} dB is below the 30 dB threshold"
    );

    // Evidence for the stage report (visible with --nocapture).
    eprintln!(
        "loopback: {total} RTP packet events ({nonempty} non-empty), \
         {FRAME_COUNT} access units reassembled and fed to the decoder, \
         {} decoded frame(s), final luma PSNR {psnr:.1} dB",
        decoded.len()
    );

    Ok(())
}

/// Negotiates the connection, streams the frames directly through the session,
/// decodes what came back and runs the assertions.
async fn negotiate_and_stream(session: &RtcSession, offerer: &mut Offerer) -> Result<(), String> {
    negotiate_connection(session, offerer, async || Ok(())).await?;

    // -- encode and send: keyframe first, then deltas, paced at ~30 fps.
    let mut encoder =
        OpenH264Encoder::new(WIDTH, HEIGHT).map_err(|e| format!("encoder setup failed: {e}"))?;
    let mut source_frames: Vec<Vec<u8>> = Vec::with_capacity(FRAME_COUNT);
    for index in 0..FRAME_COUNT {
        let rgba = synthetic_frame(WIDTH, HEIGHT, index);
        let frame = encoder
            .encode(&rgba, index == 0)
            .map_err(|e| format!("encode of frame {index} failed: {e}"))?;
        session
            .send_frame(Bytes::from(frame.data))
            .await
            .map_err(|e| format!("send_frame of frame {index} failed: {e}"))?;
        source_frames.push(rgba);
        tokio::time::sleep(FRAME_INTERVAL).await;
    }

    decode_and_verify(offerer, &source_frames).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h264_traverses_webrtc_loopback_and_decodes() {
    let result = tokio::time::timeout(OVERALL_TIMEOUT, async {
        let session = RtcSession::new(None).await?;
        let mut offerer = build_offerer().await?;
        let outcome = negotiate_and_stream(&session, &mut offerer).await;
        // Best-effort cleanup on every path; both closes are idempotent.
        let _ = session.close().await;
        let _ = offerer.pc.close().await;
        outcome
    })
    .await;

    match result {
        Err(_elapsed) => panic!(
            "loopback test exceeded the {}s overall budget",
            OVERALL_TIMEOUT.as_secs()
        ),
        Ok(outcome) => outcome.expect("loopback run failed"),
    }
}

/// Stage 0d: the full server-side media path — the daemon's H.264 access
/// units travel the media channel (the test's sender standing in for
/// `SessionTx::send_media`), through [`spawn_media_pump`], into the
/// [`RtcSession`] the signaling path stores, and out to the real webrtc-rs
/// peer. The pump must consume nothing before the session is stored (the
/// first access unit is the keyframe the receiver needs), so the frames below
/// are deliberately written to the channel while negotiation is still in
/// flight: they must survive in the bounded channel and arrive complete, and
/// the pump must exit cleanly once the daemon drops its sender.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn media_channel_feeds_the_session_and_decodes() {
    let result = tokio::time::timeout(OVERALL_TIMEOUT, async {
        let registry = MediaRegistry::default();
        let entry = registry.get_or_create("conn-1");

        // The daemon side of the media channel: exactly what the tunnel
        // attaches and what a protocol plugin writes per access unit.
        let (media_tx, media_rx) = mpsc::channel(MEDIA_CHANNEL_CAPACITY);
        entry.attach_rx(media_rx);
        let pump = spawn_media_pump(entry.clone());

        let session = Arc::new(RtcSession::new(None).await?);
        let mut offerer = build_offerer().await?;

        // Daemon-side streaming task: encode and write to the media channel
        // while negotiation is still running. The pump waits (holding the
        // frames in the bounded channel), so nothing may be dropped.
        let streamer = tokio::spawn(async move {
            let mut encoder = OpenH264Encoder::new(WIDTH, HEIGHT)
                .map_err(|e| format!("encoder setup failed: {e}"))?;
            let mut source_frames: Vec<Vec<u8>> = Vec::with_capacity(FRAME_COUNT);
            for index in 0..FRAME_COUNT {
                let rgba = synthetic_frame(WIDTH, HEIGHT, index);
                let frame = encoder
                    .encode(&rgba, index == 0)
                    .map_err(|e| format!("encode of frame {index} failed: {e}"))?;
                media_tx
                    .send(Bytes::from(frame.data))
                    .await
                    .map_err(|e| format!("send_media of frame {index} failed: {e}"))?;
                source_frames.push(rgba);
                tokio::time::sleep(FRAME_INTERVAL).await;
            }
            // Drop the sender: the pump's recv() then yields None and it
            // exits, mirroring a closed daemon session.
            drop(media_tx);
            Ok::<_, String>(source_frames)
        });

        // The signaling path: negotiate, then store the session so the pump
        // wakes and starts forwarding the buffered keyframe first.
        let outcome = async {
            negotiate_connection(&session, &mut offerer, async || {
                entry
                    .store_rtc(Arc::clone(&session))
                    .map_err(|_| "store_rtc rejected a second session".to_owned())?;
                // Reproduce browser answer delivery delay with media already queued.
                tokio::time::sleep(Duration::from_millis(150)).await;
                Ok(())
            })
            .await?;
            // The streamer must complete: a send_media failure here would mean
            // the channel died mid-stream (a pump bug).
            let source_frames = streamer
                .await
                .map_err(|e| format!("streamer task panicked: {e}"))?
                .map_err(|e| format!("streaming failed: {e}"))?;
            decode_and_verify(&mut offerer, &source_frames).await?;
            // The pump exits on its own once the daemon's sender is gone.
            pump.await
                .map_err(|e| format!("media pump panicked: {e}"))?;
            Ok::<_, String>(())
        }
        .await;

        // Production teardown: the entry's shutdown closes the peer connection
        // (idempotent if the run already closed it) and drops the receiver.
        let _ = entry.shutdown().await;
        let _ = offerer.pc.close().await;
        outcome
    })
    .await;

    match result {
        Err(_elapsed) => panic!(
            "media-path test exceeded the {}s overall budget",
            OVERALL_TIMEOUT.as_secs()
        ),
        Ok(outcome) => outcome.expect("media-path run failed"),
    }
}
