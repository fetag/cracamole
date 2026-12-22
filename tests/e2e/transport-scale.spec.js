const { test, expect } = require('@playwright/test');
const { ready, login, addConnection } = require('./helpers');

// Phase 5 (VNC transport quality / resolution cap) browser acceptance, revised
// to the user's "最高 2K" cap: the Web VNC transport is hard-capped at
// 2560×1440 (1440p) server-side. There is no 4K and no native option — a Web
// VNC session never receives a 4K or native 5K frame, however large the mount
// or the device pixel ratio. The modes are 自動 (auto: display area × DPR,
// capped), 1440p and 1080p (fixed caps), kept independent of the
// 適合視窗/原始大小 display mode.
//
// The server-side half (the capped output framebuffer, the wire negotiation,
// the output→native pointer mapping, the budget) is pinned by the Rust suites
// (proto-vnc scale.rs unit tests — including `auto_hard_caps_an_oversized_
// request_at_1440p` — and vnc_cases.rs vnc_s_*); the client logic (auto target
// = mount × DPR, instruction formatting) by transport-scale.test.js and
// session-fit.test.js, which run everywhere. This spec measures the
// user-visible contract in a real browser: choosing a transport quality caps
// the resolution the browser RECEIVES (the Guacamole canvas backing store
// equals the received frame resolution — the vendor scales the canvas with
// CSS, never the backing), the control rides the one existing tunnel (no
// re-handshake, no RFB resize), and the native option is gone.
//
// The 5K fixture (5120×2880) is the acceptance desktop: it is larger than the
// cap, so every mode visibly downscales and a leaked native frame would be
// obvious. Skip unless CRACAMOLE_VNC_5K_PORT is set (scripts/vnc_dev.sh
// forwards it). Outgoing-frame observation needs the chromium CDP Network
// domain.

const VNC_5K_HOST = process.env.CRACAMOLE_VNC_5K_HOST || '127.0.0.1';
const VNC_5K_PORT = process.env.CRACAMOLE_VNC_5K_PORT || '';
const VNC_5K_PASSWORD = process.env.CRACAMOLE_VNC_PASSWORD || 'fixture1';
const DESKTOP_W = 5120;
const DESKTOP_H = 2880;
// The hard cap the server enforces for every mode.
const CAP_W = 2560;
const CAP_H = 1440;

test.beforeAll(async ({ request }) => ready(request));

test.beforeEach(async ({ page }) => {
  page.on('pageerror', error => {
    throw error;
  });
});

// The received resolution: the Guacamole display canvas's backing store. The
// vendor's display.scale() (適合視窗/原始大小) is a CSS transform on the
// canvas, so canvas.width/height stay the received frame's pixel resolution —
// exactly what transport quality caps.
async function receivedResolution(page) {
  return page.locator('.display-host canvas').first().evaluate(el => ({
    width: el.width,
    height: el.height,
  }));
}

