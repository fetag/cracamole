// Pointer-mapping regression (the VNC/RDP shared click offset after a window
// resize). Runs where Playwright cannot: this environment has no browser
// runtime (the local chromium lacks its system libraries and no package
// install is possible), so the real-browser/CDP half of the acceptance is
// listed as pending in the handoff report. What runs here is the real thing
// one layer down: the READ-ONLY VENDOR Mouse (web/vendor/guacamole.js loaded
// into a vm context with minimal shims) drives the session's pointer
// forwarder through a fake element, so the single-mutable-state semantics
// the defect lived in are the vendor's own — move() writes currentState,
// press()/release(), and the wheel's up/down button clicks re-dispatch that
// same state without fresh coordinates.
//
// Pinned here, in handoff order:
//  1. the pre-fix write-back double-converts a replayed move/down/up on the
//     same mutable state (the defect, reproduced against the real vendor);
//  2. the fixed forwarder converts once: Fit shrink and enlarge, a click
//     after a viewport change without a move, center/corner, press/release
//     coordinate consistency, drag and wheel button masks, 原始大小;
//  3. the canvas and the RDP WebRTC video share the one conversion;
//  4. synthetic dispatches (Touchpad/programmatic) keep the sound fallback;
//  5. the session wiring (stamp listeners before the vendor Mouse) end to
//     end through createSession;
//  6. the stamp's validity survives a microtask AND a task boundary between
//     the capture listener and the vendor's listener (the dispatch-state
//     check, not a timer — the review finding the synchronous shim could
//     not catch); the trusted-input browser half lives in
//     tests/e2e/pointer-resize.spec.js (not runnable without a browser).
// (run: node --test pointer-mapping.test.js)
const test = require('node:test');
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { pathToFileURL } = require('node:url');

const loadFit = () =>
  import(pathToFileURL(path.join(__dirname, '../../web/js/session/display-fit.js')).href);
const loadMapping = () =>
  import(pathToFileURL(path.join(__dirname, '../../web/js/session/pointer-mapping.js')).href);
const loadSession = () =>
  import(pathToFileURL(path.join(__dirname, '../../web/js/session/guac.js')).href);

// -------------------------------------------------------------------------------------------
// The real vendor bundle, loaded once per process with the minimal shims its
// top level and constructors need. WheelEvent must exist before the load:
// the vendor's Mouse picks its wheel listener by feature detection, and the
// tests dispatch 'wheel' events.
// -------------------------------------------------------------------------------------------

let vendor = null;
function loadVendor() {
  if (vendor) return vendor;
  globalThis.document = globalThis.document ?? {
    createElement: () => ({ style: {}, appendChild() {}, addEventListener() {} }),
    body: { scrollLeft: 0, scrollTop: 0 },
  };
  globalThis.window = globalThis;
  globalThis.navigator = globalThis.navigator ?? { userAgent: 'node-test' };
  globalThis.WheelEvent = globalThis.WheelEvent ?? class WheelEvent {};
  vm.runInThisContext(
    fs.readFileSync(path.join(__dirname, '../../web/vendor/guacamole.js'), 'utf8'),
    { filename: 'guacamole.js' },
  );
  vendor = globalThis.Guacamole;
  assert.equal(typeof vendor.Mouse, 'function', 'the vendor bundle defines Guacamole.Mouse');
  return vendor;
}

// -------------------------------------------------------------------------------------------
// A fake display element: recorded listeners, a mutable rendered rect (what
// getBoundingClientRect would return at event time) and the offset fields
// the vendor's Position.fromClientPosition reads. dispatch() runs the
// element's listeners — capture group first, then the rest in registration
// order — with the dispatch-state signals the forwarder's validity check
// reads (eventPhase/currentTarget), set while listeners run and cleared
// when the dispatch ends, as in a browser. `{ gap: true }` runs a microtask
// AND a task boundary between the capture stamp and the vendor's listeners:
// the interleaving a real browser can run between listener callbacks of a
// user-triggered event (the JS stack empties there), which the plain
// synchronous dispatch cannot reproduce.
// -------------------------------------------------------------------------------------------

