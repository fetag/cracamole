// Session adapter: assembles the Guacamole client and exposes a Session. The
// rest of the app never sees Guacamole values. The binary-frame tunnel lives in
// tunnel.js and the H.264 WebRTC media path (Phase 3 Stage 0e) in webrtc.js.
import { MODIFIER_KEYSYMS } from './keys.js';
import { classify } from './reasons.js';
import { encodeClipboard, receiveClipboard, sendClipboard } from './text.js';
import { createBinaryTunnel } from './tunnel.js';
import { fitGeometry, remotePoint } from './display-fit.js';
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
  // pointer mapping: the canvas Mouse handler and the video handler both
  // convert element-local coordinates with the same remotePoint division.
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
  // Re-fit when the remote display changes size (server-side resize).
  display.onresize = fitDisplay;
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
  };
  client.onstatechange = clientState => {
    if (clientState === Guacamole.Client.State.CONNECTED) {
      wasConnected = true;
      setState('connected');
      // Deferred out of the Guacamole state callback so a WebRTC failure (and
      // the reopen it triggers) never runs inside it.
      if (mediaPath) queueMicrotask(startWebRTCAttempt);
    } else if (clientState === Guacamole.Client.State.DISCONNECTED) {
      setState('closed', classify({ wasConnected, userInitiated, failure }));
    }
  };
  client.onclipboard = (stream, mimetype) => {
    if (!mimetype.startsWith('text/')) return;
    receiveClipboard(stream, onClipboard, onClipboardError);
  };

  // Pointer mapping is explicit and shared with the video path: element-local
  // coordinates (inside the fitted bounds / video box) convert to remote
  // desktop pixels with the one remotePoint division, then go out unscaled —
  // the vendor's applyDisplayScale division would apply a second factor.
  // Rounding assessment: the vendor Mouse derives its coordinates from
  // offsetLeft/offsetTop (integers), so a fractional fitted origin can be off
  // by up to ~1 element-local pixel — that is ~1 CSS pixel on screen at any
  // fit scale (local pixels are screen pixels), the same order as the
  // vendor's own floor(). Bypassing it would mean duplicating the vendor
  // Mouse's button/scroll/touch handling for a sub-perceptual gain, so the
  // conversion stays here and the bounded error is accepted.
  const sendRemoteMouse = (mouseState, geometry) => {
    const point = remotePoint(mouseState.x, mouseState.y, geometry);
    mouseState.x = Math.floor(point.x);
    mouseState.y = Math.floor(point.y);
    focusInput();
    client.sendMouseState(mouseState, false);
  };
  const mouse = new Guacamole.Mouse(display.getElement());
  const forwardMouse = mouseState => sendRemoteMouse(mouseState, canvasGeometry);
  mouse.onmousedown = mouse.onmouseup = mouse.onmousemove = forwardMouse;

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
        // Mouse events must keep flowing through the Guacamole client, so bind
        // a second Mouse to the video; the one on the hidden display element
        // simply stops receiving events. Keyboard focus stays on the mount.
        // The video element's box is the fitted rectangle (video-view.js lays
        // it out with the same shared fit as the canvas), so the conversion is
        // the one remotePoint division — the same code path as the canvas.
        const videoMouse = new Guacamole.Mouse(video);
        const forwardVideoMouse = mouseState => {
          const geometry = fitGeometry(
            video.videoWidth,
            video.videoHeight,
            mount.clientWidth,
            mount.clientHeight,
            fitPolicy(),
          );
          sendRemoteMouse(mouseState, geometry);
        };
        videoMouse.onmousedown = videoMouse.onmouseup = videoMouse.onmousemove =
          forwardVideoMouse;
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
  client.connect(connectParams.toString());
  onState('connecting');
  return session;
}
