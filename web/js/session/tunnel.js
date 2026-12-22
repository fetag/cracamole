// Binary-frame-aware Guacamole tunnel for the cracamole web client.
//
// The stock Guacamole.WebSocketTunnel hands every WebSocket message to
// Guacamole.Parser, which only understands text instructions. cracamole's
// binary image channel sends each image band as one WebSocket binary
// message — a 17-byte header followed by the raw PNG/JPEG bytes — so image
// data skips base64 entirely. This tunnel keeps the stock text path for
// control instructions (size, sync, clipboard, ping) and routes binary
// messages to an `onFrame` callback instead of the parser.
//
// Connection health (receive timeout, unstable threshold, keep-alive ping,
// UUID association) mirrors the stock tunnel, so the session sees an
// ordinary Guacamole.Tunnel. The frame layout matches guac-protocol's
// BinaryFrame::encode(): stream u32, x i32, y i32, mimetype tag u8, data
// length u32 — all little-endian.

const PING_FREQUENCY_MS = 500;
const FRAME_HEADER_LEN = 17;
const MAX_FRAME_BYTES = 68 * 1024 * 1024;
const MAX_FRAME_DATA = MAX_FRAME_BYTES - FRAME_HEADER_LEN;
const MIME_TYPES = ['image/png', 'image/jpeg'];

/**
 * Decode one binary image frame — the cracamole binary channel payload: a
 * 17-byte header plus the raw encoded bytes. Returns the band's position,
 * mimetype and raw bytes; throws on anything malformed so the caller can
 * treat it as a protocol error. Pure and exported for unit tests.
 *
 * @param {!ArrayBuffer} buffer
 * @returns {{stream:number, x:number, y:number, mimetype:string, data:!Uint8Array}}
 */
export function decodeBinaryFrame(buffer) {
  const bytes = new Uint8Array(buffer);
  if (bytes.length < FRAME_HEADER_LEN)
    throw new Error('truncated binary frame');
  const view = new DataView(buffer);
  const mimeTag = bytes[12];
  if (mimeTag > 1)
    throw new Error('unknown binary frame mimetype');
  const length = view.getUint32(13, true);
  if (length > MAX_FRAME_DATA)
    throw new Error('binary frame exceeds the maximum size');
  if (bytes.length !== FRAME_HEADER_LEN + length)
    throw new Error('binary frame length does not match its header');
  return {
    stream: view.getUint32(0, true),
    x: view.getInt32(4, true),
    y: view.getInt32(8, true),
    mimetype: MIME_TYPES[mimeTag],
    data: bytes.subarray(FRAME_HEADER_LEN),
  };
}

/**
 * Create a tunnel that speaks the cracamole binary frame channel. Text
 * instructions reach the Guacamole client as usual; binary messages are
 * decoded and passed to `onFrame`.
 *
 * `onImageBand`, when given, is called once per text `img` instruction —
 * the start of a classic image band on the text path. Together with the
 * binary frames (`onFrame`), it lets the session layer observe "a real
 * canvas frame just reached this tunnel" without parsing or wrapping the
 * Guacamole client's own instruction handling.
 *
 * @param {string} tunnelURL
 * @param {function({stream:number, x:number, y:number, mimetype:string,
 *     data:!Uint8Array}): void} onFrame
 * @param {function(): void} [onImageBand]  text image band observed
 * @returns {!Guacamole.Tunnel}
 */