function makePointerElement(rect) {
  const listeners = [];
  const element = {
    rect,
    style: {},
    offsetParent: null,
    get offsetLeft() { return element.rect.left; },
    get offsetTop() { return element.rect.top; },
    addEventListener(type, fn, capture) {
      listeners.push({ type, fn, capture: Boolean(capture) });
    },
    removeEventListener() {},
    getBoundingClientRect() { return element.rect; },
    contains: () => false,
    focus() {},
    async dispatch(type, props = {}, options = {}) {
      const event = {
        type,
        clientX: 0,
        clientY: 0,
        button: 0,
        deltaY: 0,
        deltaMode: 0,
        relatedTarget: null,
        defaultPrevented: false,
        returnValue: true,
        // Dispatch state: set while listeners run, cleared at the end —
        // the forwarder reads these to tell a dispatch in flight from a
        // finished one (no timer, no microtask assumption).
        eventPhase: 0,
        currentTarget: null,
        preventDefault() { this.defaultPrevented = true; },
        stopPropagation() {},
        ...props,
      };
      const capture = listeners.filter(entry => entry.capture && entry.type === type);
      const bubble = listeners.filter(entry => !entry.capture && entry.type === type);
      event.eventPhase = 2; // Event.AT_TARGET: the mock fires on the element
      event.currentTarget = element;
      for (const entry of capture) entry.fn(event);
      if (options.gap) {
        await Promise.resolve(); // a microtask checkpoint
        await new Promise(resolve => setImmediate(resolve)); // a task boundary
      }
      for (const entry of bubble) entry.fn(event);
      // The dispatch ends: the validity signals clear, as in a browser.
      event.currentTarget = null;
      event.eventPhase = 0;
      await Promise.resolve();
      return event;
    },
  };
  return element;
}

// A shrink-fit 1920x1080 desktop shown in a 960x540 bounds (scale 0.5).
const SHRINK = { streamWidth: 1920, streamHeight: 1080, rect: { left: 0, top: 0, width: 960, height: 540 } };

function makeForwarderDeps(element, streamWidth, streamHeight, scale) {
  const sends = [];
  return {
    sends,
    deps: {
      element,
      streamSize: () => ({ width: streamWidth, height: streamHeight }),
      fallbackGeometry: () => (scale ? { scale } : null),
      focusInput: () => {},
      sendMouseState: (state, sync) => sends.push({
        x: state.x, y: state.y,
        left: state.left, middle: state.middle, right: state.right,
        up: state.up, down: state.down,
        applyDisplayScale: sync,
      }),
    },
  };
}

// -------------------------------------------------------------------------------------------
// 1. The defect, pinned: the pre-fix write-back double-converts a replayed
//    move/down/up on the vendor's single mutable state.
// -------------------------------------------------------------------------------------------

test('the pre-fix write-back double-converts a click after a move (defect pinned)', async () => {
  const Guacamole = loadVendor();
  const { remotePoint } = await loadFit();
  const geometry = { scale: 0.5 };
  const sent = [];
  // Verbatim replica of the pre-fix guac.js sendRemoteMouse: it converted
  // and wrote the result back into the state the vendor shares with every
  // later dispatch. Kept here only to pin the defect this fix removes.
  const legacySendRemoteMouse = mouseState => {
    const point = remotePoint(mouseState.x, mouseState.y, geometry);
    mouseState.x = Math.floor(point.x);
    mouseState.y = Math.floor(point.y);
    sent.push({ x: mouseState.x, y: mouseState.y });
  };
  const element = makePointerElement({ ...SHRINK.rect });
  const mouse = new Guacamole.Mouse(element);
  mouse.onmousemove = mouse.onmousedown = mouse.onmouseup = legacySendRemoteMouse;

  // One move, then a click at the same screen position — the vendor
  // re-dispatches the SAME currentState for press and release, without
  // fresh coordinates.
  await element.dispatch('mousemove', { clientX: 320, clientY: 180 });
  await element.dispatch('mousedown', { clientX: 320, clientY: 180, button: 0 });
  await element.dispatch('mouseup', { clientX: 320, clientY: 180, button: 0 });

  // move: 320,180 element-local → 640,360 remote (correct, once).
  // down: the mutated state is divided again → 1280,720 (twice).
  // up:   → 2560,1440 (three times) — the click lands off the desktop.
  assert.deepEqual(sent, [
    { x: 640, y: 360 },
    { x: 1280, y: 720 },
    { x: 2560, y: 1440 },
  ]);
});

