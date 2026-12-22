// Mocked-DOM createSession verification (Phase 3 scaling acceptance): runs
// where Playwright cannot (no browser runtime in every environment) and
// pins the same contracts the real-browser specs measure — that a window
// resize really re-fits the Guacamole display (display.scale), that VNC
// never sends a size instruction on resize (the handshake size rides in the
// tunnel URL query, not as an instruction), that VNC never opts the tunnel
// into WebRTC while RDP still does, and that pointer events go out as
// fitted desktop coordinates with the single conversion. The real-browser
// half (rendered bounds, outgoing WebSocket frames) lives in
// tests/e2e/vnc.spec.js. (run: node --test session-fit.test.js)
const test = require('node:test');
const assert = require('node:assert');
const path = require('node:path');
const { pathToFileURL } = require('node:url');

const loadSession = () =>
  import(pathToFileURL(path.join(__dirname, '../../web/js/session/guac.js')).href);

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

// Install the DOM/Guacamole globals createSession touches and return the
// recorder harness. Every test installs its own set; the recorders are the
// assertions' source of truth.
function installGlobals(desktopWidth, desktopHeight) {
  const harness = {
    connectParams: null,
    sendSize: [],
    mouse: [],
    scales: [],
    sockets: [],
    observers: [],
    clients: [],
    mice: [],
    reopened: false,
  };
  const displayElement = makeElement('div');
  const display = {
    width: desktopWidth,
    height: desktopHeight,
    onresize: null,
    getWidth() { return this.width; },
    getHeight() { return this.height; },
    setChannelMask() {},
    drawBlob() {},
    getElement() { return displayElement; },
    scale(value) { harness.scales.push(value); },
  };
  class Client {
    constructor(tunnel) {
      this.tunnel = tunnel;
      harness.clients.push(this);
    }
    getDisplay() { return display; }
    connect(params) { harness.connectParams = params; }
    sendSize(width, height) { harness.sendSize.push([width, height]); }
    sendMouseState(state, applyDisplayScale) {
      harness.mouse.push({ x: state.x, y: state.y, applyDisplayScale });
    }
    sendKeyEvent() {}
    disconnect() {}
  }
  Client.State = { CONNECTED: 'CONNECTED', DISCONNECTED: 'DISCONNECTED' };
  class Mouse {
    constructor(element) {
      this.element = element;
      harness.mice.push(this);
    }
  }
  class Keyboard {
    reset() {}
  }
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
    CONNECTING: 'CONNECTING',
    OPEN: 'OPEN',
    CLOSED: 'CLOSED',
    UNSTABLE: 'UNSTABLE',
    FAILED: 'FAILED',
  };
  Tunnel.INTERNAL_DATA_OPCODE = '';
  class Parser {
    receive() {}
  }
  class Status {
    constructor(code, message) {
      this.code = code;
      this.message = message;
    }
  }
  Status.Code = {
    SUCCESS: 0,
    SERVER_ERROR: 0x0200,
    UPSTREAM_TIMEOUT: 0x0203,
    UPSTREAM_NOT_FOUND: 0x020e,
    fromWebSocketCode: () => 0,
  };
  globalThis.Guacamole = {
    Client, Mouse, Keyboard, Tunnel, Parser, Status,
    Layer: { OVER: 0xe },
  };
  globalThis.document = {
    createElement: tag => makeElement(tag),
    activeElement: null,
  };
  globalThis.window = {
    matchMedia: () => ({ matches: false }),
    setTimeout: (...args) => setTimeout(...args),
    clearTimeout: handle => clearTimeout(handle),
  };
  globalThis.location = { protocol: 'http:', host: '127.0.0.1:18080' };
  globalThis.ResizeObserver = class {
    constructor(callback) {
      this.callback = callback;
      harness.observers.push(this);
    }
    observe() {}
    disconnect() {}
  };
  globalThis.WebSocket = class {
    constructor(url, protocol) {
      harness.sockets.push([url, protocol]);
    }
    send() {}
    close() {}
  };
  harness.display = display;
  harness.mount = makeElement('div');
  return harness;
}

