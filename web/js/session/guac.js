// Session adapter: assembles the Guacamole client and exposes a Session. The
// rest of the app never sees Guacamole values. The binary-frame tunnel lives in
// tunnel.js and the H.264 WebRTC media path (Phase 3 Stage 0e) in webrtc.js.
import { MODIFIER_KEYSYMS } from './keys.js';
import { classify } from './reasons.js';
import { encodeClipboard, receiveClipboard, sendClipboard } from './text.js';
import { createBinaryTunnel } from './tunnel.js';
import { fitGeometry } from './display-fit.js';
import { createPointerForwarder } from './pointer-mapping.js';
import {
  BANDWIDTH_CAP_BPS,
  DEFAULT_TRANSPORT_MODE,
  bandwidthInstruction,
  computeAutoTarget,
  geometryInstruction,
  isTransportMode,
  scaleInstruction,
} from './transport-scale.js';
import { startWebRTC } from './webrtc.js';

const keyboards = new WeakMap(); // Guacamole.Keyboard cannot be detached, so one per mount element
let libraryLoading = null;

// Share an in-flight load, but let a failed request be retried on the next connection.
export function loadGuacamole() {
  if (globalThis.Guacamole?.Client) return Promise.resolve();
  if (libraryLoading) return libraryLoading;
  libraryLoading = new Promise((resolve, reject) => {
    const script = document.createElement('script');
    script.src = new URL('../../vendor/guacamole.js', import.meta.url).href;
    script.onload = () => {
      if (globalThis.Guacamole?.Client) resolve();
      else {
        script.remove();
        reject(new Error('Guacamole client unavailable'));
      }
    };
    script.onerror = () => {
      script.remove();
      reject(new Error('Guacamole client failed to load'));
    };
    document.head.append(script);
  }).catch(error => {
    libraryLoading = null;
    throw error;
  });
  return libraryLoading;
}

function keyboardFor(element) {
  let keyboard = keyboards.get(element);
  if (!keyboard) {
    keyboard = new Guacamole.Keyboard(element);
    keyboards.set(element, keyboard);
  }
  return keyboard;
}

/**
 * @param {object} options
 * @param {{id:string, protocol:string}} options.connection
 * @param {HTMLElement} options.mount  element that receives the remote display and keyboard focus
 * @param {(state:'connecting'|'connected'|'closed', info?:object) => void} options.onState
 * @param {(text:string) => void} options.onClipboard
 * @param {(modifiers:{ctrl:boolean, alt:boolean}) => void} options.onModifiers
 * @param {boolean} [options.webrtc=true]  attempt the H.264 WebRTC media path once
 *     connected — RDP only. VNC sessions run on the classic WebSocket path
 *     by design: the browser never asks for media, and the server gates a
 *     stale `?webrtc=1` VNC upgrade back to classic (tunnel.rs).
 * @param {() => void} [options.onRetryWithoutWebrtc]  WebRTC failed; the caller reopens
 *     the same connection with webrtc:false (the classic JPEG/PNG path)
 */