// -------------------------------------------------------------------------------------------
// 2. The fixed forwarder: one conversion per event, on the real vendor Mouse.
// -------------------------------------------------------------------------------------------

async function forwarderOn(element, streamWidth, streamHeight, scale) {
  const Guacamole = loadVendor();
  const { createPointerForwarder } = await loadMapping();
  const harness = makeForwarderDeps(element, streamWidth, streamHeight, scale);
  const forwarder = createPointerForwarder(harness.deps);
  const mouse = new Guacamole.Mouse(element);
  forwarder.bind(mouse);
  return { ...harness, mouse };
}

test('Fit shrink: a click after a move converts once and keeps the masks', async () => {
  const element = makePointerElement({ ...SHRINK.rect });
  const { sends, mouse } = await forwarderOn(element, SHRINK.streamWidth, SHRINK.streamHeight, 0.5);

  await element.dispatch('mousemove', { clientX: 320, clientY: 180 });
  await element.dispatch('mousedown', { clientX: 320, clientY: 180, button: 0 });
  await element.dispatch('mouseup', { clientX: 320, clientY: 180, button: 0 });

  // Every event lands on the same remote point — no drift, no double
  // division — and the press/release masks ride along on the copies.
  assert.deepEqual(sends.map(({ x, y }) => ({ x, y })), [
    { x: 640, y: 360 },
    { x: 640, y: 360 },
    { x: 640, y: 360 },
  ]);
  assert.deepEqual(
    sends.map(({ left }) => left),
    [false, true, false],
  );
  assert.ok(sends.every(send => send.applyDisplayScale === false));
  // The vendor state is untouched: it still holds the element-local point.
  assert.deepEqual(
    { x: mouse.currentState.x, y: mouse.currentState.y },
    { x: 320, y: 180 },
  );
});

test('Fit enlarge: the same single conversion at a scale above 1', async () => {
  // 800x600 desktop shown in a 2400x1800 bounds (fit scale 3).
  const element = makePointerElement({ left: 0, top: 0, width: 2400, height: 1800 });
  const { sends } = await forwarderOn(element, 800, 600, 3);

  await element.dispatch('mousemove', { clientX: 900, clientY: 540 });
  await element.dispatch('mousedown', { clientX: 900, clientY: 540, button: 0 });
  await element.dispatch('mouseup', { clientX: 900, clientY: 540, button: 0 });

  assert.deepEqual(sends.map(({ x, y }) => ({ x, y })), [
    { x: 300, y: 180 },
    { x: 300, y: 180 },
    { x: 300, y: 180 },
  ]);
});

test('a click after a viewport change without a move converts with the new bounds', async () => {
  const element = makePointerElement({ ...SHRINK.rect });
  const { sends, mouse } = await forwarderOn(element, SHRINK.streamWidth, SHRINK.streamHeight, 0.5);

  // A move under the old layout, then the window shrinks (the bounds rect
  // is what getBoundingClientRect would return after the re-fit) and the
  // user clicks at the same screen position without moving the pointer.
  await element.dispatch('mousemove', { clientX: 320, clientY: 180 });
  assert.deepEqual(sends.map(({ x, y }) => ({ x, y }))[0], { x: 640, y: 360 });
  element.rect = { left: 0, top: 0, width: 480, height: 270 }; // scale now 0.25
  await element.dispatch('mousedown', { clientX: 240, clientY: 135, button: 0 });
  await element.dispatch('mouseup', { clientX: 240, clientY: 135, button: 0 });

  // The click converts from the event's clientX/Y against the CURRENT
  // bounds: the desktop center (960,540) — not the stale scaled state
  // (which would give 640,360 → 1280,720 → …) and not the old layout.
  assert.deepEqual(sends.slice(1).map(({ x, y }) => ({ x, y })), [
    { x: 960, y: 540 },
    { x: 960, y: 540 },
  ]);
  assert.deepEqual(
    { x: mouse.currentState.x, y: mouse.currentState.y },
    { x: 320, y: 180 },
    'the vendor state is never modified',
  );
});