export function createBinaryTunnel(tunnelURL, onFrame, onImageBand) {
  const tunnel = new Guacamole.Tunnel();
  let socket = null;
  let parser = null;
  let receiveTimer = null;
  let unstableTimer = null;
  let pingTimer = null;
  let lastSentPing = 0;

  function sendPing() {
    const now = Date.now();
    tunnel.sendMessage(Guacamole.Tunnel.INTERNAL_DATA_OPCODE, 'ping', now);
    lastSentPing = now;
  }

  function resetTimers() {
    window.clearTimeout(receiveTimer);
    window.clearTimeout(unstableTimer);
    window.clearTimeout(pingTimer);
    if (tunnel.state === Guacamole.Tunnel.State.UNSTABLE)
      tunnel.setState(Guacamole.Tunnel.State.OPEN);
    receiveTimer = window.setTimeout(() => {
      const status = new Guacamole.Status(
        Guacamole.Status.Code.UPSTREAM_TIMEOUT,
        'Server timeout.',
      );
      closeTunnel(status);
    }, tunnel.receiveTimeout);
    unstableTimer = window.setTimeout(() => {
      tunnel.setState(Guacamole.Tunnel.State.UNSTABLE);
    }, tunnel.unstableThreshold);
    const delay = Math.max(lastSentPing + PING_FREQUENCY_MS - Date.now(), 0);
    if (delay > 0)
      pingTimer = window.setTimeout(sendPing, delay);
    else
      sendPing();
  }

  function closeTunnel(status) {
    window.clearTimeout(receiveTimer);
    window.clearTimeout(unstableTimer);
    window.clearTimeout(pingTimer);
    if (tunnel.state === Guacamole.Tunnel.State.CLOSED)
      return;
    if (status.code !== Guacamole.Status.Code.SUCCESS && tunnel.onerror)
      tunnel.onerror(status);
    tunnel.setState(Guacamole.Tunnel.State.CLOSED);
    socket.close();
  }

  tunnel.sendMessage = function sendMessage(...elements) {
    if (!tunnel.isConnected())
      return;
    if (!elements.length)
      return;
    socket.send(Guacamole.Parser.toInstruction(elements));
  };

  tunnel.connect = function connect(data) {
    resetTimers();
    tunnel.setState(Guacamole.Tunnel.State.CONNECTING);
    parser = new Guacamole.Parser();
    parser.oninstruction = function instructionReceived(opcode, args) {
      // Observe classic image bands on the text path before anything else
      // consumes the instruction (the `img` opcode is image-specific;
      // clipboard and other streams do not use it).
      if (opcode === 'img' && onImageBand)
        onImageBand();
      if (tunnel.uuid === null) {
        if (opcode === Guacamole.Tunnel.INTERNAL_DATA_OPCODE && args.length === 1)
          tunnel.setUUID(args[0]);
        tunnel.setState(Guacamole.Tunnel.State.OPEN);
      }
      if (opcode !== Guacamole.Tunnel.INTERNAL_DATA_OPCODE && tunnel.oninstruction)
        tunnel.oninstruction(opcode, args);
    };
    const url = data ? tunnelURL + '?' + data : tunnelURL;
    socket = new WebSocket(url, 'guacamole');
    socket.binaryType = 'arraybuffer';
    socket.onopen = () => {
      resetTimers();
    };
    socket.onclose = event => {
      if (event.reason)
        closeTunnel(new Guacamole.Status(parseInt(event.reason, 10), event.reason));
      else if (event.code)
        closeTunnel(new Guacamole.Status(Guacamole.Status.Code.fromWebSocketCode(event.code)));
      else
        closeTunnel(new Guacamole.Status(Guacamole.Status.Code.UPSTREAM_NOT_FOUND));
    };
    socket.onmessage = event => {
      resetTimers();
      const payload = event.data;
      if (typeof payload === 'string') {
        try {
          parser.receive(payload);
        }
        catch (error) {
          const status = new Guacamole.Status(
            Guacamole.Status.Code.SERVER_ERROR,
            error.message,
          );
          closeTunnel(status);
        }
        return;
      }
      let frame;
      try {
        frame = decodeBinaryFrame(payload);
      }
      catch (error) {
        const status = new Guacamole.Status(
          Guacamole.Status.Code.SERVER_ERROR,
          error.message,
        );
        closeTunnel(status);
        return;
      }
      onFrame(frame);
    };
  };

  tunnel.disconnect = function disconnect() {
    const status = new Guacamole.Status(
      Guacamole.Status.Code.SUCCESS,
      'Manually closed.',
    );
    closeTunnel(status);
  };

  return tunnel;
}