export function createSession({ connection, mount, onState, onClipboard, onModifiers, onEscape,
  onClipboardError = () => {}, webrtc: webrtcEnabled = true, onRetryWithoutWebrtc }) {
  const scheme = location.protocol === 'https:' ? 'wss:' : 'ws:';
  // Image bands arrive as WebSocket binary messages (raw PNG/JPEG, no
  // base64); the tunnel decodes each frame and hands it to drawBinaryFrame,
  // which is wired to the display once the client exists. Control text
  // (size, sync, clipboard) still flows through the Guacamole client.
  let drawBinaryFrame = null;
  // Media-attempt state (Phase 3 — client side). `webrtc` is the
  // startWebRTC handle, only while an attempt runs (RDP only since the VNC
  // direct-WebSocket change). `classicFrameSeen`: the first real canvas
  // frame reached this tunnel — a binary image band or a text `img`
  // instruction. When a session delivers classic frames instead of media
  // frames (e.g. an RDP session over a backend with no media channel),
  // those frames ARE the visual: observing one cancels a pending media
  // attempt instead of letting the 8-second offer budget tear the working
  // session down and reopen it. `mediaSettled`: onReady fired, the video
  // is the visual — a later classic frame then leaves the media path alone.
  let webrtc = null;
  let webrtcStarted = false; // one attempt per session; failure reopens without webrtc
  let classicFrameSeen = false;
  let mediaSettled = false;
  const noteClassicFrame = () => {
    if (classicFrameSeen) return;
    classicFrameSeen = true;
    // A pending attempt is cancelled without the fallback reopen; a settled
    // one (video is the visual) is untouched; with no attempt running there
    // is nothing to do — the frame is already heading to the canvas.
    if (webrtc && !mediaSettled) webrtc.cancelForClassic();
  };
  const tunnel = createBinaryTunnel(
    scheme + '//' + location.host + '/api/connections/' + encodeURIComponent(connection.id) + '/tunnel',
    frame => {
      noteClassicFrame();
      if (drawBinaryFrame)
        drawBinaryFrame(frame);
    },
    // The text path's image-band opener: the same "a real canvas frame is
    // reaching this tunnel" signal as the binary callback above.
    () => noteClassicFrame(),
  );
  const client = new Guacamole.Client(tunnel);
  const display = client.getDisplay();
  drawBinaryFrame = frame => {
    const layer = display.getDefaultLayer();
    // Same COMP_OVER (0xE) channel mask the text path sets before each img.
    display.setChannelMask(layer, Guacamole.Layer.OVER);
    const blob = new Blob([frame.data], { type: frame.mimetype });
    display.drawBlob(layer, frame.x, frame.y, blob);
  };
  // Shared proportional fitting (display-fit.js): desktops fit the window
  // (enlarge or shrink, centered) or stay 1:1 (原始大小); terminals are
  // never enlarged. VNC (and any protocol that keeps the server's
  // framebuffer size) cannot resize the remote desktop server-side, so the
  // client scales it; RDP and the terminals resize server-side and already
  // roughly match the window. The applied geometry is remembered for the
  // pointer mapping fallback: the canvas and the video share the
  // single-conversion pointer forwarder (pointer-mapping.js), which uses
  // this geometry only for synthetic dispatches without DOM coordinates.
  let canvasGeometry = null;
  const fitDisplay = () => {
    const width = display.getWidth();
    const height = display.getHeight();
    if (!width || !height) return;
    const geometry = fitGeometry(
      width,
      height,
      mount.clientWidth,
      mount.clientHeight,
      fitPolicy(),
    );
    if (!geometry) return;
    canvasGeometry = geometry;
    display.scale(geometry.scale);
  };
  // Re-fit when the remote display changes size (server-side resize), and —
  // for a transport-capable VNC session — confirm the geometry now on screen so
  // the server maps pointers with the frame the browser actually shows.
  display.onresize = () => {
    fitDisplay();
    reportTransportGeometry();
  };
  const host = document.createElement('div');
  host.className = 'display-host';
  host.append(display.getElement());
  mount.append(host);
  const mobileInput = document.createElement('textarea');
  mobileInput.className = 'terminal-ime';
  mobileInput.setAttribute('aria-label', '遠端文字輸入');
  mobileInput.setAttribute('autocomplete', 'off');
  mobileInput.setAttribute('autocapitalize', 'off');
  mobileInput.setAttribute('spellcheck', 'false');
  mobileInput.maxLength = 4096;
  mobileInput.tabIndex = -1;
  mount.append(mobileInput);

  // Windows disables the IME while a non-editable element has focus, so desktop keyboard
  // focus lives in the textarea. Touch devices focus it only on tap, to avoid popping up
  // the on-screen keyboard.
  const coarsePointer = window.matchMedia('(pointer: coarse)').matches;
  const onMountFocus = () => {
    if (!coarsePointer) mobileInput.focus({ preventScroll: true });
  };
  mount.addEventListener('focus', onMountFocus);
  // Refocusing while already inside would cancel an ongoing composition.
  const focusInput = () => {
    if (!mount.contains(document.activeElement)) mount.focus();
  };

  const modifiers = { ctrl: false, alt: false };
  let state = 'connecting';
  let failure = null;
  let userInitiated = false;
  let wasConnected = false;
  let disposed = false;
  // Phase 3 (VNC 直走 WebSocket): Web VNC sessions run on the classic
  // WebSocket path by design — the browser never negotiates media for VNC,
  // never sends `?webrtc=1` and never re-handshakes RFB on an ICE fallback.
  // The server additionally gates a stale `?webrtc=1` VNC upgrade back to
  // classic (tunnel.rs), so an old client lands on the same path. RDP keeps
  // the H.264 media path (the plugin pair that delivers encoded frames over
  // the media channel); the other protocols keep the classic image path.
  const isDesktop = connection.protocol === 'rdp' || connection.protocol === 'vnc';
  const mediaPath = webrtcEnabled && connection.protocol === 'rdp';
  // Display mode (Phase 3, shared fitting): desktops default to 適合視窗
  // (fit the window — enlarge or shrink, centered); 原始大小 is 1:1. The
  // terminals are never enlarged — they resize the remote PTY to the window
  // instead, so they always use the shrink-only policy.
  let displayMode = 'fit';
  const fitPolicy = () => (isDesktop ? displayMode : 'shrink');

  // Transport quality (Phase 5, VNC only): the resolution cap on received
  // frames, orthogonal to the CSS display mode above. `auto` (default) asks
  // for the mount in device pixels (display area × DPR), debounced on resize;
  // the fixed modes send their token. The server (proto-vnc scale.rs) is the
  // hard enforcement point — it clamps every mode to the 2560×1440 ceiling
  // (orientation-matched) and never enlarges the source, so a Web VNC session
  // never receives a 4K or native 5K frame. `tunnelOpen` gates every send: a
  // control instruction may only ride a connected tunnel, and it keeps the
  // mocked-DOM tests (whose tunnel never opens) from sending.
  const transportCapable = connection.protocol === 'vnc';
  let transportQuality = DEFAULT_TRANSPORT_MODE;
  let transportTimer = null;
  let tunnelOpen = false;

  function sendTransportScale() {
    if (disposed || !transportCapable || !tunnelOpen) return;
    let elements;
    if (transportQuality === 'auto') {
      // Not laid out yet: skip; the ResizeObserver retries with a real size.
      if (mount.clientWidth < 1 || mount.clientHeight < 1) return;
      const target = computeAutoTarget(
        mount.clientWidth,
        mount.clientHeight,
        window.devicePixelRatio || 1,
      );
      elements = scaleInstruction('auto', target);
    } else {
      elements = scaleInstruction(transportQuality);
    }
    if (elements) tunnel.sendMessage(...elements);
  }

  // The geometry the browser confirms it is displaying. Sent on every remote
  // size change (a `vsgeom` control) so the server maps pointer coordinates
  // with the frame actually on screen: during a transport-scale geometry
  // crossing the server keeps using the old confirmed geometry until the
  // browser applies the new frame and re-confirms, closing the race where a
  // click would otherwise land at the wrong native position. Tracked so an
  // unchanged size (e.g. a mount re-fit) never re-sends. Gated on the tunnel
  // and the VNC capability like every other transport control.
  let lastGeometryReport = null;
  function reportTransportGeometry() {
    if (disposed || !transportCapable || !tunnelOpen) return;
    const width = display.getWidth();
    const height = display.getHeight();
    if (!width || !height) return;
    if (
      lastGeometryReport &&
      lastGeometryReport.width === width &&
      lastGeometryReport.height === height
    ) {
      return;
    }
    const elements = geometryInstruction(width, height);
    if (elements) {
      lastGeometryReport = { width, height };
      tunnel.sendMessage(...elements);
    }
  }

  // Debounced re-computation for `auto` only: a window drag fires the observer
  // continuously, and the server rate-limits reconfigurations anyway. Fixed
  // modes do not depend on the mount size, so they are sent immediately by
  // setTransportQuality instead.
  function scheduleTransportScale() {
    if (disposed || !transportCapable || !tunnelOpen) return;
    if (transportQuality !== 'auto') return;
    window.clearTimeout(transportTimer);
    transportTimer = window.setTimeout(() => {
      transportTimer = null;
      sendTransportScale();
    }, 250);
  }

  // Data-saving mode (VNC only): the 3 Mbps cap on the image payload the
  // browser receives, an axis independent of the resolution select above.
  // The server (proto-vnc bandwidth.rs) counts the raw encoded image bytes it
  // streams toward the browser and refills a bounded-burst token bucket at
  // exactly BANDWIDTH_CAP_BPS; large frames stream in tiles while later
  // updates merge into the framebuffer. Off by default: a session that never
  // toggles behaves byte-for-byte as before. `tunnelOpen` gates every send
  // like the transport controls.
  let bandwidthSave = false;
  // Re-announce the current state when a tunnel (re-)opens. Only an enabled
  // state needs sending: the server's default is off, so a disabled state is
  // the silent no-op it already is.
  function sendBandwidthSave() {
    if (disposed || !transportCapable || !tunnelOpen) return;
    if (!bandwidthSave) return;
    tunnel.sendMessage(...bandwidthInstruction(true));
  }
  // The toggle itself: sends both directions (off must reach the server to
  // remove a cap), or is remembered for the tunnel-open re-announce.
  function applyBandwidthSave(enabled) {
    if (disposed || !transportCapable) return false;
    bandwidthSave = enabled;
    if (tunnelOpen) tunnel.sendMessage(...bandwidthInstruction(enabled));
    return true;
  }

  function setState(next, info) {
    if (disposed || state === 'closed') return;
    state = next;
    onState(next, info);
  }

  function key(pressed, keysym) {
    client.sendKeyEvent(pressed ? 1 : 0, keysym);
  }

  function sendMobileKey(keysym) {
    if (disposed || state !== 'connected') return;
    pressModifiers();
    key(true, keysym);
    key(false, keysym);
    releaseModifiers();
  }

  function flushMobileText() {
    const text = mobileInput.value;
    mobileInput.value = '';
    for (const character of text) {
      const code = character.codePointAt(0);
      if (code === 10 || code === 13) sendMobileKey(0xff0d);
      else if (code >= 0x20 && code <= 0x10ffff && code !== 0x7f) {
        sendMobileKey(code <= 0xff ? code : 0x01000000 | code);
      }
    }
  }

  let composing = false;
  const onCompositionStart = event => { event.stopPropagation(); composing = true; };
  const onCompositionEnd = event => {
    event.stopPropagation();
    composing = false;
    queueMicrotask(() => { if (!disposed && !composing) flushMobileText(); });
  };
  const onMobileInput = event => {
    event.stopPropagation();
    if (event.isComposing || composing) return;
    if (event.inputType === 'deleteContentBackward' && !mobileInput.value) sendMobileKey(0xff08);
    else flushMobileText();
  };
  const onMobileBeforeInput = event => {
    if (event.isComposing || composing) return;
    if (event.inputType === 'deleteContentBackward' || event.inputType === 'insertLineBreak') {
      event.preventDefault();
      sendMobileKey(event.inputType === 'deleteContentBackward' ? 0xff08 : 0xff0d);
    }
  };
  const onMobileKeyDown = event => {
    event.stopPropagation();
    // Physical keys were already sent by Guacamole.Keyboard, which prevents their default.
    if (event.defaultPrevented || event.isComposing || composing) return;
    const special = { Backspace: 0xff08, Enter: 0xff0d, Tab: 0xff09, Escape: 0xff1b,
      ArrowLeft: 0xff51, ArrowUp: 0xff52, ArrowRight: 0xff53, ArrowDown: 0xff54 };
    if (Object.hasOwn(special, event.key)) {
      event.preventDefault();
      sendMobileKey(special[event.key]);
    }
  };
  const onTouchFocus = event => {
    if (event.pointerType === 'touch' && state === 'connected') mobileInput.focus();
  };
  const onMobileKeyUp = event => event.stopPropagation();
  mobileInput.addEventListener('compositionstart', onCompositionStart);
  mobileInput.addEventListener('compositionend', onCompositionEnd);
  mobileInput.addEventListener('input', onMobileInput);
  mobileInput.addEventListener('beforeinput', onMobileBeforeInput);
  mobileInput.addEventListener('keydown', onMobileKeyDown);
  mobileInput.addEventListener('keyup', onMobileKeyUp);
  mount.addEventListener('pointerdown', onTouchFocus);

  function releaseModifiers() {
    for (const name of ['alt', 'ctrl']) {
      if (modifiers[name]) {
        key(false, MODIFIER_KEYSYMS[name]);
        modifiers[name] = false;
      }
    }
    onModifiers({ ...modifiers });
  }

  // Sticky modifiers from the helper bar apply to exactly one following key.
  function pressModifiers() {
    for (const name of ['ctrl', 'alt']) if (modifiers[name]) key(true, MODIFIER_KEYSYMS[name]);
  }

  const keyboard = keyboardFor(mount);
  keyboard.onkeydown = keysym => {
    if (disposed) return true;
    const sticky = modifiers.ctrl || modifiers.alt;
    if (sticky) pressModifiers();
    key(true, keysym);
    if (sticky) {
      key(false, keysym);
      releaseModifiers();
    }
    return false;
  };
  keyboard.onkeyup = keysym => {
    if (disposed) return;
    key(false, keysym);
  };

  function fail(error) {
    if (disposed || failure) return;
    failure = { code: Number(error?.code) || 0, message: error?.message || '' };
    client.disconnect();
  }
  client.onerror = fail;
  tunnel.onerror = fail;
  tunnel.onstatechange = tunnelState => {
    if (tunnelState === Guacamole.Tunnel.State.CLOSED) client.disconnect();
    // The tunnel just opened: a `vscale` control may now ride it. If the
    // session is already connected, send the initial transport-quality request
    // (the other ordering — client CONNECTED after the tunnel opened — is
    // covered in client.onstatechange below, so exactly one send wins). The
    // data-saving mode re-announces its enabled state the same way.
    if (tunnelState === Guacamole.Tunnel.State.OPEN) {
      tunnelOpen = true;
      if (state === 'connected' && transportCapable) {
        sendTransportScale();
        sendBandwidthSave();
      }
    }
  };
  client.onstatechange = clientState => {
    if (clientState === Guacamole.Client.State.CONNECTED) {
      wasConnected = true;
      setState('connected');
      // Deferred out of the Guacamole state callback so a WebRTC failure (and
      // the reopen it triggers) never runs inside it.
      if (mediaPath) queueMicrotask(startWebRTCAttempt);
      // Initial transport-quality request when the tunnel opened first; the
      // tunnel OPEN handler covers the reverse ordering.
      if (transportCapable && tunnelOpen) {
        sendTransportScale();
        sendBandwidthSave();
      }
    } else if (clientState === Guacamole.Client.State.DISCONNECTED) {
      setState('closed', classify({ wasConnected, userInitiated, failure }));
    }
  };
  client.onclipboard = (stream, mimetype) => {
    if (!mimetype.startsWith('text/')) return;
    receiveClipboard(stream, onClipboard, onClipboardError);
  };

  // Pointer mapping (shared with the video path via pointer-mapping.js):
  // every dispatched mouse event is converted exactly once, from the
  // driving DOM event's clientX/Y against the element's current rendered
  // bounds and the stream's pixel size — never from the vendor Mouse's
  // shared mutable state, which press/release and the wheel re-dispatch
  // without fresh coordinates. The old write-back double-divided a click
  // after a move and reused stale scaled positions after a resize; the
  // outgoing state is now always a copy carrying the vendor's button/wheel
  // masks, and the vendor state is never modified. Synthetic dispatches
  // (Touchpad, programmatic) keep the scale-based fallback inside the
  // forwarder; applyDisplayScale stays false so the vendor's own division
  // never applies a second factor.
  const displayElement = display.getElement();
  const canvasPointer = createPointerForwarder({
    element: displayElement,
    streamSize: () => ({ width: display.getWidth(), height: display.getHeight() }),
    fallbackGeometry: () => canvasGeometry,
    focusInput,
    sendMouseState: (state, sync) => client.sendMouseState(state, sync),
  });
  // The forwarder's stamp listeners must precede the vendor Mouse's own DOM
  // listeners in the element's listener order, so it is created — and its
  // stamps registered — before the Mouse is constructed.
  const mouse = new Guacamole.Mouse(displayElement);
  canvasPointer.bind(mouse);

  // Phase 3 Stage 0e: the H.264 media path (RDP only — VNC sessions run on
  // the classic WebSocket path by design). A `?webrtc=1` tunnel normally
  // delivers encoded frames over the media channel only, so a failed
  // negotiation reopens the tunnel without webrtc; the caller does that via
  // onRetryWithoutWebrtc, and the reopened session carries webrtc:false,
  // which is what breaks the fallback loop. The exception: a session that
  // delivers classic image frames over this very tunnel (e.g. an RDP
  // session over a backend with no media channel) — the first frame
  // cancels the attempt (noteClassicFrame → cancelForClassic) and the
  // working session is kept; the fallback reopen never runs for it.
  function startWebRTCAttempt() {
    if (disposed || state !== 'connected' || webrtcStarted) return;
    webrtcStarted = true;
    // Classic frames are already flowing (the first frame can beat the
    // CONNECTED microtask that starts the attempt): the canvas is the
    // visual and the media path would never carry frames — do not start an
    // attempt whose only outcome would be tearing a working session down.
    if (classicFrameSeen) return;
    if (typeof RTCPeerConnection === 'undefined') {
      // Browser without WebRTC: the tunnel already carries `?webrtc=1`, whose
      // media-only mode would leave the canvas blank — reopen without it.
      onRetryWithoutWebrtc?.();
      return;
    }
    webrtc = startWebRTC({
      connectionId: connection.id,
      tunnelId: tunnel.uuid,
      mount,
      getFitMode: fitPolicy,
      onReady: video => {
        if (disposed || state !== 'connected') {
          stopWebRTC();
          return;
        }
        // The media path is the visual from here on: a late classic frame
        // must not cancel anything (noteClassicFrame checks this flag).
        mediaSettled = true;
        // The video replaces the canvas as the visual; the canvas host is
        // hidden (it receives no image frames in `?webrtc=1` mode anyway).
        // Belt for event ordering: ready() already required real frame
        // dimensions, but layout() (which reveals the video) is driven by
        // media events — force it visible here so the canvas is never hidden
        // while the video is still invisible.
        video.style.visibility = 'visible';
        host.hidden = true;
        // Mouse events must keep flowing through the Guacamole client, so
        // bind a second Mouse to the video; the one on the hidden display
        // element simply stops receiving events. Keyboard focus stays on
        // the mount. The video box is the fitted rectangle (video-view.js
        // lays it out with the same shared fit as the canvas), and the
        // pointer forwarder is the same single-conversion code path as the
        // canvas: its stream size is the video's decoded size, and the
        // shared fit is the synthetic-dispatch fallback geometry.
        const videoPointer = createPointerForwarder({
          element: video,
          streamSize: () => ({ width: video.videoWidth, height: video.videoHeight }),
          fallbackGeometry: () =>
            fitGeometry(
              video.videoWidth,
              video.videoHeight,
              mount.clientWidth,
              mount.clientHeight,
              fitPolicy(),
            ),
          focusInput,
          sendMouseState: (state, sync) => client.sendMouseState(state, sync),
        });
        const videoMouse = new Guacamole.Mouse(video);
        videoPointer.bind(videoMouse);
      },
      onFail: () => {
        if (disposed) return;
        stopWebRTC();
        onRetryWithoutWebrtc?.();
      },
    });
  }

  function stopWebRTC() {
    if (webrtc) {
      webrtc.stop();
      webrtc = null;
    }
  }

  const resizeObserver = new ResizeObserver(() => {
    if (state !== 'connected') return;
    // VNC keeps the server's fixed framebuffer: a browser resize only
    // re-fits the local display — never a remote resize instruction, never
    // a reconnect. RDP and the terminals keep the remote resize (their
    // desktop follows the window).
    if (connection.protocol !== 'vnc')
      client.sendSize(Math.max(1, mount.clientWidth), Math.max(1, mount.clientHeight));
    fitDisplay();
    // VNC transport quality: re-compute the auto target for the new mount size
    // (debounced). A no-op for fixed modes and non-VNC sessions.
    scheduleTransportScale();
  });
  resizeObserver.observe(mount);
  const onFocusOut = event => {
    if (!mount.contains(event.relatedTarget)) keyboard.reset();
  };
  mount.addEventListener('focusout', onFocusOut);

  // Ctrl+V is handled by the paste event so the remote receives the text, not a keystroke.
  // Ctrl+Shift+Escape is the keyboard escape hatch out of the terminal focus trap.
  const onKeyDown = event => {
    if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === 'v') {
      event.stopImmediatePropagation();
      return;
    }
    if (event.ctrlKey && event.shiftKey && event.key === 'Escape') {
      event.stopImmediatePropagation();
      event.preventDefault();
      onEscape?.();
    }
  };
  const onPaste = event => {
    event.preventDefault();
    session.paste(event.clipboardData.getData('text/plain'));
  };
  mount.addEventListener('keydown', onKeyDown, true);
  mount.addEventListener('paste', onPaste);

  const session = {
    connection,
    get state() {
      return state;
    },
    paste(text) {
      if (state !== 'connected' || !text) return false;
      try {
        const bytes = encodeClipboard(text);
        sendClipboard(client, bytes);
        return true;
      } catch (error) {
        onClipboardError(error.message);
        return false;
      }
    },
    sendKey(keysym) {
      if (state !== 'connected') return;
      pressModifiers();
      key(true, keysym);
      key(false, keysym);
      releaseModifiers();
    },
    sendCombo(keysyms) {
      if (state !== 'connected') return;
      for (const keysym of keysyms) key(true, keysym);
      for (const keysym of [...keysyms].reverse()) key(false, keysym);
    },
    toggleModifier(name) {
      modifiers[name] = !modifiers[name];
      onModifiers({ ...modifiers });
    },
    // Display mode (desktops only — the terminals never enlarge): 'fit'
    // 適合視窗 (default: enlarge or shrink to the window, centered) or
    // 'actual' 原始大小 (1:1). Re-fits the canvas and, while a media video
    // is the visual, the video view. Returns false for terminals, invalid
    // modes, or a disposed session.
    getDisplayMode() {
      return displayMode;
    },
    setDisplayMode(mode) {
      if (disposed || !isDesktop || (mode !== 'fit' && mode !== 'actual')) return false;
      displayMode = mode;
      fitDisplay();
      if (webrtc) webrtc.refit();
      return true;
    },
    // Transport quality (VNC only): the resolution cap on received frames,
    // independent of the CSS display mode above. 'auto' (default) follows the
    // mount × DPR (debounced); '1440p'/'1080p' are fixed caps. The server
    // enforces the 2560×1440 ceiling and never enlarges the source.
    // Returns false for non-VNC sessions, unknown modes, or a disposed session.
    getTransportQuality() {
      return transportCapable ? transportQuality : null;
    },
    setTransportQuality(mode) {
      if (disposed || !transportCapable || !isTransportMode(mode)) return false;
      transportQuality = mode;
      window.clearTimeout(transportTimer);
      transportTimer = null;
      sendTransportScale();
      return true;
    },
    // Data-saving mode (VNC only): the 3 Mbps cap on the received image
    // payload, independent of the resolution quality above. The server counts
    // raw encoded image bytes and refills a bounded-burst token bucket at
    // exactly BANDWIDTH_CAP_BPS (decimal 3 Mbps); large frames stream in
    // tiles while later updates merge into the framebuffer. Returns false for
    // non-VNC sessions or a disposed session.
    getBandwidthSave() {
      return transportCapable ? bandwidthSave : null;
    },
    setBandwidthSave(enabled) {
      return transportCapable ? applyBandwidthSave(Boolean(enabled)) : false;
    },
    focus() {
      focusInput();
    },
    disconnect() {
      userInitiated = true;
      client.disconnect();
    },
    dispose() {
      if (disposed) return;
      userInitiated = true;
      disposed = true;
      window.clearTimeout(transportTimer);
      transportTimer = null;
      resizeObserver.disconnect();
      mount.removeEventListener('focus', onMountFocus);
      mount.removeEventListener('focusout', onFocusOut);
      mount.removeEventListener('keydown', onKeyDown, true);
      mount.removeEventListener('paste', onPaste);
      mount.removeEventListener('pointerdown', onTouchFocus);
      mobileInput.removeEventListener('compositionstart', onCompositionStart);
      mobileInput.removeEventListener('compositionend', onCompositionEnd);
      mobileInput.removeEventListener('input', onMobileInput);
      mobileInput.removeEventListener('beforeinput', onMobileBeforeInput);
      mobileInput.removeEventListener('keydown', onMobileKeyDown);
      mobileInput.removeEventListener('keyup', onMobileKeyUp);
      mobileInput.remove();
      keyboard.onkeydown = null;
      keyboard.onkeyup = null;
      keyboard.reset();
      stopWebRTC();
      client.disconnect();
      host.remove();
    },
  };

  const connectParams = new URLSearchParams({
    width: mount.clientWidth,
    height: mount.clientHeight,
    dpi: 96,
    binary: 1,
  });
  if (mediaPath) connectParams.set('webrtc', '1');
  // VNC transport scaling: announce the `vscale` capability so the daemon-side
  // plugin honours mid-session `vscale` control instructions (tunnel.rs gates
  // it to VNC). RDP, terminals and the media path are unaffected.
  if (transportCapable) connectParams.set('vscale', '1');
  // VNC data-saving mode: announce the `bwcap` capability so the daemon-side
  // plugin honours mid-session `bwcap on|off` control instructions (the 3 Mbps
  // image-payload cap). The mode is off until the user enables it, so an
  // un-toggled session streams exactly as before.
  if (transportCapable) connectParams.set('bwcap', '1');
  client.connect(connectParams.toString());
  onState('connecting');
  return session;
}