// Create a session and drive it to CONNECTED (the state the ResizeObserver
// callback and the fit path require).
async function startSession(harness, protocol, options = {}) {
  const { createSession } = await loadSession();
  const session = createSession({
    connection: { id: 'conn-1', protocol },
    mount: harness.mount,
    webrtc: options.webrtc ?? false,
    onState: () => {},
    onClipboard: () => {},
    onModifiers: () => {},
    onEscape: () => {},
    onRetryWithoutWebrtc: () => { harness.reopened = true; },
  });
  const client = harness.clients[harness.clients.length - 1];
  client.onstatechange(globalThis.Guacamole.Client.State.CONNECTED);
  return session;
}

// Simulate a browser window resize: the ResizeObserver callback fires with
// the new mount size.
function triggerResize(harness, width, height) {
  harness.mount.clientWidth = width;
  harness.mount.clientHeight = height;
  for (const observer of harness.observers) observer.callback();
}

test('VNC never opts the tunnel into WebRTC; RDP with the flag still does', async () => {
  const vnc = installGlobals(1920, 1080);
  await startSession(vnc, 'vnc', { webrtc: true });
  // Even with the browser-side flag on, a VNC session keeps the classic
  // WebSocket path: the opt-in parameter is never added.
  assert.match(vnc.connectParams, /binary=1/);
  assert.doesNotMatch(vnc.connectParams, /webrtc/);
  assert.equal(vnc.sockets.length, 0, 'no media socket is ever created');

  const rdp = installGlobals(1920, 1080);
  await startSession(rdp, 'rdp', { webrtc: true });
  assert.match(rdp.connectParams, /webrtc=1/);
});

test('VNC resize re-fits the display and never sends a size instruction', async () => {
  const harness = installGlobals(1920, 1080);
  const session = await startSession(harness, 'vnc');
  assert.equal(session.getDisplayMode(), 'fit', '適合視窗 is the default');

  // A large viewport: the fit really enlarges past 1:1 (height-limited).
  triggerResize(harness, 2560, 1340);
  assert.deepEqual(harness.sendSize, [], 'VNC must not send a remote resize');
  assert.equal(harness.scales.length, 1);
  assert.ok(
    Math.abs(harness.scales[0] - 1340 / 1080) < 1e-9,
    `fit scale ${harness.scales[0]} must equal the contain ratio`,
  );
  assert.ok(harness.scales[0] > 1, 'fit enlarges past 1:1');

  // A small viewport shrinks further — the same single conversion path.
  triggerResize(harness, 900, 500);
  assert.deepEqual(harness.sendSize, []);
  assert.ok(Math.abs(harness.scales[1] - 500 / 1080) < 1e-9);
  assert.ok(harness.scales[1] < 1, 'fit shrinks below 1:1');

  // 原始大小: exactly 1:1 regardless of the viewport; back to fit restores
  // the contain ratio.
  assert.equal(session.setDisplayMode('actual'), true);
  assert.equal(harness.scales.at(-1), 1);
  triggerResize(harness, 2560, 1340);
  assert.equal(harness.scales.at(-1), 1, 'actual stays 1:1 across resizes');
  assert.deepEqual(harness.sendSize, []);
  assert.equal(session.setDisplayMode('fit'), true);
  assert.ok(Math.abs(harness.scales.at(-1) - 1340 / 1080) < 1e-9);

  // A server-side desktop change (e.g. a rotated 5K VNC server) re-fits
  // through the same path — still no client size instruction.
  harness.display.width = 2880;
  harness.display.height = 5120;
  harness.display.onresize();
  assert.deepEqual(harness.sendSize, []);
  assert.ok(
    Math.abs(harness.scales.at(-1) - 1340 / 5120) < 1e-9,
    'rotated 5K re-fit is height-limited by the current viewport',
  );
});

test('RDP keeps the remote resize; the fit follows the resized desktop', async () => {
  const harness = installGlobals(1920, 1080);
  await startSession(harness, 'rdp');
  triggerResize(harness, 1280, 720);
  // RDP resizes the desktop server-side to the window.
  assert.deepEqual(harness.sendSize, [[1280, 720]]);
  // Until the resized frames land, the old-resolution display fits down.
  assert.ok(Math.abs(harness.scales.at(-1) - 2 / 3) < 1e-9);
  // The resized desktop arrives: the fit becomes 1:1, still no letterbox.
  harness.display.width = 1280;
  harness.display.height = 720;
  harness.display.onresize();
  assert.equal(harness.scales.at(-1), 1);
});

