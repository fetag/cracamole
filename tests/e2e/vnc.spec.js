const { test, expect } = require('@playwright/test');
const { ready, login, visibleInk, addConnection, selectProtocol } = require('./helpers');

// The VNC fixture is tests/vnc (TigerVNC with VNC password authentication). Forward its port first:
//   ssh -N -L 15901:127.0.0.1:15901 user@docker-host
// The fixture-backed tests are skipped unless CRACAMOLE_VNC_PORT is set (scripts/vnc_dev.sh sets it).
const VNC_HOST = process.env.CRACAMOLE_VNC_HOST || '127.0.0.1';
const VNC_PORT = process.env.CRACAMOLE_VNC_PORT || '';
const VNC_PASSWORD = process.env.CRACAMOLE_VNC_PASSWORD || 'fixture1';
// The 5K fixture (Phase 3): a VNC server reporting a 5120x2880 desktop,
// mirroring tests/vnc (solid background + xterm so the output-continues
// check works). Point CRACAMOLE_VNC_5K_PORT at its forwarded port.
const VNC_5K_HOST = process.env.CRACAMOLE_VNC_5K_HOST || '127.0.0.1';
const VNC_5K_PORT = process.env.CRACAMOLE_VNC_5K_PORT || '';
const VNC_5K_PASSWORD = process.env.CRACAMOLE_VNC_PASSWORD || VNC_PASSWORD;
// The 1080p fixture (tests/vnc :3, 1920x1080): the acceptance desktop that
// straddles 1:1 with a typical stage. scripts/vnc_dev.sh forwards it as
// CRACAMOLE_VNC_1080P_PORT.
const VNC_1080P_HOST = process.env.CRACAMOLE_VNC_1080P_HOST || '127.0.0.1';
const VNC_1080P_PORT = process.env.CRACAMOLE_VNC_1080P_PORT || '';
const VNC_1080P_PASSWORD = process.env.CRACAMOLE_VNC_PASSWORD || VNC_PASSWORD;

test.beforeAll(async ({ request }) => ready(request));

test.beforeEach(async ({ page }) => {
  page.on('pageerror', error => {
    throw error;
  });
});

const section = (form, title) => form.locator('summary', { hasText: title });

test('vnc: the editor shows macOS guidance and VNC settings, and saves only VNC parameters', async ({ page }) => {
  const name = `VNC editor ${Date.now()}`;
  await login(page);
  await page.getByRole('button', { name: '新增連線', exact: true }).click();
  const form = page.locator('#connection-form');
  await selectProtocol(form, 'vnc');
  await expect(form.getByLabel('連接埠')).toHaveAttribute('placeholder', '5900');
  await expect(form.getByText('VNC 與 macOS 螢幕共享', { exact: true })).toBeVisible();
  await expect(form.getByText('系統設定', { exact: false })).toBeVisible();
  await expect(section(form, 'VNC 畫面與剪貼簿')).toBeVisible();
  await expect(section(form, '連線控制')).toBeVisible();
  for (const hidden of ['終端機外觀與輸入', 'SSH 連線選項', 'RDP 畫面與效能', 'RDP 工作階段']) {
    await expect(section(form, hidden), hidden).toBeHidden();
  }
  await expect(form.getByLabel('網域（可選）')).toBeHidden();

  await form.getByLabel('連線名稱').fill(name);
  await form.getByLabel('主機名稱或 IP').fill('mac.example.test');
  await form.getByLabel('帳號', { exact: true }).fill('admin');
  await form.getByLabel('密碼', { exact: true }).fill('mac-secret-pw');
  await section(form, 'VNC 畫面與剪貼簿').click();
  await form.getByLabel('色彩深度').selectOption('16');
  await form.getByLabel('剪貼簿文字編碼').selectOption('UTF-8');
  await form.getByRole('button', { name: '儲存連線' }).click();
  await expect(page.locator('#connection-editor')).not.toBeVisible();
  await expect(page.getByRole('button', { name: `連線 ${name}`, exact: true })).toBeVisible();

  const saved = (await (await page.request.get('api/connections')).json()).find(c => c.name === name);
  expect(saved.protocol).toBe('vnc');
  expect(saved.params.password).toBeUndefined();
  expect(saved.configured_secrets).toContain('password');
  expect(saved.params['color-depth']).toBe('16');
  expect(saved.params['clipboard-encoding']).toBe('UTF-8');
  for (const foreign of ['terminal-type', 'func-keys-and-keypad', 'host-key', 'security', 'ignore-cert']) {
    expect(saved.params[foreign], foreign).toBeUndefined();
  }
  await expect(
    page.getByRole('article').filter({ hasText: name }).getByText('admin@mac.example.test:5900'),
  ).toBeVisible();
});

