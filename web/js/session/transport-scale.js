// VNC transport quality (resolution cap on received frames), Phase 5.
//
// Transport quality is the resolution of the frames the browser receives. It
// is orthogonal to the CSS display mode (適合視窗 / 原始大小, display-fit.js),
// which only scales the received canvas on screen: 原始大小 shows the received
// frame pixels 1:1, 適合視窗 fits them to the window. The native framebuffer
// stays the RFB source of truth server-side; this module only decides what the
// browser asks for and formats the wire control.
//
// Pure functions only (no DOM, no tunnel): exported for the node unit tests in
// tests/e2e/transport-scale.test.js. The server (proto-vnc scale.rs) is the
// hard enforcement point — it clamps every mode to the 2560×1440 ceiling
// (orientation-matched) and never enlarges the source — so a large or high-DPR
// mount simply receives the cap, and a Web VNC session never receives a 4K or
// native 5K frame.
//
// Wire control: a `vscale <mode> [width height]` instruction on the session
// tunnel, gated on the `vscale=1` handshake capability (tunnel.rs). `auto`
// carries the client-computed target bounding box; the fixed modes carry no
// target (the server applies its own cap).

/** The selectable transport quality modes, in UI order. */
export const TRANSPORT_MODES = [
  { token: 'auto', label: '自動' },
  { token: '1440p', label: '1440p' },
  { token: '1080p', label: '1080p' },
];

/** The browser default: fit the display area, hard-capped server-side. */
export const DEFAULT_TRANSPORT_MODE = 'auto';

/**
 * The hard ceiling the server enforces for `auto` (the 2560×1440 class — the
 * user's "最高 2K" cap). Documented here so the UI can explain the cap;
 * enforcement lives in proto-vnc where the desktop orientation is known, so
 * the client never duplicates the orientation-matched clamp. A Web VNC session
 * never receives a 4K or native 5K frame, however large the mount or the
 * device pixel ratio.
 */
export const AUTO_CEILING = { width: 2560, height: 1440 };

/** True when `token` is a known transport quality mode. */
export function isTransportMode(token) {
  return TRANSPORT_MODES.some(mode => mode.token === token);
}

/**
 * The `auto` transport target: the mount's device-pixel size (display area ×
 * device pixel ratio) — the resolution at which the desktop would be shown 1:1
 * on this screen. Rounded to whole pixels and at least 1×1. The server clamps
 * this to the ceiling, so a value above it is harmless (it simply receives the
 * cap); a non-finite or non-positive DPR falls back to 1.
 *
 * @param {number} mountWidth  mount width in CSS pixels
 * @param {number} mountHeight  mount height in CSS pixels
 * @param {number} devicePixelRatio  window.devicePixelRatio
 * @returns {{width:number, height:number}}
 */
export function computeAutoTarget(mountWidth, mountHeight, devicePixelRatio) {
  const dpr =
    Number.isFinite(devicePixelRatio) && devicePixelRatio > 0 ? devicePixelRatio : 1;
  const width = Math.max(1, Math.round((Number.isFinite(mountWidth) ? mountWidth : 0) * dpr));
  const height = Math.max(1, Math.round((Number.isFinite(mountHeight) ? mountHeight : 0) * dpr));
  return { width, height };
}

/**
 * The wire instruction for a transport-quality change: the opcode and args for
 * `tunnel.sendMessage`. `auto` carries the target bounding box; the fixed modes
 * carry no target. Returns null for an unknown mode or an `auto` without a real
 * target, so the caller keeps the previous quality instead of sending a
 * degenerate request the server would reject.
 *
 * @param {string} mode  a TRANSPORT_MODES token
 * @param {?{width:number, height:number}} target  the auto target (auto only)
 * @returns {?string[]}  e.g. ['vscale', 'auto', '1920', '1080'] or ['vscale', '1440p']
 */
export function scaleInstruction(mode, target) {
  if (!isTransportMode(mode)) return null;
  if (mode === 'auto') {
    const width = target && Number.isFinite(target.width) ? Math.round(target.width) : 0;
    const height = target && Number.isFinite(target.height) ? Math.round(target.height) : 0;
    if (width < 1 || height < 1) return null;
    return ['vscale', 'auto', String(width), String(height)];
  }
  return ['vscale', mode];
}

/**
 * The wire instruction confirming the geometry the browser is currently
 * displaying: `vsgeom <width> <height>`. The server maps pointer coordinates
 * with the geometry the client *confirms it shows*, so a pointer during a
 * transport-scale geometry crossing lands on the frame actually on screen
 * (the old frame) until the client confirms the new one — closing the race
 * where the server would otherwise map with a geometry the client has not
 * drawn yet. Returns null for a non-positive or non-finite size, so the caller
 * never sends a degenerate confirmation.
 *
 * @param {number} width  the received frame width in pixels (display.getWidth)
 * @param {number} height  the received frame height in pixels (display.getHeight)
 * @returns {?string[]}  e.g. ['vsgeom', '2560', '1440']
 */
export function geometryInstruction(width, height) {
  const w = Number.isFinite(width) ? Math.round(width) : 0;
  const h = Number.isFinite(height) ? Math.round(height) : 0;
  if (w < 1 || h < 1) return null;
  return ['vsgeom', String(w), String(h)];
}

/**
 * The data-saving mode's rate ceiling, in bytes per second: decimal 3 Mbps.
 * Documented here so the UI can explain the cap; enforcement lives in
 * proto-vnc (bandwidth.rs), which counts the raw encoded image payload it
 * streams toward the browser and refills a bounded-burst token bucket at
 * exactly this rate.
 */
export const BANDWIDTH_CAP_BPS = 375000;

/**
 * The wire instruction for the data-saving (3 Mbps) mode: `bwcap on` or
 * `bwcap off` on the session tunnel, gated on the `bwcap=1` handshake
 * capability (tunnel.rs) like `vscale`. Resolution (the transport-quality
 * select) is an independent axis: this mode never changes the received
 * frame's resolution. Returns the instruction elements for
 * `tunnel.sendMessage`.
 *
 * @param {boolean} enabled  true to cap the stream at 3 Mbps, false to remove the cap
 * @returns {string[]}  ['bwcap', 'on'] or ['bwcap', 'off']
 */
export function bandwidthInstruction(enabled) {
  return ['bwcap', enabled ? 'on' : 'off'];
}
