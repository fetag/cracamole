// Pure helpers of the browser WebRTC path (Phase 3 Stage 0e).
// Node has no RTCPeerConnection, so the negotiation itself cannot run here;
// these tests pin the pure pieces (codec preference, signaling path, answer
// parsing) that the negotiation is built from. syntax.test.js covers the
// module's parse, and the real browser interop is accepted on the test host.
// The shared display fit / pointer mapping (Phase 3 D-15) lives in
// display-fit.js and is pinned at the bottom of this file.
const test = require('node:test');
const assert = require('node:assert');
const path = require('node:path');
const { pathToFileURL } = require('node:url');

const load = () =>
  import(pathToFileURL(path.join(__dirname, '../../web/js/session/webrtc.js')).href);
const loadFit = () =>
  import(pathToFileURL(path.join(__dirname, '../../web/js/session/display-fit.js')).href);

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
// Shared display fit and pointer mapping (Phase 3 D-15, revised): the
// classic canvas and the WebRTC video lay the remote desktop out with one
// geometry — 適合視窗 'fit' (enlarge or shrink, centered), 原始大小 'actual'
// (1:1, centered) or 'shrink' (terminals: never enlarge) — and map pointer
// coordinates back onto remote desktop pixels with the one remotePoint
// division. 1080p and 5K desktops across the 1:1 boundary are pinned here,
// including non-integer scales, letterbox symmetry and corner mapping.
// -------------------------------------------------------------------------------------------

test('fitGeometry "fit" enlarges a small desktop to fill the mount', async () => {
  const { fitGeometry } = await loadFit();
  // An 800x600 desktop in a 1920x1080 mount: height-limited at 1.8, the
  // 1440x1080 result centers with 240px of letterbox left and right.
  const g = fitGeometry(800, 600, 1920, 1080, 'fit');
  assert.equal(g.scale, 1.8);
  assert.equal(g.width, 1440);
  assert.equal(g.height, 1080);
  assert.equal(g.offsetX, 240);
  assert.equal(g.offsetY, 0);
});

test('fitGeometry "fit" shrinks a 5K desktop', async () => {
  const { fitGeometry } = await loadFit();
  // A 5120x2880 desktop in a 1280x720 mount: exact quarter scale, no bars.
  const g = fitGeometry(5120, 2880, 1280, 720, 'fit');
  assert.equal(g.scale, 0.25);
  assert.equal(g.width, 1280);
  assert.equal(g.height, 720);
  assert.equal(g.offsetX, 0);
  assert.equal(g.offsetY, 0);
});

test('fitGeometry "fit" handles non-integer ratios symmetrically', async () => {
  const { fitGeometry } = await loadFit();
  // A 1920x1080 desktop in a 1366x768 mount: the limiting height gives
  // 768/1080; the fitted width 1365.33... leaves a symmetric 0.33... bar.
  const g = fitGeometry(1920, 1080, 1366, 768, 'fit');
  assert.ok(Math.abs(g.scale - 768 / 1080) < 1e-12);
  assert.ok(Math.abs(g.width - 1920 * (768 / 1080)) < 1e-9);
  assert.ok(Math.abs(g.offsetX - (1366 - g.width) / 2) < 1e-12);
  assert.equal(g.offsetY, 0);
  // The fitted rectangle never exceeds the mount on the limiting axis.
  assert.ok(g.width <= 1366 + 1e-9);
  assert.ok(g.height <= 768 + 1e-9);
});

test('fitGeometry "actual" stays 1:1 and centers (clipped when oversized)', async () => {
  const { fitGeometry } = await loadFit();
  // A 5K desktop in a small mount: exactly 1:1, centered with negative
  // offsets (the mount clips the overflow).
  const big = fitGeometry(5120, 2880, 1280, 720, 'actual');
  assert.equal(big.scale, 1);
  assert.equal(big.width, 5120);
  assert.equal(big.height, 2880);
  assert.equal(big.offsetX, -1920);
  assert.equal(big.offsetY, -1080);
  // A small desktop in a big mount: 1:1 centered with bars around it.
  const small = fitGeometry(800, 600, 1920, 1080, 'actual');
  assert.equal(small.scale, 1);
  assert.equal(small.offsetX, 560);
  assert.equal(small.offsetY, 240);
});

test('fitGeometry "shrink" never enlarges (the terminal policy)', async () => {
  const { fitGeometry } = await loadFit();
  // The classic display policy: a small stream in a big mount stays 1:1,
  // centered; a large stream still shrinks.
  const g = fitGeometry(100, 50, 800, 600, 'shrink');
  assert.equal(g.scale, 1);
  assert.equal(g.width, 100);
  assert.equal(g.height, 50);
  assert.equal(g.offsetX, 350);
  assert.equal(g.offsetY, 275);
  const down = fitGeometry(2560, 1440, 1280, 720, 'shrink');
  assert.equal(down.scale, 0.5);
  assert.equal(down.offsetY, 0);
});

test('fitGeometry rejects malformed input and unknown modes', async () => {
  const { fitGeometry } = await loadFit();
  assert.equal(fitGeometry(0, 100, 800, 600, 'fit'), null);
  assert.equal(fitGeometry(100, 0, 800, 600, 'fit'), null);
  assert.equal(fitGeometry(100, 100, 0, 600, 'fit'), null);
  assert.equal(fitGeometry(100, 100, 800, 0, 'fit'), null);
  assert.equal(fitGeometry(NaN, 100, 800, 600, 'fit'), null);
  assert.equal(fitGeometry(100, 100, Infinity, 600, 'fit'), null);
  assert.equal(fitGeometry(null, 100, 800, 600, 'fit'), null);
  assert.equal(fitGeometry('100', 100, 800, 600, 'fit'), null);
  assert.equal(fitGeometry(100, 100, 800, 600, 'bogus'), null);
  assert.equal(fitGeometry(100, 100, 800, 600), null); // missing mode
});

test('remotePoint maps element coordinates onto the remote desktop', async () => {
  const { fitGeometry, remotePoint } = await loadFit();
  // Quarter-scale 5K fit: the element corners map to the desktop corners.
  const quarter = fitGeometry(5120, 2880, 1280, 720, 'fit');
  assert.deepEqual(remotePoint(0, 0, quarter), { x: 0, y: 0 });
  assert.deepEqual(remotePoint(1280, 720, quarter), { x: 5120, y: 2880 });
  // Enlarged fit (適合視窗): element-local coordinates divide by the scale.
  const enlarged = fitGeometry(800, 600, 1920, 1080, 'fit');
  assert.deepEqual(remotePoint(720, 540, enlarged), { x: 400, y: 300 });
  // 1:1 (原始大小) is the identity.
  const one = fitGeometry(800, 600, 1920, 1080, 'actual');
  assert.deepEqual(remotePoint(37, 11, one), { x: 37, y: 11 });
  // Letterboxed shrink fit: the element box is the fitted rectangle, so a
  // point inside it maps through the scale alone.
  const letterbox = fitGeometry(1000, 500, 400, 400, 'shrink');
  assert.equal(letterbox.offsetY, 100);
  assert.deepEqual(remotePoint(200, 100, letterbox), { x: 500, y: 250 });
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