test('vnc: connect to TigerVNC, paint the desktop, keyboard and mouse reach the remote session', async ({ page }) => {
  test.skip(!VNC_PORT, 'needs the TigerVNC fixture (scripts/vnc_dev.sh)');
  const name = `VNC ${Date.now()}`;
  await login(page);
  await addConnection(page, name, 'vnc', VNC_HOST, VNC_PORT, VNC_PASSWORD);
  await page.getByRole('button', { name: `連線 ${name}`, exact: true }).click();
  await expect(page.locator('#terminal-status')).toHaveText('已連線', { timeout: 30000 });
  // The #336699 desktop alone is far more than a few hundred "inked" pixels.
  await expect.poll(() => visibleInk(page), { timeout: 30000 }).toBeGreaterThan(20000);
  const terminal = page.locator('#terminal');
  await terminal.click({ position: { x: 100, y: 80 } });
  // Earlier runs may have filled the shared xterm; start from a blank window.
  await page.keyboard.type('clear');
  await page.keyboard.press('Enter');
  await page.waitForTimeout(1500);
  const before = await visibleInk(page);

  await page.keyboard.type(`echo cracamole-vnc-${Date.now()}`);
  await page.keyboard.press('Enter');
  // Text drawn by the remote xterm arrives as framebuffer updates and adds light pixels.
  await expect.poll(() => visibleInk(page), { timeout: 20000 }).toBeGreaterThan(before + 150);

  await page.getByRole('button', { name: '中斷連線', exact: true }).click();
  await expect(page.locator('#terminal-status')).not.toHaveText('已連線');
});

test('vnc: a wrong password is reported as an authentication failure with a way to fix it', async ({ page }) => {
  test.skip(!VNC_PORT, 'needs the TigerVNC fixture (scripts/vnc_dev.sh)');
  const name = `VNC wrong ${Date.now()}`;
  await login(page);
  await addConnection(page, name, 'vnc', VNC_HOST, VNC_PORT, 'definitely-wrong');
  await page.getByRole('button', { name: `連線 ${name}`, exact: true }).click();
  await expect(page.getByText('驗證失敗', { exact: true })).toBeVisible({ timeout: 30000 });
  await expect(page.getByRole('button', { name: '編輯連線', exact: true })).toBeVisible();
});

// Phase 3 (VNC 直走 WebSocket＋共用縮放) acceptance suite: a VNC desktop
// session runs on exactly one classic WebSocket tunnel — the browser never
// sends `?webrtc=1`, never posts signaling and never creates a media video
// — across the 適合視窗/原始大小 display modes and across small and large
// viewports, with the ACTUAL rendered bounds measured (not inferred): the
// vendor bounds rectangle and the rendered canvas rectangle must equal an
// independently computed fit — proportional, centered, letterboxed, fit
// genuinely enlarging and shrinking across 1:1, 原始大小 exactly 1:1 and
// centered (clipped by the mount when oversized; the bounds never squash).
// The corner-pointer leg here pins that a corner click leaves the rendered
// geometry, the session and the tunnel intact; the exact outgoing desktop
// coordinates are verified by the chromium CDP test below and by the
// mocked-createSession suite (tests/e2e/session-fit.test.js) that runs
// everywhere.
//
// The display element has no accessible role, so the canvas/bounds box
// lookups below use the same class-based locators the pre-existing display
// checks use (.display-host); every user-facing assertion stays
// role/label/text.

