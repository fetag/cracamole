// Session adapter: assembles the Guacamole client and exposes a Session. The
// rest of the app never sees Guacamole values. The binary-frame tunnel lives in
// tunnel.js and the H.264 WebRTC media path (Phase 3 Stage 0e) in webrtc.js.
import { MODIFIER_KEYSYMS } from './keys.js';
import { classify } from './reasons.js';
import { encodeClipboard, receiveClipboard, sendClipboard } from './text.js';
import { createBinaryTunnel } from './tunnel.js';
import { fitVideo, remotePoint } from './video-fit.js';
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
 *     connected (RDP and VNC — the protocols with a media channel)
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
  const tunnel = createBinaryTunnel(
    scheme + '//' + location.host + '/api/connections/' + encodeURIComponent(connection.id) + '/tunnel',
    frame => {
      if (drawBinaryFrame)
        drawBinaryFrame(frame);
    },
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
  // Scale the display to fit the mount, never enlarging past 1:1. VNC (and any
  // protocol that keeps the server's framebuffer size) cannot resize the remote
  // desktop server-side, so the client scales it down to fit the window; RDP and
  // the terminals resize server-side and already match the window, so this is a
  // no-op for them. The Guacamole Mouse handler divides by display.getScale(),
  // so pointer coordinates stay correct while scaled.
  const fitDisplay = () => {
    const width = display.getWidth();
    const height = display.getHeight();
    if (!width || !height) return;
    const scale = Math.min(
      1,
      mount.clientWidth / width,
      mount.clientHeight / height,
    );
    display.scale(scale);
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
  let webrtc = null; // startWebRTC handle, only while the media path runs
  let webrtcStarted = false; // one attempt per session; failure reopens without webrtc
  // Phase 3 (D-15): the H.264 media path exists in proto-rdp and proto-vnc —
  // the plugins that deliver encoded frames over the media channel. Other
  // protocols keep the classic image path; opening them with `?webrtc=1`
  // would negotiate a peer connection that never carries frames and then
  // pointlessly reopen the session, so the attempt (and the tunnel parameter)
  // stays limited to those protocols.
  const mediaPath = webrtcEnabled && (connection.protocol === 'rdp' || connection.protocol === 'vnc');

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

  const mouse = new Guacamole.Mouse(display.getElement());
  const forwardMouse = mouseState => {
    focusInput();
    client.sendMouseState(mouseState, true);
  };
  mouse.onmousedown = mouse.onmouseup = mouse.onmousemove = forwardMouse;

  // Phase 3 Stage 0e: the H.264 media path. A `?webrtc=1` tunnel delivers
  // encoded frames over the media channel only, so a failed negotiation must
  // reopen the tunnel without webrtc; the caller does that via
  // onRetryWithoutWebrtc, and the reopened session carries webrtc:false,
  // which is what breaks the fallback loop.
  function startWebRTCAttempt() {
    if (disposed || state !== 'connected' || webrtcStarted) return;
    webrtcStarted = true;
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
      onReady: video => {
        if (disposed || state !== 'connected') {
          stopWebRTC();
          return;
        }
        // The video replaces the canvas as the visual; the canvas host is
        // hidden (it receives no image frames in `?webrtc=1` mode anyway).
        host.hidden = true;
        // Mouse events must keep flowing through the Guacamole client, so bind
        // a second Mouse to the video; the one on the hidden display element
        // simply stops receiving events. Keyboard focus stays on the mount.
        // The video element's box is the fitted rectangle (video-view.js lays
        // it out), so Guacamole.Mouse's element-local coordinates map onto remote
        // desktop coordinates by dividing by the current fit scale: VNC keeps
        // the server's fixed resolution and is often scaled down (a 2560x1440
        // desktop in a smaller window), while an RDP stream that matches the
        // window fits at ~1:1 and is unaffected.
        const videoMouse = new Guacamole.Mouse(video);
        const forwardVideoMouse = mouseState => {
          const geometry = fitVideo(
            video.videoWidth,
            video.videoHeight,
            mount.clientWidth,
            mount.clientHeight,
          );
          const point = remotePoint(mouseState.x, mouseState.y, geometry);
          mouseState.x = point.x;
          mouseState.y = point.y;
          forwardMouse(mouseState);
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
    if (state === 'connected') {
      client.sendSize(Math.max(1, mount.clientWidth), Math.max(1, mount.clientHeight));
      fitDisplay();
    }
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
