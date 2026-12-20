// Pure helpers of the browser WebRTC path (Phase 3 Stage 0e).
// Node has no RTCPeerConnection, so the negotiation itself cannot run here;
// these tests pin the pure pieces (codec preference, signaling path, answer
// parsing) that the negotiation is built from. syntax.test.js covers the
// module's parse, and the real browser interop is accepted on the test host.
const test = require('node:test');
const assert = require('node:assert');
const path = require('node:path');
const { pathToFileURL } = require('node:url');

const load = () =>
  import(pathToFileURL(path.join(__dirname, '../../web/js/session/webrtc.js')).href);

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