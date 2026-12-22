// WebRTC media path (Phase 3 Stage 0e): once the tunnel is connected,
// negotiate a receive-only H.264 peer connection against the daemon
// signaling endpoint. The decoded stream renders through the video view
// (video-view.js), which lays it out with the shared display fit. The
// caller (guac.js) only attempts this for RDP — since the VNC
// direct-WebSocket change, VNC sessions run on the classic path by design
// (the browser never asks, and the server gates a stale `?webrtc=1` VNC
// upgrade back to classic).
//
// Signaling is non-trickle, matching the server: the browser waits for ICE
// gathering to finish, posts the complete offer to
// POST /api/connections/{id}/webrtc (through api.js — same origin, cookie,
// timeout, error normalisation, per web/GUIDELINES.md §4.5) and applies the
// answer, which already carries every host candidate. Any failure (no
// RTCPeerConnection, signaling error, ICE failure, or the overall 8-second
// budget without a connected peer and a video track) calls onFail() — but
// only while the session is still waiting on the media path: a session
// that delivers classic frames over the tunnel itself (e.g. an RDP session
// over a backend with no media channel) cancels the pending attempt through
// cancelForClassic() instead — no onFail(), no reopen, the working canvas is
// kept. onFail()'s reopen-without-webrtc remains the remedy for genuine
// negotiation failures on sessions that never reached the canvas.

import { api } from '../api.js';
import { createVideoView } from './video-view.js';

// Overall budget: offer → answer → ICE/DTLS connect → first track.
const OFFER_TIMEOUT_MS = 8000;

/**
 * Reorder codec parameters so H.264 comes first. The daemon registers
 * constrained-baseline H.264 only, so any sane offer would negotiate it
 * anyway; this only removes the ambiguity. Other codecs keep their relative
 * order as fallbacks. Pure and exported for unit tests.
 *
 * @param {!Array<{mimeType:string}>} codecs
 * @returns {!Array<{mimeType:string}>}
 */
export function h264Preferred(codecs) {
  const list = Array.isArray(codecs) ? codecs : [];
  const preferred = [];
  const others = [];
  for (const codec of list) {
    const mime = typeof codec?.mimeType === 'string' ? codec.mimeType : '';
    if (mime.toLowerCase() === 'video/h264') preferred.push(codec);
    else others.push(codec);
  }
  return preferred.concat(others);
}

/**
 * The signaling path below `/api`, with the connection id percent-encoded.
 * Pure and exported for unit tests.
 *
 * @param {string} connectionId
 * @returns {string}
 */
export function signalPath(connectionId) {
  return '/connections/' + encodeURIComponent(connectionId) + '/webrtc';
}

/**
 * Extract the answer SDP from the signaling response. The endpoint answers
 * 200 with {"sdp": "..."}; anything else (empty, wrong type, missing) is a
 * failure the caller must treat as onFail. Pure and exported for unit tests.
 *
 * @param {*} payload
 * @returns {?string}
 */
export function parseAnswer(payload) {
  const sdp = payload && typeof payload === 'object' ? payload.sdp : undefined;
  return typeof sdp === 'string' && sdp.length > 0 ? sdp : null;
}

/**
 * Start the WebRTC negotiation for one connected session.
 *
 * @param {object} options
 * @param {string} options.connectionId
 * @param {HTMLElement} options.mount  element that receives the <video>
 * @param {() => string} [options.getFitMode]  the session's current display
 *     mode for the shared video fit ('fit' | 'actual' | 'shrink')
 * @param {() => void} options.onFail  negotiation failed; reopen without webrtc
 * @param {(video:HTMLVideoElement) => void} options.onReady  the stream renders
 * @returns {{stop: () => void, refit: () => void}}  stop() closes the peer
 *     connection and removes the video; refit() re-lays the video out with
 *     the current display mode; both are safe to call multiple times and
 *     after settle
 */
