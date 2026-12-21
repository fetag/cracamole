// Pure helpers of the browser WebRTC path (Phase 3 Stage 0e).
// Node has no RTCPeerConnection, so the negotiation itself cannot run here;
// these tests pin the pure pieces (codec preference, signaling path, answer
// parsing) that the negotiation is built from. syntax.test.js covers the
// module's parse, and the real browser interop is accepted on the test host.
// The video fit / pointer mapping (Phase 3 D-15, VNC extension) lives in
// video-fit.js and is pinned at the bottom of this file.
const test = require('node:test');
const assert = require('node:assert');
const path = require('node:path');
const { pathToFileURL } = require('node:url');

const load = () =>
  import(pathToFileURL(path.join(__dirname, '../../web/js/session/webrtc.js')).href);
const loadFit = () =>
  import(pathToFileURL(path.join(__dirname, '../../web/js/session/video-fit.js')).href);

test('h264Preferred moves H.264 codecs to the front', async () => {
  const { h264Preferred } = await load();
  const vp8 = { mimeType: 'video/VP8', clockRate: 90000 };
  const h264 = { mimeType: 'video/H264', clockRate: 90000 };
  const reordered = h264Preferred([vp8, h264]);
  assert.equal(reordered[0], h264);
  assert.equal(reordered[1], vp8);
  // Already-first H.264 stays put; the relative order of the rest is kept.
  const vp9 = { mimeType: 'video/VP9', clockRate: 90000 };
  const again = h264Preferred([h264, vp8, vp9]);
  assert.deepEqual(again, [h264, vp8, vp9]);
});

test('h264Preferred matches the mime type case-insensitively', async () => {
  const { h264Preferred } = await load();
  const lower = { mimeType: 'video/h264', clockRate: 90000 };
  const vp8 = { mimeType: 'video/VP8', clockRate: 90000 };
  assert.deepEqual(h264Preferred([vp8, lower]), [lower, vp8]);
});

test('h264Preferred tolerates empty and malformed input', async () => {
  const { h264Preferred } = await load();
  assert.deepEqual(h264Preferred([]), []);
  assert.deepEqual(h264Preferred(null), []);
  assert.deepEqual(h264Preferred(undefined), []);
  // A codec without a usable mimeType is kept (in the fallback group).
  const broken = { clockRate: 90000 };
  const h264 = { mimeType: 'video/H264', clockRate: 90000 };
  assert.deepEqual(h264Preferred([broken, h264]), [h264, broken]);
});

test('signalPath percent-encodes the connection id', async () => {
  const { signalPath } = await load();
  assert.equal(signalPath('abc-123'), '/connections/abc-123/webrtc');
  assert.equal(signalPath('a/b c'), '/connections/a%2Fb%20c/webrtc');
});

test('parseAnswer accepts only a non-empty string sdp', async () => {
  const { parseAnswer } = await load();
  assert.equal(parseAnswer({ sdp: 'v=0\r\n' }), 'v=0\r\n');
  assert.equal(parseAnswer({ sdp: '' }), null);
  assert.equal(parseAnswer({ sdp: 42 }), null);
  assert.equal(parseAnswer({}), null);
  assert.equal(parseAnswer(null), null);
  assert.equal(parseAnswer(undefined), null);
  assert.equal(parseAnswer(['v=0']), null);
});

test('post-start transport failure triggers fallback once', async t => {
  const { startWebRTC } = await load();
  let peer;
  let fallback = 0;
  let removed = 0;
  const video = {
    videoWidth: 640, videoHeight: 480, style: {},
    setAttribute() {}, addEventListener() {}, remove() { removed++; },
  };
  const mocks = {
    window: { setTimeout, clearTimeout },
    document: { createElement: () => video },
    RTCPeerConnection: class {
      constructor() { peer = this; this.iceGatheringState = 'complete'; }
      addTransceiver() { return {}; }
      createOffer() { return { sdp: 'offer' }; }
      setLocalDescription(offer) { this.localDescription = offer; }
      setRemoteDescription() {
        this.connectionState = 'connected';
        this.ontrack({ streams: [{}] });
      }
      close() {}
    },
    fetch: async (_, request) => {
      assert.equal(JSON.parse(request.body).tunnel_id, 'tunnel-1');
      return { ok: true, json: async () => ({ sdp: 'answer' }) };
    },
  };
  for (const [key, value] of Object.entries(mocks)) {
    const original = Object.getOwnPropertyDescriptor(globalThis, key);
    Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
    t.after(() => original ? Object.defineProperty(globalThis, key, original) : delete globalThis[key]);
  }
  let ready;
  const firstFrame = new Promise(resolve => { ready = resolve; });
  const handle = startWebRTC({
    connectionId: 'connection-1', tunnelId: 'tunnel-1',
    mount: { clientWidth: 640, clientHeight: 480, append() {} },
    onReady: ready, onFail: () => { fallback++; },
  });
  t.after(() => handle.stop());
  assert.equal(await firstFrame, video);
  const failed = peer.onconnectionstatechange;
  peer.connectionState = 'failed';
  failed();
  failed();
  assert.equal(fallback, 1);
  assert.equal(removed, 1);
});

