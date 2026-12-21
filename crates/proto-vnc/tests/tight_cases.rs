//! Tight encoding cases against an in-process RFB server.
//!
//! A minimal test-only encoder produces real wire-format data — compression-control
//! bytes, compact lengths, raw palettes, persistent zlib streams, JFIF — which the
//! product decoder must render pixel-exactly (JPEG within the lossy tolerance), while
//! malformed input must end in an error, never a panic, a hang or a huge allocation.
//! Spec: Tight Protocol Specification §1.7.6.7 (encoding 7); the JPEG quality
//! pseudo-encodings (§1.7.7.1) are deliberately not advertised.

use flate2::{Compress, Compression, FlushCompress};
use guac_protocol::Instruction;
use guac_session::*;
use guac_testkit::{DisplayReplay, SimClient};
use proto_vnc::format::PixelFormat;
use proto_vnc::VncPlugin;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

// ---------------------------------------------------------------------------------------------
// Rig: guac client <-> session <-> VncPlugin <-> TCP <-> mock RFB server (as vnc_cases.rs)
// ---------------------------------------------------------------------------------------------

struct Rig {
    client: SimClient,
    session: JoinHandle<Result<(), SessionError>>,
    replay: DisplayReplay,
}

async fn mock<F, Fut, T>(script: F) -> (u16, JoinHandle<T>)
where
    F: FnOnce(TcpStream) -> Fut + Send + 'static,
    Fut: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        script(stream).await
    });
    (port, handle)
}

async fn connect(port: u16, extra: &[(&str, &str)]) -> Rig {
    let plugin: Arc<dyn ProtocolPlugin> = Arc::new(VncPlugin);
    let (c, s) = duplex(1 << 20);
    let session = tokio::spawn(async move {
        let (r, mut w) = tokio::io::split(s);
        let mut reader = InstructionReader::new(r);
        reader.read().await?;
        let hs = handshake(
            &mut reader,
            &mut w,
            plugin.arg_names(),
            "$t",
            HANDSHAKE_TIMEOUT,
        )
        .await?;
        run_session(
            reader,
            w,
            hs,
            plugin,
            SessionConfig {
                shutdown_grace: Duration::from_millis(300),
                ..Default::default()
            },
            None,
        )
        .await
    });
    let port = port.to_string();
    let mut values = vec![
        ("hostname", "127.0.0.1"),
        ("port", port.as_str()),
        ("timeout", "5"),
    ];
    values.extend_from_slice(extra);
    let mut client = SimClient::new(c);
    client.handshake("vnc", &values, 800, 480).await;
    Rig {
        client,
        session,
        replay: DisplayReplay::new(),
    }
}

impl Rig {
    async fn pump(&mut self, ms: u64) -> Vec<Instruction> {
        let mut seen = vec![];
        while let Some(i) = self.client.recv_within(Duration::from_millis(ms)).await {
            if i.opcode == "sync" {
                self.client
                    .send(Instruction::new("sync", [i.args[0].clone()]))
                    .await
                    .unwrap();
            }
            self.replay.apply(&i);
            seen.push(i);
        }
        seen
    }

    async fn pump_until<F: Fn(&Rig) -> bool>(&mut self, what: &str, f: F) {
        for _ in 0..40 {
            self.pump(100).await;
            if f(self) {
                return;
            }
        }
        panic!("timed out waiting for: {what}");
    }

    fn pixel(&self, x: usize, y: usize) -> [u8; 3] {
        let p = self.replay.pixel(0, x, y).unwrap_or([0; 4]);
        [p[0], p[1], p[2]]
    }