export function startWebRTC({ connectionId, tunnelId, mount, getFitMode, onFail, onReady }) {
  let stopped = false;
  let settled = false;
  let pc = null;
  let timer = null;
  let gatheringCleanup = null;
  let trackReceived = false;

  // The video view lays the stream out with the shared display fit (the
  // session's current mode) and reports every layout attempt back through
  // ready().
  const view = createVideoView(mount, () => ready(), getFitMode);

  const clearTimer = () => {
    if (timer !== null) {
      window.clearTimeout(timer);
      timer = null;
    }
  };

  const closePeer = () => {
    if (!pc) return;
    if (gatheringCleanup) {
      gatheringCleanup();
      gatheringCleanup = null;
    }
    pc.ontrack = null;
    pc.onconnectionstatechange = null;
    pc.oniceconnectionstatechange = null;
    pc.close();
    pc = null;
  };

  const fail = () => {
    if (stopped) return;
    stop();
    onFail();
  };

  const ready = () => {
    if (stopped || settled || !trackReceived || !pc) return;
    if (pc.connectionState !== 'connected') return;
    // Require real frame dimensions: a peer that connects but never delivers
    // a frame would otherwise hide the canvas and show a black video; with
    // this gate such a session runs out the 8-second budget into onFail().
    const video = view.element();
    if (!video || !video.videoWidth || !video.videoHeight) return;
    settled = true;
    clearTimer();
    onReady(video);
  };

  const onTrack = event => {
    if (stopped || settled) return;
    const stream = event.streams && event.streams.length > 0
      ? event.streams[0]
      : new MediaStream([event.track]);
    view.attach(stream);
    trackReceived = true;
    ready();
  };

  // Wait for the full candidate set (non-trickle), resolving early if the peer
  // is closed so the negotiation below can wind down through its guards.
  const gatherComplete = () => new Promise(resolve => {
    if (!pc || pc.iceGatheringState === 'complete') {
      resolve();
      return;
    }
    const onChange = () => {
      if (!pc || pc.iceGatheringState === 'complete') {
        pc.removeEventListener('icegatheringstatechange', onChange);
        resolve();
      }
    };
    gatheringCleanup = () => {
      pc.removeEventListener('icegatheringstatechange', onChange);
      resolve();
    };
    pc.addEventListener('icegatheringstatechange', onChange);
  });

  const negotiate = async () => {
    try {
      pc = new RTCPeerConnection();
      const transceiver = pc.addTransceiver('video', { direction: 'recvonly' });
      // Feature-detected: setCodecPreferences is newer than WebRTC 1.0. When
      // unavailable the offer still contains H.264 and the server's
      // constrained-baseline answer decides the intersection.
      if (typeof RTCRtpReceiver !== 'undefined' &&
          typeof transceiver.setCodecPreferences === 'function') {
        const capabilities = RTCRtpReceiver.getCapabilities('video');
        if (capabilities && Array.isArray(capabilities.codecs) &&
            capabilities.codecs.length > 0)
          transceiver.setCodecPreferences(h264Preferred(capabilities.codecs));
      }
      pc.ontrack = onTrack;
      pc.onconnectionstatechange = () => {
        if (!pc) return;
        if (pc.connectionState === 'failed') fail();
        else ready();
      };
      pc.oniceconnectionstatechange = () => {
        if (pc && pc.iceConnectionState === 'failed') fail();
      };
      const offer = await pc.createOffer();
      if (stopped || settled || !pc) return;
      await pc.setLocalDescription(offer);
      if (stopped || settled || !pc) return;
      await gatherComplete();
      if (stopped || settled || !pc) return;
      const sdp = pc.localDescription ? pc.localDescription.sdp : '';
      const payload = await api(signalPath(connectionId), {
        method: 'POST',
        body: { sdp, tunnel_id: tunnelId },
      });
      if (stopped || settled || !pc) return;
      const answer = parseAnswer(payload);
      if (!answer) {
        fail();
        return;
      }
      await pc.setRemoteDescription({ type: 'answer', sdp: answer });
      ready();
    } catch {
      // Any setup/signaling failure means the media path cannot render; the
      // caller reopens the session on the classic image path.
      fail();
    }
  };

  const stop = () => {
    if (stopped) return;
    stopped = true;
    clearTimer();
    closePeer();
    view.dispose();
  };

  timer = window.setTimeout(fail, OFFER_TIMEOUT_MS);
  negotiate();
  return {
    stop,
    // Re-lay the video out with the session's current display mode (the
    // 適合視窗/原始大小 toggle). Safe at any point: layout() no-ops before
    // attach and after dispose.
    refit: () => view.refit(),
    // Cancel a *pending* attempt because the session is already displaying
    // on the classic path of this tunnel (a binary frame or a text image
    // band reached the canvas — e.g. an RDP session over a backend with no
    // media channel). Tears down the peer connection, the offer-budget timer
    // and the video view WITHOUT calling onFail(): the caller must not reopen
    // the session — a teardown would interrupt a displayable session, which
    // the acceptance criteria forbid. A settled attempt (the video is the
    // visual) is left alone; a late-arriving frame after this point is a
    // no-op (stopped), and an in-flight negotiation winds down through its
    // own stopped/settled guards.
    cancelForClassic() {
      if (stopped || settled) return;
      stop();
    },
  };
}