test('terminals never enlarge, keep the remote resize and reject the mode', async () => {
  const harness = installGlobals(800, 600);
  const session = await startSession(harness, 'ssh');
  triggerResize(harness, 2560, 1340);
  assert.deepEqual(harness.sendSize, [[2560, 1340]], 'ssh keeps the PTY resize');
  // The shrink policy: a small desktop in a big mount stays 1:1.
  assert.equal(harness.scales.at(-1), 1);
  assert.equal(session.setDisplayMode('actual'), false, 'terminals have no mode');
  assert.equal(session.setDisplayMode('fit'), false);
});

test('pointer events go out as fitted desktop coordinates (single conversion)', async () => {
  // Exact 1:2 shrink: a 1920x1080 desktop in a 960x540 mount.
  const shrunk = installGlobals(1920, 1080);
  const shrunkSession = await startSession(shrunk, 'vnc');
  triggerResize(shrunk, 960, 540);
  assert.ok(Math.abs(shrunk.scales.at(-1) - 0.5) < 1e-12);
  const mouse = shrunk.mice[0];
  mouse.onmousemove({ x: 320, y: 180 });
  assert.deepEqual(shrunk.mouse.at(-1), {
    x: 640, y: 360, applyDisplayScale: false,
  }, 'the vendor display-scale division must not apply a second factor');
  // The far corner maps onto the desktop corner (minus the 2px inset).
  mouse.onmousemove({ x: 958, y: 538 });
  assert.deepEqual(shrunk.mouse.at(-1), { x: 1916, y: 1076, applyDisplayScale: false });
  // 原始大小: the conversion is the identity.
  shrunkSession.setDisplayMode('actual');
  mouse.onmousemove({ x: 37, y: 11 });
  assert.deepEqual(shrunk.mouse.at(-1), { x: 37, y: 11, applyDisplayScale: false });

  // Enlarged fit: exact 3x (800x600 desktop in a 2400x1800 mount).
  const enlarged = installGlobals(800, 600);
  await startSession(enlarged, 'vnc');
  triggerResize(enlarged, 2400, 1800);
  assert.ok(Math.abs(enlarged.scales.at(-1) - 3) < 1e-12);
  enlarged.mice[0].onmousemove({ x: 900, y: 540 });
  assert.deepEqual(enlarged.mouse.at(-1), { x: 300, y: 180, applyDisplayScale: false });
});

test('VNC opts the tunnel into transport scaling; RDP and terminals do not', async () => {
  // The `vscale=1` query parameter announces the transport-scale capability in
  // the handshake (tunnel.rs), so the daemon-side VNC plugin honours mid-session
  // `vscale` control instructions. It is VNC-only: RDP and the terminals never
  // see it, and the browser-side default quality is auto (transport-scale.js).
  const vnc = installGlobals(1920, 1080);
  const vncSession = await startSession(vnc, 'vnc');
  assert.match(vnc.connectParams, /binary=1/, 'the binary frame channel is still requested');
  assert.match(vnc.connectParams, /vscale=1/, 'VNC announces the transport-scale capability');
  assert.equal(vncSession.getTransportQuality(), 'auto', 'auto is the default transport quality');

  const rdp = installGlobals(1920, 1080);
  const rdpSession = await startSession(rdp, 'rdp');
  assert.doesNotMatch(rdp.connectParams, /vscale/, 'RDP never announces vscale');
  assert.equal(rdpSession.getTransportQuality(), null, 'RDP has no transport quality');
  assert.equal(rdpSession.setTransportQuality('1440p'), false, 'RDP rejects the mode');

  const ssh = installGlobals(800, 600);
  const sshSession = await startSession(ssh, 'ssh');
  assert.doesNotMatch(ssh.connectParams, /vscale/, 'terminals never announce vscale');
  assert.equal(sshSession.getTransportQuality(), null);
  assert.equal(sshSession.setTransportQuality('native'), false, 'terminals reject the mode');
});