    /// The session's final `error` instruction, as (status code, message).
    async fn expect_error(&mut self) -> (u32, String) {
        loop {
            let i = self.client.recv().await.expect("closed without an error");
            if i.opcode == "error" {
                return (i.args[1].parse().unwrap(), i.args[0].clone());
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Mock server helpers
// ---------------------------------------------------------------------------------------------

async fn read_client_message(s: &mut TcpStream) -> Vec<u8> {
    let kind = s.read_u8().await.unwrap();
    let rest = match kind {
        0 => 19,
        2 => {
            let mut h = [0u8; 3];
            s.read_exact(&mut h).await.unwrap();
            let mut m = vec![kind];
            m.extend_from_slice(&h);
            let mut body = vec![0u8; usize::from(u16::from_be_bytes([h[1], h[2]])) * 4];
            s.read_exact(&mut body).await.unwrap();
            m.extend(body);
            return m;
        }
        3 => 9,
        other => panic!("unexpected client message {other}"),
    };
    let mut m = vec![kind];
    let mut body = vec![0u8; rest];
    s.read_exact(&mut body).await.unwrap();
    m.extend(body);
    m
}

/// SetPixelFormat, SetEncodings, FramebufferUpdateRequest.
async fn read_setup(s: &mut TcpStream) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    (
        read_client_message(s).await,
        read_client_message(s).await,
        read_client_message(s).await,
    )
}

async fn open_none(s: &mut TcpStream, w: u16, h: u16) {
    s.write_all(b"RFB 003.008\n").await.unwrap();
    let mut v = [0u8; 12];
    s.read_exact(&mut v).await.unwrap();
    assert_eq!(&v, b"RFB 003.008\n");
    s.write_all(&[1, 1]).await.unwrap();
    assert_eq!(s.read_u8().await.unwrap(), 1);
    s.write_all(&0u32.to_be_bytes()).await.unwrap();
    assert_eq!(s.read_u8().await.unwrap(), 1, "ClientInit shared flag");
    let mut m = vec![];
    m.extend_from_slice(&w.to_be_bytes());
    m.extend_from_slice(&h.to_be_bytes());
    m.extend_from_slice(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]);
    m.extend_from_slice(&6u32.to_be_bytes());
    m.extend_from_slice(b"My Mac");
    s.write_all(&m).await.unwrap();
}

fn rect(x: u16, y: u16, w: u16, h: u16, encoding: i32, body: &[u8]) -> Vec<u8> {
    let mut r = vec![];
    for v in [x, y, w, h] {
        r.extend_from_slice(&v.to_be_bytes());
    }
    r.extend_from_slice(&encoding.to_be_bytes());
    r.extend_from_slice(body);
    r
}

fn update(rects: &[Vec<u8>]) -> Vec<u8> {
    let mut m = vec![0, 0];
    m.extend_from_slice(&(rects.len() as u16).to_be_bytes());
    for r in rects {
        m.extend_from_slice(r);
    }
    m
}

async fn hostile(send: Vec<u8>, w: u16, h: u16) -> (u32, String) {
    hostile_depth(send, w, h, "24").await
}

async fn hostile_depth(send: Vec<u8>, w: u16, h: u16, depth: &str) -> (u32, String) {
    let (port, _server) = mock(move |mut s| async move {
        open_none(&mut s, w, h).await;
        let _ = read_setup(&mut s).await;
        s.write_all(&send).await.unwrap();
        // Drop the socket: any data the session still waits for ends in EOF, so
        // a lying length or truncated body surfaces as an error, never a hang.
    })
    .await;
    let mut rig = connect(port, &[("color-depth", depth)]).await;
    let (status, message) = rig.expect_error().await;
    // The session task must end with an error, not hang or end cleanly.
    // (timeout over a JoinHandle nests: Result<Result<_, JoinError>, Elapsed>.)
    let Rig { session, .. } = rig;
    let outcome = tokio::time::timeout(Duration::from_secs(5), session)
        .await
        .expect("session must end after a hostile update");
    let result = outcome.expect("the session task must not panic");
    assert!(
        result.is_err(),
        "the session must fail, not end cleanly: {result:?}"
    );
    (status, message)
}

const RED: [u8; 3] = [255, 0, 0];
const GREEN: [u8; 3] = [0, 255, 0];
const BLUE: [u8; 3] = [0, 0, 255];
const WHITE: [u8; 3] = [255, 255, 255];
const BLACK: [u8; 3] = [0, 0, 0];

// ---------------------------------------------------------------------------------------------
// Test-only minimal Tight encoder (real wire format, Tight spec §1.7.6.7)
// ---------------------------------------------------------------------------------------------

/// Compact length: 1-3 bytes, the high bit of every byte but the last signalling
/// continuation. The spec's own example: 10000 -> [0x90, 0x4e].
fn compact_len(len: usize) -> Vec<u8> {
    let mut out = vec![];
    if len < 0x80 {
        out.push(len as u8);
    } else if len < 0x4000 {
        out.push((len & 0x7f) as u8 | 0x80);
        out.push(((len >> 7) & 0x7f) as u8);
    } else {
        out.push((len & 0x7f) as u8 | 0x80);
        out.push(((len >> 7) & 0x7f) as u8 | 0x80);
        out.push((len >> 14) as u8);
    }
    out
}

/// One finalized zlib stream, for payloads sent as a single chunk.
fn zlib(data: &[u8]) -> Vec<u8> {
    let mut c = Compress::new(Compression::default(), true);
    let mut out = Vec::with_capacity(data.len() * 2 + 128);
    c.compress_vec(data, &mut out, FlushCompress::Finish)
        .unwrap();
    out
}

/// Basic + CopyFilter body on stream `stream` (bit 6 clear = no filter-id byte).
/// Filtered data raw when smaller than 12 bytes, else compact length + zlib.
fn basic_body(stream: u8, data: &[u8]) -> Vec<u8> {
    let mut body = vec![stream & 3];
    push_filtered(&mut body, data);
    body
}

/// Basic body with an explicit filter-id byte (bit 6 of the compression byte set).
fn basic_filter_body(stream: u8, filter: u8, data: &[u8]) -> Vec<u8> {
    let mut body = vec![0x40 | (stream & 3), filter];
    push_filtered(&mut body, data);
    body
}

fn push_filtered(body: &mut Vec<u8>, data: &[u8]) {
    if data.len() < 12 {
        body.extend_from_slice(data);
    } else {
        let z = zlib(data);
        body.extend(compact_len(z.len()));
        body.extend(z);
    }
}

/// PaletteFilter body: raw palette, then the (already packed) indices as filtered data.
fn basic_palette_body(palette: &[[u8; 3]], indices: &[u8]) -> Vec<u8> {
    let mut body = vec![0x40, 1];
    body.push(palette.len() as u8 - 1);
    for c in palette {
        body.extend_from_slice(c);
    }
    push_filtered(&mut body, indices);
    body
}

/// GradientFilter D bytes: `V - clamp(V_left + V_up - V_upleft, 0, MAX)` stored
/// modulo MAX+1, in raster order. `three` = 32 bpp true colour (TPIXEL bytes are
/// R, G, B directly); otherwise the components are packed into a little-endian
/// pixel via `shift`.
fn gradient_body(
    vals: &[[u16; 3]],
    w: usize,
    h: usize,
    max: [u16; 3],
    shift: [u8; 3],
    three: bool,
) -> Vec<u8> {
    let d = gradient_d(vals, w, h, max, shift, three);
    let mut body = vec![0x40, 2];
    push_filtered(&mut body, &d);
    body
}

fn gradient_d(
    vals: &[[u16; 3]],
    w: usize,
    h: usize,
    max: [u16; 3],
    shift: [u8; 3],
    three: bool,
) -> Vec<u8> {
    let mut d = vec![];
    for y in 0..h {
        for x in 0..w {
            let mut px = [0u16; 3];
            for i in 0..3 {
                let v = vals[y * w + x][i];
                let left = if x > 0 { vals[y * w + x - 1][i] } else { 0 };
                let up = if y > 0 { vals[(y - 1) * w + x][i] } else { 0 };
                let ul = if x > 0 && y > 0 {
                    vals[(y - 1) * w + x - 1][i]
                } else {
                    0
                };
                let p = left.saturating_add(up).saturating_sub(ul).min(max[i]);
                px[i] = ((v as i32 - p as i32).rem_euclid(i32::from(max[i]) + 1)) as u16;
            }
            if three {
                d.extend_from_slice(&[px[0] as u8, px[1] as u8, px[2] as u8]);
            } else {
                let value = u32::from(px[0]) << shift[0]
                    | u32::from(px[1]) << shift[1]
                    | u32::from(px[2]) << shift[2];
                d.extend_from_slice(&value.to_le_bytes()[..2]);
            }
        }
    }
    d
}

/// How many component values would store a wrapped difference (V < P), so the
/// test data provably exercises the modulo path.
fn gradient_wraps(vals: &[[u16; 3]], w: usize, h: usize, max: [u16; 3]) -> usize {
    let mut n = 0;
    for y in 0..h {
        for x in 0..w {
            for i in 0..3 {
                let left = if x > 0 { vals[y * w + x - 1][i] } else { 0 };
                let up = if y > 0 { vals[(y - 1) * w + x][i] } else { 0 };
                let ul = if x > 0 && y > 0 {
                    vals[(y - 1) * w + x - 1][i]
                } else {
                    0
                };
                let p = left.saturating_add(up).saturating_sub(ul).min(max[i]);
                if vals[y * w + x][i] < p {
                    n += 1;
                }
            }
        }
    }
    n
}

/// JpegCompression body: compression byte, compact length, a complete JFIF stream.
fn jpeg_body(rgba: &[u8], w: u16, h: u16, ctrl: u8) -> Vec<u8> {
    let mut jpeg = vec![];
    jpeg_encoder::Encoder::new(&mut jpeg, 90)
        .encode(rgba, w, h, jpeg_encoder::ColorType::Rgba)
        .unwrap();
    let mut body = vec![ctrl];
    body.extend(compact_len(jpeg.len()));
    body.extend(jpeg);
    body
}

// ---------------------------------------------------------------------------------------------
// Fill
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn tight_fill_paints_a_solid_tpixel() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 8, 4).await;
        let (_, encodings, _) = read_setup(&mut s).await;
        assert_eq!(encodings[0], 2);
        assert_eq!(&encodings[4..8], &7i32.to_be_bytes(), "Tight preferred");
        // A full fill, then a 0x0 fill (must still consume its TPIXEL to keep the
        // stream in sync), then a 1x1 fill over the corner.
        let u = update(&[
            rect(0, 0, 8, 4, 7, &[0x80, RED[0], RED[1], RED[2]]),
            rect(0, 0, 0, 0, 7, &[0x80, BLUE[0], BLUE[1], BLUE[2]]),
            rect(7, 3, 1, 1, 7, &[0x80, BLUE[0], BLUE[1], BLUE[2]]),
        ]);
        s.write_all(&u).await.unwrap();
        let _ = s.read_u8().await;
    })
    .await;
    let mut rig = connect(port, &[]).await;
    let mut saw_img = false;
    for _ in 0..40 {
        let seen = rig.pump(100).await;
        saw_img |= seen.iter().any(|i| i.opcode == "img");
        if rig.pixel(0, 0) == RED && rig.pixel(7, 3) == BLUE {
            break;
        }
    }
    assert!(saw_img, "a Tight fill must reach the client as an img");
    assert_eq!(rig.pixel(0, 0), RED);
    assert_eq!(rig.pixel(7, 0), RED);
    assert_eq!(rig.pixel(0, 3), RED);
    assert_eq!(
        rig.pixel(7, 3),
        BLUE,
        "the 0x0 fill must not desync the stream"
    );
    assert_eq!(rig.replay.size(0), (8, 4));
    server.await.unwrap();
}

