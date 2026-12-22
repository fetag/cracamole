// Pure-logic verification for the VNC transport quality module (Phase 5).
// Runs wherever Playwright cannot (no browser runtime): it pins the auto target
// math (display area × DPR), the mode validation and the wire instruction
// formatting that guac.js sends over the session tunnel. The real-browser half
// (rendered canvas at the capped resolution, outgoing vscale frames on a live
// WebSocket) lives in tests/e2e/transport-scale.spec.js. (run: node --test)
const test = require('node:test');
const assert = require('node:assert');
const path = require('node:path');
const { pathToFileURL } = require('node:url');

const load = () =>
  import(pathToFileURL(path.join(__dirname, '../../web/js/session/transport-scale.js')).href);

test('computeAutoTarget is the mount in device pixels', async () => {
  const { computeAutoTarget } = await load();
  // A 1920x1080 CSS mount at DPR 1 needs 1920x1080 device pixels.
  assert.deepEqual(computeAutoTarget(1920, 1080, 1), { width: 1920, height: 1080 });
  // A retina mount: the same CSS area at DPR 2 doubles the target.
  assert.deepEqual(computeAutoTarget(1280, 720, 2), { width: 2560, height: 1440 });
  // A 5K panel at DPR 1 asks for the full panel; the server clamps to the cap.
  assert.deepEqual(computeAutoTarget(5120, 2880, 1), { width: 5120, height: 2880 });
});

test('computeAutoTarget rounds, floors at 1x1 and tolerates a bad DPR', async () => {
  const { computeAutoTarget } = await load();
  // Fractional DPR rounds to whole pixels.
  assert.deepEqual(computeAutoTarget(1000, 600, 1.5), { width: 1500, height: 900 });
  assert.deepEqual(computeAutoTarget(100, 100, 1.234), { width: 123, height: 123 });
  // A degenerate or missing mount never yields a zero target.
  assert.deepEqual(computeAutoTarget(0, 0, 1), { width: 1, height: 1 });
  assert.deepEqual(computeAutoTarget(-5, 10, 1), { width: 1, height: 10 });
  // A non-finite or non-positive DPR falls back to 1.
  assert.deepEqual(computeAutoTarget(800, 600, 0), { width: 800, height: 600 });
  assert.deepEqual(computeAutoTarget(800, 600, NaN), { width: 800, height: 600 });
  assert.deepEqual(computeAutoTarget(800, 600, undefined), { width: 800, height: 600 });
  assert.deepEqual(computeAutoTarget(800, 600), { width: 800, height: 600 });
});

test('isTransportMode accepts exactly the three wire tokens', async () => {
  const { isTransportMode, TRANSPORT_MODES } = await load();
  assert.deepEqual(TRANSPORT_MODES.map(m => m.token), ['auto', '1440p', '1080p']);
  for (const token of ['auto', '1440p', '1080p'])
    assert.ok(isTransportMode(token), `${token} must be accepted`);
  // The native / 4K options are gone (the transport is hard-capped at 1440p),
  // so those tokens — and the usual near-misses — are rejected.
  for (const token of ['', 'qhd', 'fhd', 'Auto', '4k', '2160p', 'native', 'native ', undefined, null])
    assert.ok(!isTransportMode(token), `${JSON.stringify(token)} must be rejected`);
});

test('scaleInstruction formats auto with its target and fixed modes without', async () => {
  const { scaleInstruction } = await load();
  assert.deepEqual(scaleInstruction('auto', { width: 1920, height: 1080 }),
    ['vscale', 'auto', '1920', '1080']);
  // Fixed modes carry no target: the server applies its own cap.
  assert.deepEqual(scaleInstruction('1440p'), ['vscale', '1440p']);
  assert.deepEqual(scaleInstruction('1080p', { width: 99, height: 99 }), ['vscale', '1080p']);
  // A removed mode (native) is never sent.
  assert.equal(scaleInstruction('native'), null);
});

