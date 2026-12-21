// The WebRTC media-path gate (Phase 3: the server-side switch).
//
// The operator's `CRACAMOLE_WEBRTC` environment variable arrives at the
// browser with the session check: GET /api/session answers
// {"authenticated": true, "webrtc": <bool>}. main.js stores the flag once
// per workspace entry; stage.js resolves it per session before handing the
// result to createSession (guac.js), which combines it with the protocol
// check for `mediaPath`.
//
// Pure and exported for the node unit tests in tests/e2e/webrtc.test.js.

/**
 * Resolve whether one session may attempt the H.264 WebRTC media path.
 *
 * The server flag is a hard gate: when it is off the browser never attempts
 * WebRTC and goes straight to the classic JPEG/PNG display path — not
 * "try and fall back on failure". An explicit per-session request can only
 * narrow it: `undefined` (no opinion) defers to the server flag, `false`
 * (the fallback reopen after a failed negotiation) stays off, and an
 * explicit `true` still cannot override a disabled server. An unknown flag
 * (never loaded) also means off: the classic path always works.
 *
 * @param {boolean|undefined} requested  the caller's per-session preference
 * @param {boolean|undefined} serverEnabled  the flag from /api/session
 * @returns {boolean} whether this session may attempt WebRTC
 */
export function resolveWebrtcEnabled(requested, serverEnabled) {
  return (requested ?? true) && serverEnabled === true;
}