// An independent re-derivation of the fit math for the geometry assertions
// — deliberately NOT an import of display-fit.js: the spec must pin the
// contract (fit the mount, centered, letterboxed; 原始大小 = 1:1), not
// echo the implementation's own arithmetic.
function fittedRect(desktopWidth, desktopHeight, mountBox, mode) {
  const contain = Math.min(
    mountBox.width / desktopWidth,
    mountBox.height / desktopHeight,
  );
  const scale = mode === 'actual' ? 1 : contain;
  const width = desktopWidth * scale;
  const height = desktopHeight * scale;
  return {
    scale,
    width,
    height,
    left: mountBox.x + (mountBox.width - width) / 2,
    top: mountBox.y + (mountBox.height - height) / 2,
  };
}

// Wait for the ACTUAL rendered bounds: poll until both the vendor bounds
// rectangle (the flex item — a flex-shrink squash would narrow it while
// the transformed canvas still renders full-size) and the rendered canvas
// rectangle equal the independently computed fit within a small tolerance
// (fractional offsets, rasterization rounding).
async function expectRenderedFit(page, fixture, mode, tolerance = 2) {
  const canvas = page.locator('.display-host canvas').first();
  const bounds = page.locator('.display-host > div').first();
  const mount = page.locator('#terminal');
  await expect
    .poll(async () => {
      const canvasBox = await canvas.boundingBox();
      const boundsBox = await bounds.boundingBox();
      const mountBox = await mount.boundingBox();
      if (!canvasBox || !boundsBox || !mountBox) return 'waiting for boxes';
      const expected = fittedRect(
        fixture.desktopWidth,
        fixture.desktopHeight,
        mountBox,
        mode,
      );
      const close = (actual, want) => Math.abs(actual - want) <= tolerance;
      const ok =
        close(canvasBox.width, expected.width) &&
        close(canvasBox.height, expected.height) &&
        close(canvasBox.x, expected.left) &&
        close(canvasBox.y, expected.top) &&
        close(boundsBox.width, expected.width) &&
        close(boundsBox.height, expected.height) &&
        close(boundsBox.x, expected.left) &&
        close(boundsBox.y, expected.top);
      return ok
        ? 'ok'
        : `canvas ${JSON.stringify(canvasBox)} bounds ${JSON.stringify(boundsBox)} want ${JSON.stringify(expected)}`;
    }, { timeout: 15000 })
    .toBe('ok');
}

// Viewports that genuinely straddle 1:1 for the 800x600 and 1080p fixtures:
// at 2560x1440 the stage (library drawer closed) is wider than both
// desktops, so 適合視窗 enlarges; at 900x600 it shrinks. A 5K desktop never
// enlarges at any realistic viewport — its 1:1 crossing is on the 原始大小
// side (oversized, clipped, centered).
const LARGE_VIEWPORT = { width: 2560, height: 1440 };
const SMALL_VIEWPORT = { width: 900, height: 600 };