test('the stamp survives a microtask and task gap before the vendor listener', async () => {
  // A fractional fitted width (960.5) makes the rect conversion and the
  // state fallback differ (639 vs 640), so the assertion tells which
  // conversion ran even with a microtask AND a task boundary between the
  // capture stamp and the vendor's listener — the interleaving a real
  // browser can run between listener callbacks of a user-triggered event,
  // which the old microtask-cleared stamp could not survive.
  const element = makePointerElement({ left: 0, top: 0, width: 960.5, height: 540 });
  const { sends } = await forwarderOn(element, SHRINK.streamWidth, SHRINK.streamHeight, 0.5);

  await element.dispatch('mousemove', { clientX: 320, clientY: 180 }, { gap: true });
  await element.dispatch('mousedown', { clientX: 320, clientY: 180, button: 0 }, { gap: true });
  await element.dispatch('mouseup', { clientX: 320, clientY: 180, button: 0 }, { gap: true });

  // 320 × 1920 / 960.5 = 639.66… → 639 (the rect conversion), not 640
  // (the state fallback through the 0.5 scale).
  assert.deepEqual(sends.map(({ x }) => x), [639, 639, 639]);
});

test('resize then click without a move survives the same gap', async () => {
  const element = makePointerElement({ ...SHRINK.rect });
  const { sends } = await forwarderOn(element, SHRINK.streamWidth, SHRINK.streamHeight, 0.5);

  await element.dispatch('mousemove', { clientX: 320, clientY: 180 });
  // Letterboxed shrink: the bounds move to x=240 and narrow to 480.
  element.rect = { left: 240, top: 0, width: 480, height: 270 };
  await element.dispatch('mousedown', { clientX: 320, clientY: 180, button: 0 }, { gap: true });
  await element.dispatch('mouseup', { clientX: 320, clientY: 180, button: 0 }, { gap: true });

  // (320−240) × 1920 / 480 = 320; 180 × 1080 / 270 = 720. The state
  // fallback would send 640,360 (element-local 320,180 × the 0.5 scale) —
  // the assertion pins the rect conversion under the gap.
  assert.deepEqual(sends.slice(1).map(({ x, y }) => ({ x, y })), [
    { x: 320, y: 720 },
    { x: 320, y: 720 },
  ]);
});

test('center and corners map onto the desktop through an offset bounds', async () => {
  // Letterboxed origin: the bounds start at (10,20) inside the viewport.
  const element = makePointerElement({ left: 10, top: 20, width: 960, height: 540 });
  const { sends } = await forwarderOn(element, SHRINK.streamWidth, SHRINK.streamHeight, 0.5);

  await element.dispatch('mousemove', { clientX: 10 + 480, clientY: 20 + 270 }); // center
  await element.dispatch('mousemove', { clientX: 10 + 959.5, clientY: 20 + 539.5 }); // bottom-right
  await element.dispatch('mousemove', { clientX: 10.5, clientY: 20.5 }); // top-left inset

  assert.deepEqual(sends.map(({ x, y }) => ({ x, y })), [
    { x: 960, y: 540 },
    { x: 1919, y: 1079 },
    { x: 1, y: 1 },
  ]);
});