// ---------------------------------------------------------------------------------------------
// Basic + CopyFilter: raw and compressed
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn tight_basic_copy_raw_and_compressed() {
    let mut small = vec![];
    small.extend_from_slice(&RED);
    small.extend_from_slice(&BLUE);
    let mut checker = vec![];
    for y in 0..8u8 {
        for x in 0..8u8 {
            checker.extend_from_slice(if (x + y) % 2 == 0 { &RED } else { &BLUE });
        }
    }
    let mut two_rows = vec![];
    two_rows.extend_from_slice(&GREEN);
    two_rows.extend_from_slice(&GREEN);
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, 16, 16).await;
        let _ = read_setup(&mut s).await;
        let u = update(&[
            // 2x1 = 6 filtered bytes < 12: raw, no length prefix.
            rect(0, 0, 2, 1, 7, &basic_body(0, &small)),
            // 8x8 = 192 filtered bytes: compact length + zlib.
            rect(2, 0, 8, 8, 7, &basic_body(0, &checker)),
            // Explicit filter id 0 (bit 6 set), small: raw.
            rect(10, 0, 1, 2, 7, &basic_filter_body(0, 0, &two_rows)),
        ]);
        s.write_all(&u).await.unwrap();
        let _ = s.read_u8().await;
    })
    .await;
    let mut rig = connect(port, &[]).await;
    rig.pump_until("copy pixels", |r| {
        r.pixel(0, 0) == RED
            && r.pixel(1, 0) == BLUE
            && r.pixel(9, 7) == RED
            && r.pixel(10, 1) == GREEN
    })
    .await;
    assert_eq!(rig.pixel(0, 0), RED);
    assert_eq!(rig.pixel(1, 0), BLUE);
    for y in 0..8usize {
        for x in 0..8usize {
            assert_eq!(
                rig.pixel(2 + x, y),
                if (x + y) % 2 == 0 { RED } else { BLUE },
                "checker ({x}, {y})"
            );
        }
    }
    assert_eq!(rig.pixel(10, 0), GREEN);
    assert_eq!(rig.pixel(10, 1), GREEN);
    server.await.unwrap();
}