test('vnc transport quality: every mode is hard-capped at 1440p and never re-handshakes', async ({ page, context }) => {
  test.skip(!VNC_5K_PORT, 'needs the 5K VNC fixture (CRACAMOLE_VNC_5K_PORT)');
  test.skip(
    test.info().project.name !== 'chromium',
    'outgoing vscale frame observation needs the chromium CDP Network domain',
  );

  const cdp = await context.newCDPSession(page);
  await cdp.send('Network.enable');
  const tunnelSockets = new Set();
  const sentInstructions = [];
  cdp.on('Network.webSocketCreated', event => {
    if (event.url.includes('/tunnel')) tunnelSockets.add(event.webSocketId);
  });
  cdp.on('Network.webSocketFrameSent', event => {
    if (!tunnelSockets.has(event.webSocketId)) return;
    const data = event.frame && event.frame.payloadData;
    if (typeof data === 'string') sentInstructions.push(data);
  });

  const name = `VNC quality ${Date.now()}`;
  await login(page);
  await addConnection(page, name, 'vnc', VNC_5K_HOST, VNC_5K_PORT, VNC_5K_PASSWORD);
  await page.getByRole('button', { name: `連線 ${name}`, exact: true }).click();
  await expect(page.locator('#terminal-status')).toHaveText('已連線', { timeout: 30000 });

  // The transport-quality control is a VNC session control, distinct from the
  // 適合視窗/原始大小 display toggle, and defaults to 自動 (auto). It offers
  // exactly the three capped modes — no native / 4K option.
  const quality = page.getByLabel('傳輸品質');
  await expect(quality).toBeVisible();
  await expect(quality).toBeEnabled();
  await expect(quality).toHaveValue('auto');
  await expect(quality.locator('option')).toHaveCount(3);
  await expect(quality).not.toContainText('原始解析度');
  await expect(
    page.getByRole('button', { name: '適合視窗', exact: true }),
  ).toBeVisible();

  // Exactly one tunnel, and it carries the vscale capability in the query.
  expect(tunnelSockets.size, 'one tunnel').toBe(1);

  const sentVscale = mode =>
    sentInstructions.some(t => t.includes('vscale') && t.includes(mode));

  // The 5K desktop is larger than the cap, so a native frame would be 5120 wide.
  // 1440p: the received resolution is exactly the 2560×1440 cap (never the 5K
  // source), and the control rides the tunnel.
  const mark = sentInstructions.length;
  await quality.selectOption('1440p');
  await expect
    .poll(async () => {
      const res = await receivedResolution(page);
      return res.width === CAP_W && res.height === CAP_H ? 'capped' : `${res.width}x${res.height}`;
    }, { timeout: 15000 })
    .toBe('capped');
  expect(sentInstructions.slice(mark).some(t => t.includes('vscale')), 'a vscale frame went out').toBe(true);
  expect(sentVscale('1440p'), 'the 1440p mode went out').toBe(true);
  // 原始大小 stays a separate control: the canvas is still the visual.
  await expect(page.locator('.display-host')).toBeVisible();
  await expect(page.locator('video.terminal-video')).toHaveCount(0);

  // 1080p: the received resolution is the 1920×1080 class; still one tunnel.
  const markFhd = sentInstructions.length;
  await quality.selectOption('1080p');
  await expect
    .poll(async () => {
      const res = await receivedResolution(page);
      return res.width === 1920 && res.height === 1080 ? 'capped' : `${res.width}x${res.height}`;
    }, { timeout: 15000 })
    .toBe('capped');
  expect(sentInstructions.slice(markFhd).some(t => t.includes('vscale')), '1080p sent a vscale').toBe(true);
  expect(sentVscale('1080p'), 'the 1080p mode went out').toBe(true);

  // auto: the received resolution never exceeds the cap (and is below the 5K
  // source). On this viewport the exact value is mount-bound, so assert the
  // ceiling rather than an exact size.
  await quality.selectOption('auto');
  await expect
    .poll(async () => {
      const res = await receivedResolution(page);
      return res.width <= CAP_W && res.height <= CAP_H && res.width < DESKTOP_W
        ? 'capped'
        : `${res.width}x${res.height}`;
    }, { timeout: 15000 })
    .toBe('capped');

  // Every switch rode the one tunnel: no re-handshake, no second socket.
  expect(tunnelSockets.size, 'still one tunnel across switches').toBe(1);
  // A VNC session never sends a remote resize (the desktop is fixed); the
  // transport control must not have introduced one. (Same shape as the
  // existing corner-pointer CDP test: a VNC tunnel has zero size frames.)
  expect(
    sentInstructions.filter(text => /size~/.test(text)),
    'no remote size instruction',
  ).toHaveLength(0);

  await page.getByRole('button', { name: '中斷連線', exact: true }).click();
  await expect(page.locator('#terminal-status')).not.toHaveText('已連線');
});

test('vnc transport quality: auto never exceeds the 2560×1440 ceiling on a large viewport', async ({ page }) => {
  test.skip(!VNC_5K_PORT, 'needs the 5K VNC fixture (CRACAMOLE_VNC_5K_PORT)');
  const name = `VNC auto ${Date.now()}`;
  await login(page);
  await addConnection(page, name, 'vnc', VNC_5K_HOST, VNC_5K_PORT, VNC_5K_PASSWORD);
  // A viewport whose mount × DPR (headless DPR is 1) exceeds the cap, so auto
  // is clamp-bound rather than mount-bound: the ceiling must hold.
  await page.setViewportSize({ width: 4096, height: 2304 });
  await page.getByRole('button', { name: `連線 ${name}`, exact: true }).click();
  await expect(page.locator('#terminal-status')).toHaveText('已連線', { timeout: 30000 });
  const quality = page.getByLabel('傳輸品質');
  await expect(quality).toHaveValue('auto');
  // The received resolution is hard-capped at 2560×1440 and is strictly smaller
  // than the 5K source (auto never enlarges, always caps).
  await expect
    .poll(async () => {
      const res = await receivedResolution(page);
      return res.width <= CAP_W && res.height <= CAP_H && res.width < DESKTOP_W
        ? 'capped'
        : `${res.width}x${res.height}`;
    }, { timeout: 15000 })
    .toBe('capped');
  await page.getByRole('button', { name: '中斷連線', exact: true }).click();
});

test('vnc transport quality: the control is hidden for non-VNC sessions', async ({ page }) => {
  // The select is a VNC-only control; before any session it is hidden, and the
  // mocked-createSession suite (session-fit.test.js) pins the protocol gating
  // everywhere Playwright cannot run.
  await login(page);
  await expect(page.getByLabel('傳輸品質')).toBeHidden();
});