test('drag: press, move and release keep the button mask and fresh coordinates', async () => {
  const element = makePointerElement({ ...SHRINK.rect });
  const { sends, mouse } = await forwarderOn(element, SHRINK.streamWidth, SHRINK.streamHeight, 0.5);

  await element.dispatch('mousedown', { clientX: 100, clientY: 100, button: 0 });
  await element.dispatch('mousemove', { clientX: 300, clientY: 200 });
  await element.dispatch('mousemove', { clientX: 500, clientY: 300 });
  await element.dispatch('mouseup', { clientX: 500, clientY: 300, button: 0 });

  assert.deepEqual(sends.map(({ x, y }) => ({ x, y })), [
    { x: 200, y: 200 },
    { x: 600, y: 400 },
    { x: 1000, y: 600 },
    { x: 1000, y: 600 },
  ]);
  assert.deepEqual(
    sends.map(({ left }) => left),
    [true, true, true, false],
  );
  // A right-button drag carries the right mask and leaves the left alone.
  sends.length = 0;
  await element.dispatch('mousedown', { clientX: 100, clientY: 100, button: 2 });
  await element.dispatch('mousemove', { clientX: 200, clientY: 150 });
  await element.dispatch('mouseup', { clientX: 200, clientY: 150, button: 2 });
  assert.deepEqual(
    sends.map(({ left, right }) => [left, right]),
    [[false, true], [false, true], [false, false]],
  );
  assert.deepEqual(
    { x: mouse.currentState.x, y: mouse.currentState.y },
    { x: 200, y: 150 },
    'the vendor state still holds only what the vendor wrote',
  );
});

test('wheel: the scroll clicks go out at the wheel position with the up/down masks', async () => {
  const element = makePointerElement({ ...SHRINK.rect });
  const { sends } = await forwarderOn(element, SHRINK.streamWidth, SHRINK.streamHeight, 0.5);

  // deltaY 120 > the vendor's 53px threshold: two DOWN clicks (four
  // dispatches), each positioned at the wheel event.
  await element.dispatch('wheel', { clientX: 320, clientY: 180, deltaY: 120 });
  assert.equal(sends.length, 4);
  assert.deepEqual(sends.map(({ x, y }) => ({ x, y })), Array(4).fill({ x: 640, y: 360 }));
  assert.deepEqual(
    sends.map(({ down, up }) => [down, up]),
    [[true, false], [false, false], [true, false], [false, false]],
  );

  // The opposite direction presses UP.
  sends.length = 0;
  await element.dispatch('wheel', { clientX: 100, clientY: 50, deltaY: -120 });
  assert.equal(sends.length, 4);
  assert.deepEqual(sends.map(({ x, y }) => ({ x, y })), Array(4).fill({ x: 200, y: 100 }));
  assert.deepEqual(
    sends.map(({ up, down }) => [up, down]),
    [[true, false], [false, false], [true, false], [false, false]],
  );

  // A sub-threshold tick never reaches the wire (the vendor's own gate).
  sends.length = 0;
  await element.dispatch('wheel', { clientX: 100, clientY: 50, deltaY: 10 });
  assert.deepEqual(sends, []);
});

test('原始大小: the conversion is the identity at scale 1', async () => {
  const element = makePointerElement({ left: 0, top: 0, width: 1920, height: 1080 });
  const { sends } = await forwarderOn(element, SHRINK.streamWidth, SHRINK.streamHeight, 1);

  await element.dispatch('mousemove', { clientX: 37, clientY: 11 });
  await element.dispatch('mousedown', { clientX: 37, clientY: 11, button: 0 });
  await element.dispatch('mouseup', { clientX: 37, clientY: 11, button: 0 });
  assert.deepEqual(sends.map(({ x, y }) => ({ x, y })), Array(3).fill({ x: 37, y: 11 }));
});

// -------------------------------------------------------------------------------------------
// 3. The video path shares the one conversion (RDP WebRTC).
// -------------------------------------------------------------------------------------------

test('the WebRTC video path uses the same single-conversion forwarder', async () => {
  // A 2560x1440 decoded frame in a 1280x720 video box (scale 0.5) — the
  // video deps differ from the canvas only in stream size and fallback
  // geometry; the conversion code is the same module.
  const video = makePointerElement({ left: 0, top: 0, width: 1280, height: 720 });
  video.videoWidth = 2560;
  video.videoHeight = 1440;
  const { sends } = await forwarderOn(video, video.videoWidth, video.videoHeight, 0.5);

  await video.dispatch('mousemove', { clientX: 640, clientY: 360 });
  await video.dispatch('mousedown', { clientX: 640, clientY: 360, button: 0 });
  await video.dispatch('mouseup', { clientX: 640, clientY: 360, button: 0 });
  assert.deepEqual(sends.map(({ x, y }) => ({ x, y })), Array(3).fill({ x: 1280, y: 720 }));
});