// ---------------------------------------------------------------------------------------------
// Basic: persistent zlib streams, reset bits, NOTE1
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn tight_zlib_streams_are_persistent_and_reset_on_demand() {
    let mut c0 = Compress::new(Compression::fast(), true);
    let mut c2 = Compress::new(Compression::fast(), true);
    let mut d1 = vec![];
    for y in 0..4u8 {
        for x in 0..4u8 {
            d1.extend_from_slice(if (x + y) % 2 == 0 { &RED } else { &BLUE });
        }
    }
    let mut d2 = vec![];
    for _ in 0..16 {
        d2.extend_from_slice(&GREEN);
    }
    let mut d3 = vec![];
    for _ in 0..16 {
        d3.extend_from_slice(&WHITE);
    }
    let mut d4 = vec![];
    for y in 0..4u8 {
        for x in 0..4u8 {
            d4.extend_from_slice(if (x + y) % 2 == 0 { &WHITE } else { &BLACK });
        }
    }
    let mut ch1 = Vec::with_capacity(256);
    c0.compress_vec(&d1, &mut ch1, FlushCompress::Sync).unwrap();
    // The second chunk continues the same stream (no reset).
    let mut ch2 = Vec::with_capacity(256);
    c0.compress_vec(&d2, &mut ch2, FlushCompress::Sync).unwrap();
    // Reset both sides, then a fresh chunk on stream 0.
    c0.reset();
    let mut ch3 = Vec::with_capacity(256);
    c0.compress_vec(&d3, &mut ch3, FlushCompress::Sync).unwrap();
    // An independent stream 2, to prove streams do not share state.
    let mut ch4 = Vec::with_capacity(256);
    c2.compress_vec(&d4, &mut ch4, FlushCompress::Sync).unwrap();

    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, 16, 16).await;
        let _ = read_setup(&mut s).await;
        let u = update(&[
            // Stream 0, chunk 1.
            rect(0, 0, 4, 4, 7, &{
                let mut b = vec![0u8];
                b.extend(compact_len(ch1.len()));
                b.extend(ch1.iter());
                b
            }),
            rect(4, 0, 4, 4, 7, &{
                let mut b = vec![0u8];
                b.extend(compact_len(ch2.len()));
                b.extend(ch2.iter());
                b
            }),
            // Fill with the reset bit set: NOTE1 says Fill resets the streams too.
            rect(8, 0, 4, 4, 7, &[0x81, BLUE[0], BLUE[1], BLUE[2]]),
            // Stream 0 again: decodes only if the fill's reset bit took effect.
            rect(12, 0, 4, 4, 7, &{
                let mut b = vec![0u8];
                b.extend(compact_len(ch3.len()));
                b.extend(ch3.iter());
                b
            }),
            // Stream 2: independent state.
            rect(0, 4, 4, 4, 7, &{
                let mut b = vec![0x20];
                b.extend(compact_len(ch4.len()));
                b.extend(ch4.iter());
                b
            }),
        ]);
        s.write_all(&u).await.unwrap();
        let _ = s.read_u8().await;
    })
    .await;
    let mut rig = connect(port, &[]).await;
    rig.pump_until("persistent stream pixels", |r| {
        r.pixel(12, 0) == WHITE && r.pixel(0, 4) == WHITE && r.pixel(4, 0) == GREEN
    })
    .await;
    for y in 0..4usize {
        for x in 0..4usize {
            assert_eq!(
                rig.pixel(x, y),
                if (x + y) % 2 == 0 { RED } else { BLUE },
                "chunk 1 ({x}, {y})"
            );
        }
    }
    for y in 0..4usize {
        for x in 0..4usize {
            assert_eq!(rig.pixel(4 + x, y), GREEN, "chunk 2 continues ({x}, {y})");
            assert_eq!(rig.pixel(12 + x, y), WHITE, "after reset ({x}, {y})");
            assert_eq!(
                rig.pixel(x, 4 + y),
                if (x + y) % 2 == 0 { WHITE } else { BLACK },
                "stream 2 ({x}, {y})"
            );
        }
    }
    server.await.unwrap();
}

