// Shared proportional fitting and pointer mapping for the remote desktop
// display (Phase 3 D-15, revised: one fit policy for the classic canvas and
// the WebRTC video).
//
// Two visual layers can render one session: the Guacamole canvas (classic
// image path) and the <video> element (H.264 media path, RDP only). Both
// must lay the remote desktop out inside the mount the same way — the same
// scale, the same letterbox — and map pointer coordinates back onto remote
// desktop pixels with the same conversion, so the cursor lands where the
// user points regardless of which layer is the visual. This module is the
// single source of that geometry. Pure functions only (no DOM): exported
// for the node unit tests in tests/e2e/webrtc.test.js.
//
// Modes (the session's display mode):
// - 'fit'    適合視窗 (desktop default): the largest rectangle with the
//            stream's aspect ratio that fits the mount — may enlarge or
//            shrink — centered, letterboxed on the other axis.
// - 'actual' 原始大小: exactly 1:1, centered; a stream larger than the
//            mount overflows and is clipped by it.
// - 'shrink' 只縮不放大 (terminals): the largest rectangle at or below
//            1:1. Terminals resize the remote PTY to the window instead,
//            so this is only a transient safeguard there.

/**
 * Fit a `streamWidth`x`streamHeight` remote desktop into a
 * `mountWidth`x`mountHeight` mount under `mode`, centered (letterboxed on
 * the other axis). Returns null when any input is not a positive finite
 * number or `mode` is unknown, so the caller keeps its previous layout
 * instead of collapsing the element.
 *
 * @param {number} streamWidth
 * @param {number} streamHeight
 * @param {number} mountWidth
 * @param {number} mountHeight
 * @param {'fit'|'actual'|'shrink'} mode
 * @returns {?{width:number, height:number, offsetX:number, offsetY:number, scale:number}}
 */
export function fitGeometry(streamWidth, streamHeight, mountWidth, mountHeight, mode) {
  const positive = value =>
    typeof value === 'number' && Number.isFinite(value) && value > 0;
  if (!positive(streamWidth) || !positive(streamHeight) ||
      !positive(mountWidth) || !positive(mountHeight))
    return null;
  let scale;
  if (mode === 'actual') {
    // 原始大小：exactly 1:1 regardless of the mount.
    scale = 1;
  } else {
    const contain = Math.min(mountWidth / streamWidth, mountHeight / streamHeight);
    if (mode === 'fit') scale = contain; // 適合視窗：enlarge or shrink.
    else if (mode === 'shrink') scale = Math.min(1, contain); // never enlarge.
    else return null; // unknown mode: keep the previous layout.
  }
  const width = streamWidth * scale;
  const height = streamHeight * scale;
  return {
    width,
    height,
    offsetX: (mountWidth - width) / 2,
    offsetY: (mountHeight - height) / 2,
    scale,
  };
}

/**
 * Map a pointer position inside the fitted element (the canvas bounds or
 * the <video> box, which is exactly the fitted rectangle) to remote
 * desktop coordinates. The fit scale is the only conversion factor; a
 * missing or degenerate geometry passes the coordinates through unchanged
 * (1:1), which is the only sound default before the first layout.
 *
 * @param {number} x  element-local X, in CSS pixels
 * @param {number} y  element-local Y, in CSS pixels
 * @param {?{scale:number}} geometry  fitGeometry result, or null
 * @returns {{x:number, y:number}}  remote desktop coordinates
 */
export function remotePoint(x, y, geometry) {
  if (!geometry || !(geometry.scale > 0))
    return { x, y };
  return { x: x / geometry.scale, y: y / geometry.scale };
}

/**
 * Map a pointer's viewport coordinates (clientX/clientY) to remote desktop
 * pixels through the element's rendered bounds at event time and the
 * stream's pixel size. This is the single conversion for DOM pointer events
 * (move/down/up/wheel): the bounds come from getBoundingClientRect when the
 * event fires — the actual rendered layout, CSS scaling included — so a
 * click after a window resize converts with what is on screen, never with
 * a cached geometry or a position a previous event already scaled.
 *
 * @param {number} clientX  viewport-relative X, in CSS pixels
 * @param {number} clientY  viewport-relative Y, in CSS pixels
 * @param {?{left:number, top:number, width:number, height:number}} rect
 *     the element's rendered bounds at event time
 * @param {number} streamWidth  remote desktop width, in pixels
 * @param {number} streamHeight  remote desktop height, in pixels
 * @returns {?{x:number, y:number}}  remote coordinates (floored), or null
 *   when the bounds or the stream size are degenerate — the caller then
 *   falls back to the scale-based remotePoint mapping instead of losing
 *   the event
 */
export function clientPoint(clientX, clientY, rect, streamWidth, streamHeight) {
  const positive = value =>
    typeof value === 'number' && Number.isFinite(value) && value > 0;
  if (!rect || !positive(rect.width) || !positive(rect.height) ||
      !Number.isFinite(rect.left) || !Number.isFinite(rect.top) ||
      !positive(streamWidth) || !positive(streamHeight))
    return null;
  return {
    x: Math.floor((clientX - rect.left) * streamWidth / rect.width),
    y: Math.floor((clientY - rect.top) * streamHeight / rect.height),
  };
}
