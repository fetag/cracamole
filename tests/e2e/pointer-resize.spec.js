// Real-browser (Playwright/CDP) trusted-input regression for the pointer
// mapping fix: resize the viewport, then click or wheel WITHOUT moving the
// pointer, and assert the coordinates that go out on the wire.
//
// The page under test is a self-contained harness — no backend, no
// CRACAMOLE_URL: the real vendor guacamole.js and the real session modules
// (createSession) run in the page with the transport-facing Guacamole
// classes mocked, over a real CSS layout (the bounds div is sized by
// display.scale and centered by flexbox, so getBoundingClientRect, the
// ResizeObserver re-fit and the letterbox offsets are all the browser's
// own). Input is trusted CDP input (page.mouse / page.setViewportSize /
// page.mouse.wheel), so the event dispatch timing — including any
// microtask or task boundary the browser runs between listener callbacks
// of a user-triggered event — is real, which the node shim cannot
// reproduce.
//
// RUN STATUS: RUN in the authoring environment on chromium — the system
// lacked the browser's shared libraries and fontconfig config, so a
// user-level extraction was set up first (apt-get download + dpkg-deb -x of
// the missing libs into a prefix on LD_LIBRARY_PATH, plus a FONTCONFIG_FILE
// over extracted fonts); with that, all 5 tests below pass on the
// chromium headless shell with trusted CDP input. firefox and webkit were
// NOT run (their browsers are not installed here). The spec is executable
// on any machine with the browsers installed:
//   cd tests/e2e && npm ci && npx playwright install chromium \
//     && npx playwright test pointer-resize.spec.js --project=chromium
// RDP WebRTC video is not covered here (it needs the real media stack);
// the video path shares the canvas forwarder and is pinned by the node
// regression in pointer-mapping.test.js.
const { test, expect } = require('@playwright/test');
const fs = require('node:fs');
const path = require('node:path');

const webRoot = path.join(__dirname, '../../web');
const VENDOR = path.join(webRoot, 'vendor', 'guacamole.js');

// The harness page: a 1920x1080 desktop session (classic canvas path) in a
// mount that mirrors the real app's layout rules (web/css/layout.css):
// .display-host is absolute inset:0 and flex-centers the vendor bounds div
// (flex-shrink: 0 — the bounds keep the full fitted rectangle and the mount
// clips a centered overflow), and the IME textarea is a 1px absolute that
// never joins the flex row. The mock display sizes the bounds div exactly
// like the vendor's Display.scale (bounds width/height = stream × scale), so
// the rendered bounds — and the pointer mapping over them — are real layout.
function harnessHtml(protocol) {
  return `<!doctype html>
<html><head><meta charset="utf-8"><style>
html, body { margin: 0; height: 100%; }
#mount { position: fixed; inset: 0; overflow: hidden; }
.display-host { position: absolute; inset: 0; display: flex;
  align-items: center; justify-content: center; }
.display-host > * { flex-shrink: 0; }
.terminal-ime { position: absolute; inset-block-start: 0;
  inset-inline-start: 0; inline-size: 1px; block-size: 1px;
  padding: 0; border: 0; opacity: 0.01; }
</style></head>
<body>
<div id="mount"></div>
<script src="/vendor/guacamole.js"></script>
<script type="module">
import { createSession } from '/js/session/guac.js';

// Defense in depth: the mocked client never connects the tunnel, but stub
// the socket anyway so nothing can attempt a real connection.
window.WebSocket = class { constructor() {} send() {} close() {} };

const STREAM_W = 1920, STREAM_H = 1080;
const sent = [];
window.__sent = sent;
window.__scale = 1;
window.__sizes = [];

const bounds = document.createElement('div');
bounds.style.position = 'relative';
const display = {
  width: STREAM_W,
  height: STREAM_H,
  onresize: null,
  getWidth: () => STREAM_W,
  getHeight: () => STREAM_H,
  setChannelMask() {},
  drawBlob() {},
  getDefaultLayer: () => ({}),
  getElement: () => bounds,
  scale(value) {
    window.__scale = value;
    bounds.style.width = STREAM_W * value + 'px';
    bounds.style.height = STREAM_H * value + 'px';
  },
};

// Keep the real Mouse/Position/State/Layer/Event; mock the transport-
// facing classes the session is built on.
class Client {
  constructor(tunnel) { this.tunnel = tunnel; window.__client = this; }
  getDisplay() { return display; }
  connect(params) { window.__connectParams = params; }
  sendSize(width, height) { window.__sizes.push([width, height]); }
  sendMouseState(state, applyDisplayScale) {
    sent.push({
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
class Tunnel {
  constructor() {
    this.state = null; this.uuid = 'harness';
    this.oninstruction = null; this.onerror = null; this.onstatechange = null;
    this.sendMessage = () => {};
    this.connect = () => {}; this.disconnect = () => {};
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
class Keyboard { reset() {} }
Guacamole.Client = Client;
Guacamole.Tunnel = Tunnel;
Guacamole.Parser = Parser;
Guacamole.Status = Status;
Guacamole.Keyboard = Keyboard;

const session = createSession({
  connection: { id: 'harness-1', protocol: '${protocol}' },
  mount: document.getElementById('mount'),
  webrtc: false,
  onState: () => {},
  onClipboard: () => {},
  onModifiers: () => {},
  onEscape: () => {},
  onRetryWithoutWebrtc: () => {},
});
window.__session = session;
window.__client.onstatechange(Guacamole.Client.State.CONNECTED);
window.__ready = true;
</script>
</body></html>`;
}