// ---------------------------------------------------------------------------------------------
// Basic + PaletteFilter
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn tight_palette_one_bit_and_eight_bit_indices() {
    // 5x2 with two colours: one bit per pixel, rows padded to a byte boundary.
    // The padding bits are set to 1 to prove the decoder ignores them.
    let palette2 = [RED, BLUE];
    let indices2 = [0b1010_1111u8, 0b0101_0000];
    // 16x8 with five colours: eight bits per pixel, zlib compressed.
    let palette5 = [RED, GREEN, BLUE, WHITE, [123, 45, 67]];
    let mut indices8 = vec![];
    for y in 0..8u8 {
        for x in 0..16u8 {
            indices8.push((x + y) % 5);
        }
    }
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, 16, 16).await;
        let _ = read_setup(&mut s).await;
        let u = update(&[
            rect(0, 0, 5, 2, 7, &basic_palette_body(&palette2, &indices2)),
            rect(0, 2, 16, 8, 7, &basic_palette_body(&palette5, &indices8)),
        ]);
        s.write_all(&u).await.unwrap();
        let _ = s.read_u8().await;
    })
    .await;
    let mut rig = connect(port, &[]).await;
    rig.pump_until("palette pixels", |r| {
        r.pixel(4, 2) == palette5[4] && r.pixel(15, 9) == palette5[(15 + 7) % 5]
    })
    .await;
    // Row 0 of the 1-bit rect: bit 7 is the leftmost pixel.
    let row0 = [BLUE, RED, BLUE, RED, BLUE];
    for (x, want) in row0.iter().enumerate() {
        assert_eq!(rig.pixel(x, 0), *want, "1-bit row 0 ({x})");
    }
    let row1 = [RED, BLUE, RED, BLUE, RED];
    for (x, want) in row1.iter().enumerate() {
        assert_eq!(rig.pixel(x, 1), *want, "1-bit row 1 ({x})");
    }
    for y in 0..8usize {
        for x in 0..16usize {
            assert_eq!(
                rig.pixel(x, 2 + y),
                palette5[(x + y) % 5],
                "8-bit palette ({x}, {y})"
            );
        }
    }
    server.await.unwrap();
}