// -------------------------------------------------------------------------------------------
// 4. Synthetic dispatches and degenerate bounds keep the sound fallback.
// -------------------------------------------------------------------------------------------

test('synthetic dispatches fall back to the scale-based state mapping', async () => {
  const Guacamole = loadVendor();
  const { createPointerForwarder } = await loadMapping();
  const element = makePointerElement({ ...SHRINK.rect });
  const harness = makeForwarderDeps(element, SHRINK.streamWidth, SHRINK.streamHeight, 0.5);
  const forwarder = createPointerForwarder(harness.deps);
  const mouse = new Guacamole.Mouse(element);
  forwarder.bind(mouse);

  // No DOM event involved: the vendor state coordinates (element-local)
  // convert through the current fit scale, masks preserved.
  mouse.move({ x: 100, y: 50 });
  mouse.press('left');
  mouse.release('left');

  assert.deepEqual(harness.sends.map(({ x, y }) => ({ x, y })), [
    { x: 200, y: 100 },
    { x: 200, y: 100 },
    { x: 200, y: 100 },
  ]);
  assert.deepEqual(
    harness.sends.map(({ left }) => left),
    [false, true, false],
  );
  // The vendor wrote its own state; the forwarder never touched it.
  assert.deepEqual(
    { x: mouse.currentState.x, y: mouse.currentState.y },
    { x: 100, y: 50 },
  );
});

test('a degenerate rect falls back instead of losing the event', async () => {
  const element = makePointerElement({ left: 0, top: 0, width: 0, height: 0 });
  const { sends } = await forwarderOn(element, SHRINK.streamWidth, SHRINK.streamHeight, 0.5);

  await element.dispatch('mousemove', { clientX: 320, clientY: 180 });
  // clientPoint refuses the zero-size bounds; the fallback maps the
  // element-local state point through the fit scale.
  assert.deepEqual(
    sends.map(({ x, y, applyDisplayScale }) => ({ x, y, applyDisplayScale })),
    [{ x: 640, y: 360, applyDisplayScale: false }],
  );
});

// -------------------------------------------------------------------------------------------
// clientPoint: the single conversion's pure math.
// -------------------------------------------------------------------------------------------

test('clientPoint maps viewport coordinates through the rendered bounds', async () => {
  const { clientPoint } = await loadFit();
  const rect = { left: 10, top: 20, width: 960, height: 540 };
  // Quarter-scale fit of a 1920x1080 desktop: bounds-local × 2.
  assert.deepEqual(clientPoint(490, 290, rect, 1920, 1080), { x: 960, y: 540 });
  assert.deepEqual(clientPoint(10, 20, rect, 1920, 1080), { x: 0, y: 0 });
  // Fractional viewport pixels floor toward the desktop pixel.
  assert.deepEqual(clientPoint(10.9, 20.9, rect, 1920, 1080), { x: 1, y: 1 });
  // Enlarged fit: the ratio shrinks the remote coordinates.
  assert.deepEqual(
    clientPoint(1200, 900, { left: 0, top: 0, width: 2400, height: 1800 }, 800, 600),
    { x: 400, y: 300 },
  );
  // Degenerate bounds or stream sizes refuse the mapping (the caller falls
  // back); a point outside the bounds passes through unclamped, as before.
  assert.equal(clientPoint(5, 5, null, 1920, 1080), null);
  assert.equal(clientPoint(5, 5, { left: 0, top: 0, width: 0, height: 10 }, 1920, 1080), null);
  assert.equal(clientPoint(5, 5, { left: 0, top: 0, width: 960, height: NaN }, 1920, 1080), null);
  assert.equal(clientPoint(5, 5, rect, 0, 1080), null);
  assert.equal(clientPoint(5, 5, rect, 1920, -1), null);
  assert.deepEqual(clientPoint(-990, 290, rect, 1920, 1080), { x: -2000, y: 540 });
});