async function harnessPage(page, protocol = 'vnc') {
  await page.route('**/*', route => {
    const url = new URL(route.request().url());
    if (url.pathname === '/' || url.pathname === '/index.html') {
      route.fulfill({
        status: 200,
        contentType: 'text/html; charset=utf-8',
        body: harnessHtml(protocol),
      });
      return;
    }
    const file = path.join(webRoot, url.pathname);
    if (!file.startsWith(webRoot) || !fs.existsSync(file)) {
      route.fulfill({ status: 404, body: 'not found' });
      return;
    }
    route.fulfill({
      status: 200,
      contentType: file.endsWith('.js') ? 'text/javascript; charset=utf-8' : 'text/plain',
      body: fs.readFileSync(file),
    });
  });
  await page.goto('http://pointer-harness.test/');
  await page.waitForFunction(() => window.__ready === true, null, { timeout: 15000 });
}

const waitScale = (page, scale) =>
  page.waitForFunction(target => Math.abs(window.__scale - target) < 1e-9, scale, {
    timeout: 15000,
  });

// A full mouse state object for exact assertions.
const state = (x, y, buttons = {}) => ({
  x, y,
  left: false, middle: false, right: false, up: false, down: false,
  applyDisplayScale: false,
  ...buttons,
});

test.describe('pointer resize regression (trusted CDP input)', () => {
  test('resize then click without a move lands on the new-bounds coordinates', async ({ page }) => {
    await harnessPage(page);
    // 1920x1080 desktop, shrink fit at a 960x540 viewport: scale 0.5.
    await page.setViewportSize({ width: 960, height: 540 });
    await waitScale(page, 0.5);

    // A trusted move under the old layout.
    await page.mouse.move(320, 180);
    await page.waitForFunction(() => window.__sent.length > 0);
    expect(await page.evaluate(() => window.__sent.at(-1))).toMatchObject(
      state(640, 360),
    );

    // The window shrinks to a 32:9 viewport: the bounds letterbox to
    // 480x270 at x=240 (scale 0.25). The pointer does NOT move; the user
    // clicks the same screen point.
    await page.setViewportSize({ width: 960, height: 270 });
    await waitScale(page, 0.25);
    await page.mouse.down();
    await page.mouse.up();

    // (320−240) × 1920 / 480 = 320; 180 × 1080 / 270 = 720. The stale
    // state would give 1280,720 (element-local 320,180 × 4) and the old
    // write-back would drift further — neither may appear.
    const last2 = await page.evaluate(() => window.__sent.slice(-2));
    expect(last2).toEqual([state(320, 720, { left: true }), state(320, 720)]);
    // VNC never resizes the remote desktop, whatever the window does.
    expect(await page.evaluate(() => window.__sizes)).toEqual([]);
  });

  test('press and release at the bounds center agree with the move', async ({ page }) => {
    await harnessPage(page);
    await page.setViewportSize({ width: 960, height: 540 });
    await waitScale(page, 0.5);
    // Center of the 960x540 bounds → desktop center.
    await page.mouse.move(480, 270);
    await page.waitForFunction(() => window.__sent.length > 0);
    expect(await page.evaluate(() => window.__sent.at(-1))).toMatchObject(
      state(960, 540),
    );
    await page.mouse.down();
    await page.mouse.up();
    const last3 = await page.evaluate(() => window.__sent.slice(-3));
    expect(last3).toEqual([
      state(960, 540),
      state(960, 540, { left: true }),
      state(960, 540),
    ]);
  });

  test('wheel scrolls at the wheel position with the down mask', async ({ page }) => {
    await harnessPage(page);
    await page.setViewportSize({ width: 960, height: 540 });
    await waitScale(page, 0.5);
    await page.mouse.move(480, 270);
    await page.waitForFunction(() => window.__sent.length > 0);
    // deltaY 120 > the vendor's 53px threshold: two DOWN clicks.
    await page.mouse.wheel(0, 120);
    await page.waitForFunction(() => window.__sent.length >= 5);
    const wheels = await page.evaluate(() => window.__sent.slice(-4));
    expect(wheels.map(({ x, y }) => ({ x, y }))).toEqual(
      Array(4).fill({ x: 960, y: 540 }),
    );
    expect(wheels.map(({ down, up }) => [down, up])).toEqual([
      [true, false],
      [false, false],
      [true, false],
      [false, false],
    ]);
  });

  test('原始大小: the conversion is the identity through the session', async ({ page }) => {
    await harnessPage(page);
    await page.setViewportSize({ width: 960, height: 270 });
    await waitScale(page, 0.25);
    // 原始大小: the bounds become the full 1920x1080 desktop, centered —
    // negative offsets at this viewport (the mount clips, the rect stays).
    expect(await page.evaluate(() => {
      window.__session.setDisplayMode('actual');
      return window.__scale;
    })).toBe(1);
    await page.mouse.move(100, 100);
    await page.waitForFunction(() => window.__sent.length > 0);
    // rect.left = (960−1920)/2 = −480; rect.top = (270−1080)/2 = −405:
    // (100+480) × 1 = 580; (100+405) × 1 = 505.
    expect(await page.evaluate(() => window.__sent.at(-1))).toMatchObject(
      state(580, 505),
    );
  });

  test('RDP classic: the remote resize is kept and the pointer path matches', async ({ page }) => {
    await harnessPage(page, 'rdp');
    await page.setViewportSize({ width: 960, height: 540 });
    await waitScale(page, 0.5);
    await page.setViewportSize({ width: 1280, height: 720 });
    await waitScale(page, 2 / 3);
    // RDP resizes the desktop server-side (the mock records every resize,
    // including the initial fit), then the fit follows: 1280x720 bounds at
    // scale 2/3.
    const sizes = await page.evaluate(() => window.__sizes);
    expect(sizes.at(-1)).toEqual([1280, 720]);
    expect(sizes.length).toBeGreaterThanOrEqual(2);
    await page.mouse.move(640, 360);
    await page.waitForFunction(() => window.__sent.length > 0);
    // 640 × 1920 / 1280 = 960; 360 × 1080 / 720 = 540 — the desktop center.
    expect(await page.evaluate(() => window.__sent.at(-1))).toMatchObject(
      state(960, 540),
    );
  });
});