#[tokio::test]
async fn tight_palette_malformed_is_refused() {
    // A palette with n-1 = 0 (a single colour) is invalid.
    let (status, message) = hostile(update(&[rect(0, 0, 8, 8, 7, &[0x40, 1, 0])]), 8, 8).await;
    assert_eq!(status, 0x0203, "{message}");
    // An index beyond the palette.
    let indices = vec![5u8; 64];
    let (status, message) = hostile(
        update(&[rect(
            0,
            0,
            8,
            8,
            7,
            &basic_palette_body(&[RED, GREEN, BLUE], &indices),
        )]),
        8,
        8,
    )
    .await;
    assert_eq!(status, 0x0203, "{message}");
}

// ---------------------------------------------------------------------------------------------
// Basic + GradientFilter
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn tight_gradient_reconstructs_the_raster_exactly() {
    // A 2x1 rect whose second pixel stores a wrapped difference (V < P).
    let small_vals: Vec<[u16; 3]> = vec![[200, 10, 30], [100, 200, 5]];
    // An 8x8 source image with plenty of wraps.
    let (w, h) = (8usize, 8usize);
    let vals: Vec<[u16; 3]> = (0..h)
        .flat_map(|y| {
            (0..w).map(move |x| {
                [
                    (((x + 1) * (y + 1) * 37 + 53) % 256) as u16,
                    (((x + 3) * (y + 2) * 61 + 17) % 256) as u16,
                    (((x + 5) * (y + 4) * 97 + 29) % 256) as u16,
                ]
            })
        })
        .collect();
    let max = [255u16, 255, 255];
    let shift = [16u8, 8, 0];
    assert!(
        gradient_wraps(&vals, w, h, max) > 0,
        "test data must exercise the modulo path"
    );
    let small_body = gradient_body(&small_vals, 2, 1, max, shift, true);
    let big_body = gradient_body(&vals, w, h, max, shift, true);
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, 16, 16).await;
        let _ = read_setup(&mut s).await;
        let u = update(&[
            rect(0, 0, 2, 1, 7, &small_body),
            rect(2, 0, 8, 8, 7, &big_body),
        ]);
        s.write_all(&u).await.unwrap();
        let _ = s.read_u8().await;
    })
    .await;
    let mut rig = connect(port, &[]).await;
    let last = vals[h * w - 1];
    rig.pump_until("gradient pixels", move |r| {
        r.pixel(9, 7) == [last[0] as u8, last[1] as u8, last[2] as u8]
    })
    .await;
    for (i, v) in small_vals.iter().enumerate() {
        assert_eq!(
            rig.pixel(i, 0),
            [v[0] as u8, v[1] as u8, v[2] as u8],
            "2x1 gradient ({i})"
        );
    }
    for y in 0..h {
        for x in 0..w {
            let v = &vals[y * w + x];
            assert_eq!(
                rig.pixel(2 + x, y),
                [v[0] as u8, v[1] as u8, v[2] as u8],
                "8x8 gradient ({x}, {y})"
            );
        }
    }
    server.await.unwrap();
}

