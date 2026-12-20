// The browser tunnel's frame decoder must read the exact little-endian layout
// guac-protocol's BinaryFrame::encode() produces (run: node --test binary-frame.test.js).
const test = require('node:test');
const assert = require('node:assert');
const path = require('node:path');
const { pathToFileURL } = require('node:url');

const load = () =>
  import(pathToFileURL(path.join(__dirname, '../../web/js/session/tunnel.js')).href);

const HEADER = 17;

// Build a payload with the same layout as Rust BinaryFrame::encode():
// stream u32, x i32, y i32, mimetype tag u8, data length u32 (all LE), then data.
function encodeFrame(stream, x, y, mimeTag, data) {
  const buffer = new ArrayBuffer(HEADER + data.length);
  const view = new DataView(buffer);
  const bytes = new Uint8Array(buffer);
  view.setUint32(0, stream, true);
  view.setInt32(4, x, true);
  view.setInt32(8, y, true);
  bytes[12] = mimeTag;
  view.setUint32(13, data.length, true);
  bytes.set(data, HEADER);
  return buffer;
}

test('decoder reads the Rust little-endian frame layout', async () => {
  const { decodeBinaryFrame } = await load();
  const data = new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3]);
  const frame = decodeBinaryFrame(encodeFrame(7, -3, 4096, 0, data));
  assert.equal(frame.stream, 7);
  assert.equal(frame.x, -3);
  assert.equal(frame.y, 4096);
  assert.equal(frame.mimetype, 'image/png');
  assert.deepEqual(frame.data, data);
});

test('decoder maps mimetype tags 0 and 1 to png and jpeg', async () => {
  const { decodeBinaryFrame } = await load();
  const data = new Uint8Array([1, 2, 3]);
  assert.equal(decodeBinaryFrame(encodeFrame(0, 0, 0, 0, data)).mimetype, 'image/png');
  assert.equal(decodeBinaryFrame(encodeFrame(0, 0, 0, 1, data)).mimetype, 'image/jpeg');
});

test('decoder handles negative coordinates and large positions', async () => {
  const { decodeBinaryFrame } = await load();
  const data = new Uint8Array([9]);
  const frame = decodeBinaryFrame(encodeFrame(0, -2147483648, 2147483647, 0, data));
  assert.equal(frame.x, -2147483648);
  assert.equal(frame.y, 2147483647);
});

test('decoder rejects a truncated header', async () => {
  const { decodeBinaryFrame } = await load();
  assert.throws(() => decodeBinaryFrame(new ArrayBuffer(HEADER - 1)), /truncated/);
});

test('decoder rejects an unknown mimetype tag', async () => {
  const { decodeBinaryFrame } = await load();
  assert.throws(
    () => decodeBinaryFrame(encodeFrame(0, 0, 0, 42, new Uint8Array([1]))),
    /mimetype/,
  );
});

test('decoder rejects a length that does not match the payload', async () => {
  const { decodeBinaryFrame } = await load();
  // Valid frame, then truncate: declared length now exceeds the actual bytes.
  const full = encodeFrame(0, 0, 0, 0, new Uint8Array([1, 2, 3, 4]));
  const short = full.slice(0, full.byteLength - 1);
  assert.throws(() => decodeBinaryFrame(short), /length does not match/);
  // One extra byte appended: declared length is now shorter than the payload.
  const padded = new Uint8Array(full.byteLength + 1);
  padded.set(new Uint8Array(full), 0);
  assert.throws(() => decodeBinaryFrame(padded.buffer), /length does not match/);
});

test('decoder rejects an oversized declared length before trusting it', async () => {
  const { decodeBinaryFrame } = await load();
  // Claim more data than the protocol maximum allows (68 MiB payload cap).
  const buffer = new ArrayBuffer(HEADER);
  const view = new DataView(buffer);
  view.setUint32(0, 0, true);
  view.setInt32(4, 0, true);
  view.setInt32(8, 0, true);
  new Uint8Array(buffer)[12] = 0;
  view.setUint32(13, 68 * 1024 * 1024, true); // declared data length > cap - header
  assert.throws(() => decodeBinaryFrame(buffer), /maximum/);
});

test('decoder reads the cross-language golden frame', async () => {
  const { decodeBinaryFrame } = await load();
  // The same fixed bytes as guac-protocol's
  // golden_bytes_match_the_cross_language_sample test: stream 0x12345678,
  // x -3, y 4096, JPEG (tag 1), six data bytes. Both sides pin this exact
  // literal; neither derives it from encode()/decode(), so a wire-layout
  // change breaks one side's test and is caught.
  const golden = new Uint8Array([
    0x78, 0x56, 0x34, 0x12, 0xFD, 0xFF, 0xFF, 0xFF, 0x00, 0x10, 0x00, 0x00,
    0x01, 0x06, 0x00, 0x00, 0x00, 0x00, 0x7F, 0x80, 0xFF, 0x01, 0xFE,
  ]);
  const frame = decodeBinaryFrame(golden.buffer);
  assert.equal(frame.stream, 0x12345678);
  assert.equal(frame.x, -3);
  assert.equal(frame.y, 4096);
  assert.equal(frame.mimetype, 'image/jpeg');
  assert.deepEqual(frame.data, new Uint8Array([0x00, 0x7F, 0x80, 0xFF, 0x01, 0xFE]));
});