async function runDesktopTunnelAcceptance(page, fixture) {
  // Count every /tunnel WebSocket the page opens: a fallback reopen would
  // show up as a second one.
  const tunnels = [];
  page.on('websocket', ws => {
    if (ws.url().includes('/tunnel')) tunnels.push(ws);
  });
  // Count every signaling request: the VNC path must never post one.
  let signals = 0;
  page.on('request', request => {
    if (request.method() === 'POST' &&
        new URL(request.url()).pathname.endsWith('/webrtc')) signals++;
  });

  const name = `${fixture.label} ${Date.now()}`;
  await login(page);
  await addConnection(page, name, 'vnc', fixture.host, fixture.port, fixture.password);
  await page.getByRole('button', { name: `連線 ${name}`, exact: true }).click();
  await expect(page.locator('#terminal-status')).toHaveText('已連線', { timeout: 30000 });
  // The canvas is the only visual: no media video is ever created.
  await expect(page.locator('.display-host')).toBeVisible();
  await expect(page.locator('video.terminal-video')).toHaveCount(0);
  await expect.poll(() => visibleInk(page), { timeout: 30000 }).toBeGreaterThan(1000);
  // Exactly one tunnel, without the webrtc parameter; no signaling ever.
  expect(tunnels.length, `${fixture.label}: one tunnel`).toBe(1);
  expect(tunnels[0].url(), `${fixture.label}: no webrtc query`).not.toContain('webrtc');
  // Sit a few seconds: a stale media attempt would signal (or reopen) here.
  await page.waitForTimeout(3000);
  expect(tunnels.length, `${fixture.label}: still one tunnel`).toBe(1);
  expect(signals, `${fixture.label}: no signaling`).toBe(0);

  // Measured geometry at the large viewport: wait for the ACTUAL rendered
  // bounds and assert the fit genuinely scales (enlarges for 800x600 and
  // 1080p, shrinks less for 5K) — proportional, centered, letterboxed.
  await page.setViewportSize(LARGE_VIEWPORT);
  await expectRenderedFit(page, fixture, 'fit');

  // 適合視窗 ↔ 原始大小 toggle: re-fits the local display only — the canvas
  // stays the visual and the tunnel count does not change. 原始大小 renders
  // exactly 1:1, centered; for the 5K desktop the bounds are wider than the
  // mount, which also pins the flex-shrink regression guard: the bounds keep
  // the full desktop width (never squashed to the container) and center with
  // negative offsets instead of pinning to the top-left.
  const toggle = page.getByRole('button', { name: '適合視窗', exact: true });
  await expect(toggle).toBeVisible();
  await expect(toggle).toHaveAttribute('aria-pressed', 'true');
  await toggle.click();
  await expect(toggle).toHaveAttribute('aria-pressed', 'false');
  await expectRenderedFit(page, fixture, 'actual');
  expect(tunnels.length, `${fixture.label}: the mode toggle never reopens`).toBe(1);
  await toggle.click();
  await expect(toggle).toHaveAttribute('aria-pressed', 'true');
  await expectRenderedFit(page, fixture, 'fit');

  // Small viewport: the fit shrinks further and the rendered bounds track
  // the new mount exactly. (VNC never receives a resize instruction —
  // guac.js skips sendSize for VNC; the outgoing-instruction assertion lives
  // in the chromium CDP test below.)
  await page.setViewportSize(SMALL_VIEWPORT);
  await expectRenderedFit(page, fixture, 'fit');
  await expect(page.locator('#terminal-status')).toHaveText('已連線');
  await expect(page.locator('.display-host')).toBeVisible();
  await expect.poll(() => visibleInk(page), { timeout: 15000 }).toBeGreaterThan(1000);
  expect(tunnels.length, `${fixture.label}: resize keeps one tunnel`).toBe(1);
  expect(signals, `${fixture.label}: resize triggers no signaling`).toBe(0);

  // Corner pointer: click 2px inside the rendered canvas's bottom-right
  // corner. The exact outgoing desktop coordinates are verified by the CDP
  // test (chromium) and the mocked-createSession suite; this leg pins that
  // the corner click leaves the rendered geometry, the session and the
  // tunnel intact.
  const canvas = page.locator('.display-host canvas').first();
  const box = await canvas.boundingBox();
  const terminalBox = await page.locator('#terminal').boundingBox();
  expect(box, `${fixture.label}: the desktop canvas has a box`).not.toBeNull();
  await page.locator('#terminal').click({
    position: {
      x: box.x - terminalBox.x + box.width - 3,
      y: box.y - terminalBox.y + box.height - 3,
    },
  });
  await page.waitForTimeout(500);
  await expect(page.locator('#terminal-status')).toHaveText('已連線');
  await expectRenderedFit(page, fixture, 'fit');
  expect(tunnels.length, `${fixture.label}: corner click keeps one tunnel`).toBe(1);
  expect(signals, `${fixture.label}: corner click triggers no signaling`).toBe(0);

  await page.getByRole('button', { name: '中斷連線', exact: true }).click();
  await expect(page.locator('#terminal-status')).not.toHaveText('已連線');
}