#[tokio::test]
async fn tight_gradient_16bpp_packed_pixels() {
    // color-depth 16 -> rgb565: max [31, 63, 31], shift [11, 5, 0], TPIXEL = pixel.
    let (w, h) = (8usize, 8usize);
    let vals: Vec<[u16; 3]> = (0..h)
        .flat_map(|y| {
            (0..w).map(move |x| {
                [
                    ((x * 5 + y * 3) % 32) as u16,
                    ((x * 7 + y * 11) % 64) as u16,
                    ((x * 13 + y * 17) % 32) as u16,
                ]
            })
        })
        .collect();
    let fmt = PixelFormat::rgb565(false);
    let body = gradient_body(&vals, w, h, fmt.max, fmt.shift, false);
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, 16, 16).await;
        let _ = read_setup(&mut s).await;
        let u = update(&[rect(0, 0, 8, 8, 7, &body)]);
        s.write_all(&u).await.unwrap();
        let _ = s.read_u8().await;
    })
    .await;
    let mut rig = connect(port, &[("color-depth", "16")]).await;
    rig.pump_until("16bpp gradient", |r| r.pixel(7, 7) != [0, 0, 0])
        .await;
    for y in 0..h {
        for x in 0..w {
            let v = &vals[y * w + x];
            let packed = u32::from(v[0]) << 11 | u32::from(v[1]) << 5 | u32::from(v[2]);
            let expected = fmt.to_rgba(packed);
            assert_eq!(
                rig.pixel(x, y),
                [expected[0], expected[1], expected[2]],
                "rgb565 gradient ({x}, {y})"
            );
        }
    }
    server.await.unwrap();
}

// ---------------------------------------------------------------------------------------------
// JpegCompression
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn tight_jpeg_round_trip_and_note1_reset() {
    // A smooth 16x12 source; JPEG is lossy, so compare within a tolerance.
    let (w, h) = (16u16, 12u16);
    let mut rgba = vec![];
    for y in 0..h as usize {
        for x in 0..w as usize {
            rgba.extend_from_slice(&[(x * 16) as u8, (y * 21) as u8, ((x + y) * 8) as u8, 255]);
        }
    }
    let mut d1 = vec![];
    for _ in 0..16 {
        d1.extend_from_slice(&RED);
    }
    let mut d2 = vec![];
    for _ in 0..16 {
        d2.extend_from_slice(&GREEN);
    }
    let mut c = Compress::new(Compression::fast(), true);
    let mut ch1 = Vec::with_capacity(256);
    c.compress_vec(&d1, &mut ch1, FlushCompress::Sync).unwrap();
    // Reset both sides so the rectangle after the JPEG must see a fresh stream.
    c.reset();
    let mut ch2 = Vec::with_capacity(256);
    c.compress_vec(&d2, &mut ch2, FlushCompress::Sync).unwrap();

    let jpeg = jpeg_body(&rgba, w, h, 0x91);
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, 24, 16).await;
        let _ = read_setup(&mut s).await;
        let u = update(&[
            // Prime stream 0 so the JPEG's reset bit has something to reset.
            rect(0, 0, 4, 4, 7, &{
                let mut b = vec![0u8];
                b.extend(compact_len(ch1.len()));
                b.extend(ch1.iter());
                b
            }),
            // JPEG with the reset bit set (NOTE1: JPEG resets the streams too).
            rect(4, 0, w, h, 7, &jpeg),
            // Stream 0 again: decodes only if the JPEG's reset bit took effect.
            rect(0, 4, 4, 4, 7, &{
                let mut b = vec![0u8];
                b.extend(compact_len(ch2.len()));
                b.extend(ch2.iter());
                b
            }),
        ]);
        s.write_all(&u).await.unwrap();
        let _ = s.read_u8().await;
    })
    .await;
    let mut rig = connect(port, &[]).await;
    rig.pump_until("jpeg pixels", |r| r.pixel(19, 11) != [0, 0, 0])
        .await;
    // The post-reset rectangle proves NOTE1 for JPEG.
    for y in 0..4usize {
        for x in 0..4usize {
            assert_eq!(rig.pixel(x, 4 + y), GREEN, "after JPEG reset ({x}, {y})");
        }
    }
    let mut worst = 0u8;
    for y in 0..h as usize {
        for x in 0..w as usize {
            let p = rig.pixel(4 + x, y);
            let o = (y * w as usize + x) * 4;
            let src = [rgba[o], rgba[o + 1], rgba[o + 2]];
            for c in 0..3 {
                worst = worst.max(p[c].abs_diff(src[c]));
            }
        }
    }
    assert!(worst <= 24, "JPEG lossy tolerance exceeded: {worst}");
    server.await.unwrap();
}

