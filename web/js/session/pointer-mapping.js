// Single-conversion pointer mapping for the session display — shared by the
// classic canvas and the RDP WebRTC video (fix for the VNC/RDP shared click
// offset after a window resize).
//
// The vendor's Guacamole.Mouse tracks buttons in one mutable currentState,
// and press/release — including the wheel's up/down button clicks —
// re-dispatch that same state without fresh coordinates. The old session
// code converted the state and wrote the result back into it, which
// corrupted every later event: a click after a move divided the fit scale a
// second time, and a click after a window resize without a move reused the
// stale scaled position.
//
// This module breaks that coupling without touching the read-only vendor:
//
// - Every dispatch that a DOM pointer event (move/down/up/wheel) drove is
//   converted exactly once, at event time, from that event's clientX/Y
//   against the element's current rendered bounds (getBoundingClientRect)
//   and the stream's pixel size (display-fit.js clientPoint) — the same
//   conversion for the canvas and the video.
// - The state that goes out is always a copy of the vendor state carrying
//   the current button/wheel masks; the vendor's currentState itself is
//   never modified.
// - Synthetic dispatches (Touchpad, programmatic press/release/click/move)
//   and a degenerate rect keep a sound fallback: the scale-based
//   remotePoint mapping of the vendor state coordinates. No event is lost.
//
// The legacy handler is the only sender: it fires exactly when the vendor
// dispatches, so the vendor's own semantics survive untouched — touch-
// emulation suppression (ignore_mouse), same-position move dedupe and the
// scroll threshold all still gate what is sent.
//
// DOM-only and global-free: the caller injects the element, the stream
// size, the fallback geometry, the focus and send hooks. The node
// regression tests (tests/e2e/pointer-mapping.test.js) drive the real
// vendor Mouse through a fake element.

import { clientPoint, remotePoint } from './display-fit.js';

const DOM_TYPES = ['mousemove', 'mousedown', 'mouseup'];

/**
 * Wire a vendor Guacamole.Mouse on `element` so every dispatched mouse
 * event is sent exactly once, converted exactly once, and never mutates
 * the vendor state.
 *
 * Call this before constructing the vendor Mouse: the stamp listeners must
 * precede the vendor's own DOM listeners in the element's listener order
 * (they record the DOM event that drives each dispatch, so the send path
 * can tell a DOM-driven dispatch from a synthetic one). Then call the
 * returned bind() with the Mouse instance.
 *
 * @param {{
 *   element: {
 *     addEventListener: (type: string, listener: (event: any) => void, capture?: boolean) => void,
 *     getBoundingClientRect: () => { left: number, top: number, width: number, height: number },
 *   },
 *   streamSize: () => { width: number, height: number },
 *   fallbackGeometry: () => ?{ scale: number },
 *   focusInput: () => void,
 *   sendMouseState: (state: object, sync: boolean) => void,
 * }} deps
 * @returns {{ bind: (mouse: {
 *   currentState: object,
 *   onmousemove: unknown,
 *   onmousedown: unknown,
 *   onmouseup: unknown,
 * }) => void }}
 */
export function createPointerForwarder(deps) {
  const { element, streamSize, fallbackGeometry, focusInput, sendMouseState } = deps;

  // The DOM event currently being stamped, if any: recorded by the
  // pre-vendor listeners. Validity is the event's own dispatch state, not
  // a timer — once a dispatch ends the browser nulls event.currentTarget
  // and event.eventPhase returns to NONE, so a microtask or task boundary
  // between the stamp and the vendor's listener (the JS stack empties
  // between listener callbacks of a user-triggered event) can never clear
  // the coordinates early, and a finished event can never leak its
  // coordinates into a later synthetic dispatch.
  let domPointer = null;
  const stamp = type => event => {
    domPointer = { type, event, clientX: event.clientX, clientY: event.clientY };
  };
  // Capture phase on the element: runs before the vendor Mouse's own DOM
  // listeners — and before any legacy dispatch they trigger synchronously.
  for (const type of [...DOM_TYPES, 'wheel'])
    element.addEventListener(type, stamp(type), true);

  // The single conversion point: event coordinates against the element's
  // current rendered bounds and the stream's pixel size.
  const convert = (clientX, clientY) => {
    const { width, height } = streamSize();
    return clientPoint(clientX, clientY, element.getBoundingClientRect(), width, height);
  };
  // The fallback conversion: vendor state coordinates (element-local) with
  // the current fit scale — for synthetic dispatches and degenerate bounds,
  // never for a DOM event with usable bounds.
  const fallback = state => remotePoint(state.x, state.y, fallbackGeometry());
  // The only send path: a copy of the vendor state with the freshly
  // converted coordinates. Every button/wheel mask rides along; the vendor
  // state itself is left untouched.
  const send = (state, point) => {
    focusInput();
    sendMouseState({ ...state, x: point.x, y: point.y }, false);
  };

  return {
    bind(mouse) {
      // The stamp is still the dispatch in flight: the recorded event is
      // being dispatched on this element right now — currentTarget is the
      // element and eventPhase is not NONE (both clear when the dispatch
      // ends). No timing assumption: this holds however many microtask or
      // task boundaries the browser runs between the stamp and the
      // vendor's listener.
      const sameDispatch = () => {
        if (!domPointer) return false;
        const { event, type } = domPointer;
        return (
          event.type === type &&
          event.eventPhase !== 0 && // Event.NONE
          event.currentTarget === element
        );
      };
      // One sender for every dispatch the vendor makes. `domPointer` says
      // which DOM event drove it: a matching move/down/up, or the wheel
      // whose scroll threshold turned into these up/down clicks — both
      // convert from that event's clientX/Y. Anything else (synthetic
      // Touchpad/programmatic dispatch, a mouseout button reset, a stamp
      // whose dispatch has ended) converts from the state coordinates.
      const legacy = type => state => {
        const domDriven =
          sameDispatch() && (domPointer.type === type || domPointer.type === 'wheel');
        send(
          state,
          domDriven
            ? (convert(domPointer.clientX, domPointer.clientY) ?? fallback(state))
            : fallback(state),
        );
      };
      mouse.onmousemove = legacy('mousemove');
      mouse.onmousedown = legacy('mousedown');
      mouse.onmouseup = legacy('mouseup');
    },
  };
}