// -------------------------------------------------------------------------------------------
// Video fit and pointer mapping (Phase 3 D-15, the VNC extension): the stream
// resolution is fixed, so the <video> element is laid out fitted to the mount
// (letterboxed, centered, never past 1:1) and pointer coordinates map back
// onto the remote desktop by the fit scale.
// -------------------------------------------------------------------------------------------

test('fitVideo scales a large fixed stream down to the mount', async () => {
  const { fitVideo } = await loadFit();
  // A 2560x1440 VNC desktop in a 1280x720 mount: exact half scale, no bars.
  const g = fitVideo(2560, 1440, 1280, 720);
  assert.equal(g.scale, 0.5);
  assert.equal(g.width, 1280);
  assert.equal(g.height, 720);
  assert.equal(g.offsetX, 0);
  assert.equal(g.offsetY, 0);
});

test('fitVideo letterboxes a wider stream and centers it', async () => {
  const { fitVideo } = await loadFit();
  // 1000x500 stream in a 400x400 mount: width-limited at 0.4, the 400x200
  // result centers with 100px of letterbox above and below.
  const g = fitVideo(1000, 500, 400, 400);
  assert.equal(g.scale, 0.4);
  assert.equal(g.width, 400);
  assert.equal(g.height, 200);
  assert.equal(g.offsetX, 0);
  assert.equal(g.offsetY, 100);
});

test('fitVideo never enlarges past 1:1', async () => {
  const { fitVideo } = await loadFit();
  // The classic display policy: a small stream in a big mount stays 1:1,
  // centered (RDP streams match the window, so this is the ~1:1 case there).
  const g = fitVideo(100, 50, 800, 600);
  assert.equal(g.scale, 1);
  assert.equal(g.width, 100);
  assert.equal(g.height, 50);
  assert.equal(g.offsetX, 350);
  assert.equal(g.offsetY, 275);
});

test('fitVideo rejects non-positive or malformed input', async () => {
  const { fitVideo } = await loadFit();
  assert.equal(fitVideo(0, 100, 800, 600), null);
  assert.equal(fitVideo(100, 0, 800, 600), null);
  assert.equal(fitVideo(100, 100, 0, 600), null);
  assert.equal(fitVideo(100, 100, 800, 0), null);
  assert.equal(fitVideo(NaN, 100, 800, 600), null);
  assert.equal(fitVideo(100, 100, Infinity, 600), null);
  assert.equal(fitVideo(null, 100, 800, 600), null);
  assert.equal(fitVideo('100', 100, 800, 600), null);
});

test('remotePoint maps element coordinates onto the remote desktop', async () => {
  const { fitVideo, remotePoint } = await loadFit();
  // Half-scale fit: an element-local point maps to double desktop coordinates.
  const half = fitVideo(2560, 1440, 1280, 720);
  assert.deepEqual(remotePoint(320, 180, half), { x: 640, y: 360 });
  // A 1:1 fit (RDP-like) is the identity.
  const one = fitVideo(100, 50, 800, 600);
  assert.deepEqual(remotePoint(37, 11, one), { x: 37, y: 11 });
  // Missing or degenerate geometry passes the coordinates through unchanged.
  assert.deepEqual(remotePoint(5, 6, null), { x: 5, y: 6 });
  assert.deepEqual(remotePoint(5, 6, { scale: 0 }), { x: 5, y: 6 });
});

// -------------------------------------------------------------------------------------------
// The WebRTC media-path gate (CRACAMOLE_WEBRTC, exposed via GET /api/session): the
// server flag is a hard gate — when off the browser never attempts WebRTC and
// goes straight to the classic display path.
// -------------------------------------------------------------------------------------------

const loadGate = () =>
  import(pathToFileURL(path.join(__dirname, '../../web/js/session/webrtc-gate.js')).href);

test('resolveWebrtcEnabled follows the server flag when no session opinion', async () => {
  const { resolveWebrtcEnabled } = await loadGate();
  assert.equal(resolveWebrtcEnabled(undefined, true), true);
  assert.equal(resolveWebrtcEnabled(undefined, false), false);
  // An unknown flag (workspace flag not loaded yet) means off: the classic
  // path always works.
  assert.equal(resolveWebrtcEnabled(undefined, undefined), false);
});

test('resolveWebrtcEnabled lets an explicit request only narrow', async () => {
  const { resolveWebrtcEnabled } = await loadGate();
  // The fallback reopen's explicit false stays off even on an enabled server.
  assert.equal(resolveWebrtcEnabled(false, true), false);
  // An explicit true cannot override a disabled server.
  assert.equal(resolveWebrtcEnabled(true, true), true);
  assert.equal(resolveWebrtcEnabled(true, false), false);
});