test('vnc: an 800x600 desktop runs on one classic tunnel, measured fit across 1:1, resize and corner click', async ({ page }) => {
  test.skip(!VNC_PORT, 'needs the TigerVNC fixture (scripts/vnc_dev.sh)');
  await runDesktopTunnelAcceptance(page, {
    host: VNC_HOST, port: VNC_PORT, password: VNC_PASSWORD,
    label: 'VNC 800x600', desktopWidth: 800, desktopHeight: 600,
  });
});

test('vnc: a 1080p desktop runs on one classic tunnel, measured fit straddling 1:1', async ({ page }) => {
  test.skip(!VNC_1080P_PORT, 'needs the 1080p VNC fixture (tests/vnc :3 via scripts/vnc_dev.sh)');
  await runDesktopTunnelAcceptance(page, {
    host: VNC_1080P_HOST, port: VNC_1080P_PORT, password: VNC_1080P_PASSWORD,
    label: 'VNC 1080p', desktopWidth: 1920, desktopHeight: 1080,
  });
});

test('vnc 5K: a 5120x2880 desktop runs on one classic tunnel, measured fit below 1:1 and clipped 原始大小', async ({ page }) => {
  test.skip(!VNC_5K_PORT, 'needs the 5K VNC fixture (CRACAMOLE_VNC_5K_PORT)');
  await runDesktopTunnelAcceptance(page, {
    host: VNC_5K_HOST, port: VNC_5K_PORT, password: VNC_5K_PASSWORD,
    label: 'VNC 5K', desktopWidth: 5120, desktopHeight: 2880,
  });
});

// The browser-level half of the protocol gate: a stale client that still
// opens the VNC tunnel with ?webrtc=1 gets the classic display path — image
// frames keep arriving on the tunnel and no error instruction ever shows up
// (the server gate in tunnel.rs strips the parameter before the daemon
// handshake). The Rust twin of this check is
// web_tunnel_vnc_webrtc_opt_in_is_gated_to_classic.
test('vnc: a stale ?webrtc=1 tunnel upgrade stays classic', async ({ page }) => {
  test.skip(!VNC_PORT, 'needs the TigerVNC fixture (scripts/vnc_dev.sh)');
  const name = `VNC stale ${Date.now()}`;
  await login(page);
  await addConnection(page, name, 'vnc', VNC_HOST, VNC_PORT, VNC_PASSWORD);
  const connections = await (await page.request.get('api/connections')).json();
  const saved = connections.find(c => c.name === name);
  expect(saved, 'the connection was saved').toBeTruthy();
  // Open the raw tunnel the way a stale client would: ?webrtc=1 (plus the
  // binary frame channel so image bands arrive as WebSocket binary
  // messages) with the guacamole subprotocol.
  const result = await page.evaluate(async id => {
    const scheme = location.protocol === 'https:' ? 'wss:' : 'ws:';
    const url = `${scheme}//${location.host}/api/connections/${encodeURIComponent(id)}` +
      '/tunnel?webrtc=1&binary=1&width=320&height=160';
    return new Promise(resolve => {
      const socket = new WebSocket(url, ['guacamole']);
      socket.binaryType = 'arraybuffer';
      let frames = 0;
      let error = null;
      const done = outcome => {
        try { socket.close(); } catch { /* already closing */ }
        resolve(outcome);
      };
      socket.onmessage = event => {
        if (typeof event.data === 'string') {
          if (event.data.includes('error~')) error = event.data.slice(0, 200);
        } else {
          frames++;
          if (frames >= 2) done({ frames, error });
        }
      };
      socket.onerror = () => done({ frames, error: 'socket error' });
      setTimeout(() => done({ frames, error }), 8000);
    });
  }, saved.id);
  expect(result.error, `a stale opt-in must stay classic: ${result.error}`).toBeNull();
  expect(result.frames, 'classic image frames must arrive on the gated tunnel').toBeGreaterThan(0);
});