// -------------------------------------------------------------------------------------------
// 5. Session wiring: createSession registers the forwarder's stamp listeners
//    before the vendor Mouse, so a resize + click without a move lands on
//    the desktop center — end to end through the real session code.
// -------------------------------------------------------------------------------------------

function makeElement(tag) {
  return {
    tagName: tag,
    className: '',
    style: {},
    value: '',
    children: [],
    clientWidth: 0,
    clientHeight: 0,
    setAttribute() {},
    append(child) { this.children.push(child); },
    appendChild(child) { this.children.push(child); },
    remove() {},
    addEventListener() {},
    removeEventListener() {},
    focus() {},
    contains: () => false,
    getBoundingClientRect() {
      return { x: 0, y: 0, left: 0, top: 0, width: 0, height: 0 };
    },
  };
}

async function startWiredSession(harness, protocol) {
  const Guacamole = loadVendor();
  // Keep the real Mouse/Position/State/Layer/Event; mock the transport-
  // facing classes the session is built on.
  class Client {
    constructor(tunnel) {
      this.tunnel = tunnel;
      harness.clients.push(this);
    }
    getDisplay() { return harness.display; }
    connect(params) { harness.connectParams = params; }
    sendSize(width, height) { harness.sendSize.push([width, height]); }
    sendMouseState(state, applyDisplayScale) {
      harness.mouse.push({
        x: state.x, y: state.y,
        left: state.left, middle: state.middle, right: state.right,
        up: state.up, down: state.down,
        applyDisplayScale,
      });
    }
    sendKeyEvent() {}
    disconnect() {}
  }
  Client.State = { CONNECTED: 'CONNECTED', DISCONNECTED: 'DISCONNECTED' };
  class Keyboard { reset() {} }
  class Tunnel {
    constructor() {
      this.state = null;
      this.uuid = 'mock-tunnel-uuid';
      this.oninstruction = null;
      this.onerror = null;
      this.onstatechange = null;
      this.sendMessage = () => {};
      this.connect = () => {};
      this.disconnect = () => {};
      this.isConnected = () => true;
    }
  }
  Tunnel.State = {
    CONNECTING: 'CONNECTING', OPEN: 'OPEN', CLOSED: 'CLOSED',
    UNSTABLE: 'UNSTABLE', FAILED: 'FAILED',
  };
  Tunnel.INTERNAL_DATA_OPCODE = '';
  class Parser { receive() {} }
  class Status {
    constructor(code, message) { this.code = code; this.message = message; }
  }
  Status.Code = {
    SUCCESS: 0, SERVER_ERROR: 0x0200, UPSTREAM_TIMEOUT: 0x0203,
    UPSTREAM_NOT_FOUND: 0x020e, fromWebSocketCode: () => 0,
  };
  Guacamole.Client = Client;
  Guacamole.Keyboard = Keyboard;
  Guacamole.Tunnel = Tunnel;
  Guacamole.Parser = Parser;
  Guacamole.Status = Status;

  // The display element is the pointer-capable fake; display.scale plays
  // the vendor's bounds resize (bounds width/height = stream × scale).
  const pointerElement = makePointerElement({ ...SHRINK.rect });
  harness.display = {
    width: SHRINK.streamWidth,
    height: SHRINK.streamHeight,
    onresize: null,
    getWidth() { return this.width; },
    getHeight() { return this.height; },
    setChannelMask() {},
    drawBlob() {},
    getDefaultLayer() { return {}; },
    getElement() { return pointerElement; },
    scale(value) {
      harness.scales.push(value);
      pointerElement.rect.width = SHRINK.streamWidth * value;
      pointerElement.rect.height = SHRINK.streamHeight * value;
    },
  };
  harness.pointerElement = pointerElement;

  globalThis.document = {
    createElement: tag => makeElement(tag),
    activeElement: null,
    body: { scrollLeft: 0, scrollTop: 0 },
  };
  globalThis.window = globalThis;
  globalThis.matchMedia = () => ({ matches: false });
  globalThis.devicePixelRatio = 1;
  globalThis.location = { protocol: 'http:', host: '127.0.0.1:18080' };
  globalThis.ResizeObserver = class {
    constructor(callback) { harness.observers.push(this); this.callback = callback; }
    observe() {}
    disconnect() {}
  };
  globalThis.WebSocket = class {
    constructor(url, protocol) { harness.sockets.push([url, protocol]); }
    send() {}
    close() {}
  };
  harness.mount = makeElement('div');

  const { createSession } = await loadSession();
  const session = createSession({
    connection: { id: 'conn-1', protocol },
    mount: harness.mount,
    webrtc: false,
    onState: () => {},
    onClipboard: () => {},
    onModifiers: () => {},
    onEscape: () => {},
    onRetryWithoutWebrtc: () => {},
  });
  const client = harness.clients[harness.clients.length - 1];
  client.onstatechange(Guacamole.Client.State.CONNECTED);
  return session;
}

