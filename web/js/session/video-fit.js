// Video fitting and pointer mapping for the WebRTC media path (Phase 3
// D-15, extended from RDP to VNC).
//
// The H.264 stream has a fixed resolution: RDP resizes the remote desktop
// server-side to match the window, but VNC keeps the server's framebuffer
// size, so a large fixed desktop (e.g. 2560x1440) must be fitted into a
// smaller window — letterboxed and centered, never enlarged past 1:1, the
// same policy as the classic canvas display. The <video> element's box is
// laid out as exactly the fitted rectangle, so pointer coordinates inside
// the element map onto remote desktop coordinates by a single division by
// the fit scale.
//
// Pure functions only (no DOM): exported for the node unit tests in
// tests/e2e/webrtc.test.js.

/**
 * Fit a `streamWidth`x`streamHeight` stream into a `mountWidth`x`mountHeight`
 * mount: the largest rectangle with the stream's aspect ratio that fits the
 * mount and stays at or below 1:1, centered (letterboxed on the other axis).
 * Returns null when any input is not a positive finite number, so the caller
 * keeps its previous layout instead of collapsing the element.
 *
 * @param {number} streamWidth
 * @param {number} streamHeight
 * @param {number} mountWidth
 * @param {number} mountHeight
 * @returns {?{width:number, height:number, offsetX:number, offsetY:number, scale:number}}
 */
export function fitVideo(streamWidth, streamHeight, mountWidth, mountHeight) {
  const positive = value =>
    typeof value === 'number' && Number.isFinite(value) && value > 0;
  if (!positive(streamWidth) || !positive(streamHeight) ||
      !positive(mountWidth) || !positive(mountHeight))
    return null;
  const scale = Math.min(1, mountWidth / streamWidth, mountHeight / streamHeight);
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
 * Map a pointer position inside the fitted <video> element to remote desktop
 * coordinates (stream pixels). The element's box is exactly the fitted
 * rectangle, so the fit scale is the only conversion factor; a missing or
 * degenerate geometry passes the coordinates through unchanged.
 *
 * @param {number} x  element-local X, in CSS pixels
 * @param {number} y  element-local Y, in CSS pixels
 * @param {?{scale:number}} geometry  fitVideo result, or null
 * @returns {{x:number, y:number}}  remote desktop coordinates
 */
export function remotePoint(x, y, geometry) {
  if (!geometry || !(geometry.scale > 0))
    return { x, y };
  return { x: x / geometry.scale, y: y / geometry.scale };
}