// Outgoing-instruction verification (chromium only — the CDP Network domain
// exposes WebSocket frame payloads the Playwright WebSocket event does not).
// The corner click must go out as a mouse instruction whose coordinates match
// the fitted desktop geometry — the conversion verified against the same
// coordinates the RFB side receives — and a VNC session must never put a
// size instruction on the tunnel: not at the handshake (the size rides in
// the tunnel URL query, not as an instruction) and not on any resize.
test('vnc: corner pointer coordinates go out fitted and resize sends no size instruction', async ({ page, context }) => {
  test.skip(!VNC_PORT, 'needs the TigerVNC fixture (scripts/vnc_dev.sh)');
  test.skip(
    test.info().project.name !== 'chromium',
    'outgoing WebSocket frame observation needs the chromium CDP Network domain',
  );
  const fixture = { desktopWidth: 800, desktopHeight: 600 };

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

  const name = `VNC cdp ${Date.now()}`;
  await login(page);
  await addConnection(page, name, 'vnc', VNC_HOST, VNC_PORT, VNC_PASSWORD);
  await page.getByRole('button', { name: `連線 ${name}`, exact: true }).click();
  await expect(page.locator('#terminal-status')).toHaveText('已連線', { timeout: 30000 });
  // Wait for the fit to settle at the default stage before clicking.
  await expectRenderedFit(page, fixture, 'fit');

  // Click 2px inside the rendered canvas's bottom-right corner and return
  // the outgoing mouse instruction's desktop coordinates. The mark index
  // isolates this click's instructions without dropping the session-wide
  // history the size assertion needs.
  const clickCornerAndRead = async () => {
    const canvas = page.locator('.display-host canvas').first();
    const box = await canvas.boundingBox();
    const scale = box.width / fixture.desktopWidth;
    const mark = sentInstructions.length;
    await page.mouse.click(box.x + box.width - 2, box.y + box.height - 2);
    await page.waitForTimeout(500);
    const mouse = sentInstructions.slice(mark).filter(text => /mouse~/.test(text)).pop();
    expect(mouse, 'the click produced a mouse instruction').toBeTruthy();
    const match = mouse.match(/mouse~(-?[\d.]+),(-?[\d.]+),(\d+)/);
    expect(match, `mouse instruction: ${mouse}`).not.toBeNull();
    return {
      x: Number(match[1]),
      y: Number(match[2]),
      // Tolerance: the vendor floors, the integer offsetLeft/offsetTop chain
      // adds up to ~2 local px, and local px convert to 1/scale desktop px.
      tolerance: 4 / scale + 4,
      expectedX: fixture.desktopWidth - 2 / scale,
      expectedY: fixture.desktopHeight - 2 / scale,
    };
  };

  const first = await clickCornerAndRead();
  expect(Math.abs(first.x - first.expectedX)).toBeLessThanOrEqual(first.tolerance);
  expect(Math.abs(first.y - first.expectedY)).toBeLessThanOrEqual(first.tolerance);

  // Resize: a VNC session never sends a size instruction — the handshake
  // size rides in the tunnel URL query, so a VNC tunnel has zero size
  // frames across the whole session, the resize leg included. And still
  // exactly one tunnel (no reconnect).
  await page.setViewportSize({ width: 900, height: 600 });
  await page.waitForTimeout(800);
  expect(
    sentInstructions.filter(text => /size~/.test(text)),
    'no size instruction at handshake or on resize',
  ).toHaveLength(0);
  expect(tunnelSockets.size, 'still one tunnel').toBe(1);

  // The re-fit works: a corner click after the resize goes out with the new
  // fitted geometry (the same conversion, the new scale).
  await expectRenderedFit(page, fixture, 'fit');
  const second = await clickCornerAndRead();
  expect(Math.abs(second.x - second.expectedX)).toBeLessThanOrEqual(second.tolerance);
  expect(Math.abs(second.y - second.expectedY)).toBeLessThanOrEqual(second.tolerance);

  await page.getByRole('button', { name: '中斷連線', exact: true }).click();
});