test('scaleInstruction rounds the auto target and refuses degenerate requests', async () => {
  const { scaleInstruction } = await load();
  // Fractional targets are rounded to whole pixels on the wire.
  assert.deepEqual(scaleInstruction('auto', { width: 1919.6, height: 1079.4 }),
    ['vscale', 'auto', '1920', '1079']);
  // A missing, zero or negative auto target would be rejected server-side, so
  // the caller keeps the previous quality instead of sending it.
  assert.equal(scaleInstruction('auto'), null);
  assert.equal(scaleInstruction('auto', null), null);
  assert.equal(scaleInstruction('auto', { width: 0, height: 100 }), null);
  assert.equal(scaleInstruction('auto', { width: 100, height: 0 }), null);
  assert.equal(scaleInstruction('auto', { width: -1, height: -1 }), null);
  // An unknown mode is never sent.
  assert.equal(scaleInstruction('qhd', { width: 100, height: 100 }), null);
  assert.equal(scaleInstruction('', { width: 100, height: 100 }), null);
});

test('the default mode is auto, the ceiling is 1440p, every mode has a label', async () => {
  const {
    DEFAULT_TRANSPORT_MODE,
    TRANSPORT_MODES,
    AUTO_CEILING,
    isTransportMode,
  } = await load();
  assert.equal(DEFAULT_TRANSPORT_MODE, 'auto');
  assert.ok(isTransportMode(DEFAULT_TRANSPORT_MODE));
  // The user cap: the server hard-caps the received frame at the 2560×1440
  // class. The client documents the same ceiling so the UI can explain it;
  // enforcement (orientation-matched, never enlarging) lives server-side.
  assert.deepEqual(AUTO_CEILING, { width: 2560, height: 1440 });
  for (const mode of TRANSPORT_MODES) {
    assert.ok(mode.label && mode.label.length > 0, `${mode.token} needs a label`);
    assert.ok(isTransportMode(mode.token));
  }
});

test('geometryInstruction confirms the displayed frame size', async () => {
  const { geometryInstruction } = await load();
  // The geometry the browser shows is confirmed on the wire so the server maps
  // pointers with the frame actually on screen (closing the crossing race).
  assert.deepEqual(geometryInstruction(2560, 1440), ['vsgeom', '2560', '1440']);
  assert.deepEqual(geometryInstruction(1920, 1080), ['vsgeom', '1920', '1080']);
  // Fractional sizes round to whole pixels.
  assert.deepEqual(geometryInstruction(1000.6, 600.4), ['vsgeom', '1001', '600']);
  // A degenerate, missing or non-finite size is never sent (the caller keeps
  // the previous confirmation instead).
  assert.equal(geometryInstruction(0, 100), null);
  assert.equal(geometryInstruction(100, 0), null);
  assert.equal(geometryInstruction(-1, -1), null);
  assert.equal(geometryInstruction(), null);
  assert.equal(geometryInstruction(NaN, 100), null);
  assert.equal(geometryInstruction(100, Infinity), null);
});

test('bandwidthInstruction is the bwcap on/off control', async () => {
  const { bandwidthInstruction } = await load();
  // The data-saving mode rides a `bwcap on|off` control instruction, gated
  // on the `bwcap=1` handshake capability (tunnel.rs), like `vscale`.
  assert.deepEqual(bandwidthInstruction(true), ['bwcap', 'on']);
  assert.deepEqual(bandwidthInstruction(false), ['bwcap', 'off']);
  // The state is explicit in both directions: turning the mode off must reach
  // the server to remove the cap (a truthy/falsy quibble never leaks onto
  // the wire).
  assert.deepEqual(bandwidthInstruction(1), ['bwcap', 'on']);
  assert.deepEqual(bandwidthInstruction(0), ['bwcap', 'off']);
  assert.deepEqual(bandwidthInstruction(undefined), ['bwcap', 'off']);
});

test('the bandwidth cap constant is decimal 3 Mbps in bytes per second', async () => {
  const { BANDWIDTH_CAP_BPS } = await load();
  // 3,000,000 bits / 8 = 375,000 bytes: the documented, enforceable rate.
  assert.equal(BANDWIDTH_CAP_BPS, 375000);
});