// ---------------------------------------------------------------------------------------------
// Hostile input
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn tight_hostile_rectangles_are_refused() {
    // Compression-control bytes with a top nibble of 0xA-0xF are invalid.
    for ctrl in [0xA0u8, 0xC0, 0xE0, 0xFF] {
        let (status, message) = hostile(update(&[rect(0, 0, 4, 4, 7, &[ctrl])]), 8, 8).await;
        assert_eq!(status, 0x0203, "ctrl {ctrl:#04x}: {message}");
    }
    // Filter id 3 is not valid.
    let (status, message) = hostile(update(&[rect(0, 0, 4, 4, 7, &[0x40, 3])]), 8, 8).await;
    assert_eq!(status, 0x0203, "{message}");
    // A zlib stream that inflates to less than the filtered size (8x8x3 = 192).
    let z = zlib(&[7u8; 50]);
    let (status, message) = hostile(
        update(&[rect(0, 0, 8, 8, 7, &{
            let mut b = vec![0u8];
            b.extend(compact_len(z.len()));
            b.extend(z.iter());
            b
        })]),
        8,
        8,
    )
    .await;
    assert_eq!(status, 0x0203, "{message}");
    // Garbage that is not zlib at all (declared length matches the payload, so
    // the failure must come from the zlib decoder itself, not from truncation).
    let (status, message) = hostile(
        update(&[rect(0, 0, 8, 8, 7, &{
            let mut b = vec![0u8];
            b.extend(compact_len(8));
            b.extend_from_slice(b"notzlib!");
            b
        })]),
        8,
        8,
    )
    .await;
    assert_eq!(status, 0x0203, "{message}");
    // Truncated raw data: a 2x1 rect expects 6 bytes, only 3 arrive.
    let (status, message) = hostile(update(&[rect(0, 0, 2, 1, 7, &[0x00, 255, 0, 0])]), 8, 8).await;
    assert_eq!(
        status, 0x0208,
        "truncation must surface as lost, not protocol: {message}"
    );
    // A JPEG whose dimensions do not match the rectangle.
    let mut small_rgba = vec![];
    for _ in 0..16 {
        small_rgba.extend_from_slice(&[10, 20, 30, 255]);
    }
    let (status, message) = hostile(
        update(&[rect(0, 0, 8, 8, 7, &jpeg_body(&small_rgba, 4, 4, 0x90))]),
        8,
        8,
    )
    .await;
    assert_eq!(status, 0x0203, "{message}");
    // A rectangle claiming "JPEG" that is not JPEG.
    let (status, message) = hostile(
        update(&[rect(0, 0, 8, 8, 7, &{
            let mut b = vec![0x90];
            b.extend(compact_len(7));
            b.extend_from_slice(b"notjpeg");
            b
        })]),
        8,
        8,
    )
    .await;
    assert_eq!(status, 0x0203, "{message}");
    // A huge compact length (2^22-1) with no data: fails fast, no huge allocation.
    let (status, message) = hostile(
        update(&[rect(0, 0, 8, 8, 7, &[0x90, 0xFF, 0xFF, 0xFF])]),
        8,
        8,
    )
    .await;
    assert_eq!(status, 0x0208, "{message}");
    let (status, message) = hostile(
        update(&[rect(0, 0, 8, 8, 7, &[0x00, 0xFF, 0xFF, 0xFF])]),
        8,
        8,
    )
    .await;
    assert_eq!(status, 0x0208, "{message}");
}

#[tokio::test]
async fn tight_gradient_at_8bpp_is_refused() {
    // GradientFilter needs 16 or 32 bits per pixel; bgr233 (8 bpp) is refused
    // before any pixel data is read.
    let (status, message) =
        hostile_depth(update(&[rect(0, 0, 4, 4, 7, &[0x40, 2])]), 8, 8, "8").await;
    assert_eq!(status, 0x0203, "{message}");
}