function newHarness() {
  return {
    connectParams: null, sendSize: [], mouse: [], scales: [], sockets: [],
    observers: [], clients: [],
  };
}

function triggerResize(harness, width, height) {
  harness.mount.clientWidth = width;
  harness.mount.clientHeight = height;
  for (const observer of harness.observers) observer.callback();
}

test('session wiring: resize then click without a move lands on the desktop center', async () => {
  const harness = newHarness();
  const session = await startWiredSession(harness, 'vnc');
  triggerResize(harness, 960, 540); // shrink fit, scale 0.5
  assert.ok(Math.abs(harness.scales.at(-1) - 0.5) < 1e-12);
  assert.deepEqual(harness.pointerElement.rect, { left: 0, top: 0, width: 960, height: 540 });

  // A move, then the window shrinks again and the user clicks the same
  // screen point without moving: the forwarder's stamps precede the vendor
  // Mouse (guac.js wiring), so the click converts from the event against
  // the NEW bounds — the desktop center — not from stale state.
  await harness.pointerElement.dispatch('mousemove', { clientX: 320, clientY: 180 });
  assert.deepEqual(harness.mouse.at(-1), {
    x: 640, y: 360, left: false, middle: false, right: false, up: false, down: false,
    applyDisplayScale: false,
  });
  triggerResize(harness, 480, 270); // scale 0.25
  await harness.pointerElement.dispatch('mousedown', { clientX: 240, clientY: 135, button: 0 });
  await harness.pointerElement.dispatch('mouseup', { clientX: 240, clientY: 135, button: 0 });
  assert.deepEqual(harness.mouse.slice(1).map(({ x, y }) => ({ x, y })), [
    { x: 960, y: 540 },
    { x: 960, y: 540 },
  ]);
  assert.deepEqual(harness.sendSize, [], 'VNC never sends a remote resize');

  // 原始大小: the identity conversion through the session.
  assert.equal(session.setDisplayMode('actual'), true);
  assert.equal(harness.scales.at(-1), 1);
  await harness.pointerElement.dispatch('mousemove', { clientX: 960, clientY: 540 });
  assert.deepEqual(harness.mouse.at(-1), {
    x: 960, y: 540, left: false, middle: false, right: false, up: false, down: false,
    applyDisplayScale: false,
  });
});

test('session wiring: RDP keeps the remote resize and the same pointer path', async () => {
  const harness = newHarness();
  await startWiredSession(harness, 'rdp');
  triggerResize(harness, 1280, 720);
  assert.deepEqual(harness.sendSize, [[1280, 720]], 'RDP resizes server-side');
  // The desktop follows the window: at the resized 1280x720 the fit is 1:1
  // (display still reports 1920x1080 until the resized frames land, so the
  // bounds shrink to the contain fit — the pointer converts through them).
  const scale = harness.scales.at(-1);
  await harness.pointerElement.dispatch('mousemove', {
    clientX: harness.pointerElement.rect.width / 2,
    clientY: harness.pointerElement.rect.height / 2,
  });
  const last = harness.mouse.at(-1);
  assert.ok(
    Math.abs(last.x - 960) < 1 && Math.abs(last.y - 540) < 1,
    `the center of the bounds maps to the desktop center (got ${last.x},${last.y})`,
  );
  assert.ok(scale > 0);
});
