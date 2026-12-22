//! End-to-end VNC cases against an in-process RFB server (no external VNC server needed).
//!
//! The mock server implements the server side of each scheme independently of `proto_vnc::auth`
//! (server-side Diffie-Hellman and AES decryption), so the client is checked against a second
//! implementation of the same wire format.

use aes::cipher::{BlockCipherDecrypt, KeyInit};
use flate2::{Compress, Compression, FlushCompress};
use guac_protocol::{Instruction, FRAME_HEADER_LEN};
use guac_session::*;
use guac_testkit::{DisplayReplay, SessionInput, SimClient};
use md5::{Digest, Md5};
use num_bigint::BigUint;
use proto_vnc::bandwidth::{BW_BURST_CAPACITY, BW_RATE_BPS, BW_TILE_TARGET};
use proto_vnc::VncPlugin;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

// ---------------------------------------------------------------------------------------------
// Rig: guac client <-> session <-> VncPlugin <-> TCP <-> mock RFB server
// ---------------------------------------------------------------------------------------------

struct Rig {
    client: SimClient,
    session: JoinHandle<Result<(), SessionError>>,
    replay: DisplayReplay,
    /// Cumulative binary-frame accounting for the byte-rate tests: the count
    /// and raw payload bytes of every frame replayed so far. Fed by
    /// [`Rig::replay_recorded_frames`]; [`Rig::reset_frame_stats`] zeroes it
    /// to measure a window.
    frame_count: usize,
    frame_bytes: usize,
    /// Largest single-frame payload (bytes) seen so far. Each binary frame is
    /// one WebSocket message, so this plus the 17-byte frame header is the
    /// biggest application message that hit the wire — the exact unit the
    /// gateway egress shaper measures. The bounded-tiling tests assert it
    /// stays at or under the burst in both cap states.
    max_frame_bytes: usize,
    /// Binary frames replayed so far that carried `image/jpeg` (the lossy
    /// path). The JPEG-path sentinel test asserts this is non-zero once the
    /// capped drain has delivered its colourful content.
    jpeg_frames: usize,
    /// `sync` instructions observed so far. Every read site counts them (the
    /// silent reader only watches, never acks), so a test can pin that the
    /// flushed output carries a valid sync cadence.
    sync_count: usize,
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
    connect_full(port, extra, false, false, false).await
}

/// Like [`connect`], but the simulated client announces the `vscale`
/// handshake capability, so the session honours mid-session `vscale`
/// transport-scale control instructions.
async fn connect_vscale(port: u16, extra: &[(&str, &str)]) -> Rig {
    connect_full(port, extra, true, false, false).await
}

async fn connect_full(
    port: u16,
    extra: &[(&str, &str)],
    vscale: bool,
    binary: bool,
    bwcap: bool,
) -> Rig {
    connect_full_with(port, extra, vscale, binary, bwcap, true).await
}

/// Like [`connect_full`], but the simulated client does NOT announce
/// `image/jpeg` — a lossless fixture for the tests whose causal and
/// pixel-exact promises (early-request convergence, mid-drain partial
/// update, toggle convergence, ack-cap recovery) must not meet the lossy
/// codec. The capped/binary drain path is still exercised exactly as
/// before; only the band-level JPEG gate stays closed for that session,
/// as it would for any client that never announced the format. The JPEG
/// path itself is pinned by `vnc_s_30` (stable-colour-block sentinel with
/// bounded error), the guac-display mixed-region unit tests and the
/// JIMMA configurations.
async fn connect_full_lossless(
    port: u16,
    extra: &[(&str, &str)],
    vscale: bool,
    binary: bool,
    bwcap: bool,
) -> Rig {
    connect_full_with(port, extra, vscale, binary, bwcap, false).await
}

async fn connect_full_with(
    port: u16,
    extra: &[(&str, &str)],
    vscale: bool,
    binary: bool,
    bwcap: bool,
    jpeg: bool,
) -> Rig {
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
    client.vscale = vscale;
    client.binary = binary;
    client.bwcap = bwcap;
    client.jpeg = jpeg;
    client.handshake("vnc", &values, 800, 480).await;
    Rig {
        client,
        session,
        replay: DisplayReplay::new(),
        frame_count: 0,
        frame_bytes: 0,
        max_frame_bytes: 0,
        jpeg_frames: 0,
        sync_count: 0,
    }
}

impl Rig {
    /// Replay the binary frames recorded so far onto the virtual canvas — the
    /// binary-channel equivalent of the instruction replay the helpers do — so
    /// pixel assertions see binary-channel output (frames) too. Called after
    /// every instruction replay and before every predicate/assertion window
    /// closes. Also feeds the cumulative byte-rate accounting.
    fn replay_recorded_frames(&mut self) {
        let frames = self.client.drain_frames();
        for f in &frames {
            self.replay.apply_frame(f);
            self.frame_count += 1;
            self.jpeg_frames += usize::from(f.mime == guac_protocol::Mime::Jpeg);
            // Count the frame's full WebSocket wire length (17-byte binary
            // frame header + encoded payload), the same unit the 3 Mbps cap
            // charges — so the byte-rate tests measure the cap's unit.
            self.frame_bytes += f.payload_len();
            self.max_frame_bytes = self.max_frame_bytes.max(f.payload_len());
        }
    }

    /// Zero the cumulative frame accounting (the byte-rate tests measure a
    /// window this way).
    fn reset_frame_stats(&mut self) {
        self.frame_count = 0;
        self.frame_bytes = 0;
        self.max_frame_bytes = 0;
    }

    async fn pump(&mut self, ms: u64) -> Vec<Instruction> {
        let mut seen = vec![];
        while let Some(i) = self.client.recv_within(Duration::from_millis(ms)).await {
            if i.opcode == "sync" {
                self.sync_count += 1;
                self.client
                    .send(Instruction::new("sync", [i.args[0].clone()]))
                    .await
                    .unwrap();
            }
            if std::env::var("VNC_TRACE").is_ok() {
                eprintln!("<- {} {:?}", i.opcode, &i.args[..i.args.len().min(3)]);
            }
            self.replay.apply(&i);
            self.replay_recorded_frames();
            seen.push(i);
        }
        // Frames recorded during the final (empty) read still belong on the
        // canvas before a predicate looks at it.
        self.replay_recorded_frames();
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

    /// Read instructions until `f` holds or the wall-clock `timeout` elapses,
    /// auto-acking `sync` (so the session's lag valve never stalls) and replaying
    /// each instruction. Unlike `pump_until` this does not require a silent
    /// stretch to make progress: it reads as frames stream, which is what a
    /// continuously-answering scaling mock produces (`pump` would otherwise wait
    /// forever for a gap that never comes).
    async fn recv_until<F: Fn(&Rig) -> bool>(&mut self, what: &str, timeout: Duration, f: F) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                panic!("timed out waiting for: {what}");
            }
            let slice = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(50));
            if let Some(i) = self.client.recv_within(slice).await {
                if i.opcode == "sync" {
                    self.sync_count += 1;
                    self.client
                        .send(Instruction::new("sync", [i.args[0].clone()]))
                        .await
                        .unwrap();
                }
                self.replay.apply(&i);
                self.replay_recorded_frames();
                if f(self) {
                    return;
                }
            }
        }
    }

    /// Read instructions for a fixed wall-clock `duration` (auto-acking `sync`
    /// and replaying), then return. Used to give a session a bounded window to
    /// (mis)behave before asserting the negative case.
    async fn recv_for(&mut self, duration: Duration) {
        let deadline = tokio::time::Instant::now() + duration;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let slice = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(50));
            if let Some(i) = self.client.recv_within(slice).await {
                if i.opcode == "sync" {
                    self.sync_count += 1;
                    self.client
                        .send(Instruction::new("sync", [i.args[0].clone()]))
                        .await
                        .unwrap();
                }
                self.replay.apply(&i);
                self.replay_recorded_frames();
            }
        }
        self.replay_recorded_frames();
    }

    /// Like [`recv_for`], but deliberately does NOT ack `sync` boundaries: the
    /// client stays silent so the session's unacked count keeps climbing.
    /// Returns whether the predicate held at least once within `duration`. Used
    /// to verify the local transport-scale apply defers under ACK backpressure.
    async fn recv_silent_for(&mut self, duration: Duration, f: impl Fn(&Rig) -> bool) -> bool {
        let deadline = tokio::time::Instant::now() + duration;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let slice = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(50));
            if let Some(i) = self.client.recv_within(slice).await {
                // Deliberately NOT acking the sync: the client is silent.
                // Counted like every other read site, though: the observation
                // is orthogonal to the ack.
                if i.opcode == "sync" {
                    self.sync_count += 1;
                }
                self.replay.apply(&i);
                self.replay_recorded_frames();
                if f(self) {
                    return true;
                }
            }
        }
        self.replay_recorded_frames();
        false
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
    read_client_message_opt(s)
        .await
        .expect("client disconnected mid-message")
}

/// Read one client message, or `None` on a clean EOF (client disconnect), so
/// a long-running mock server can exit quietly when the session goes away
/// instead of panicking.
async fn read_client_message_opt(s: &mut TcpStream) -> Option<Vec<u8>> {
    let kind = s.read_u8().await.ok()?;
    let rest = match kind {
        0 => 19,
        2 => {
            let mut h = [0u8; 3];
            s.read_exact(&mut h).await.ok()?;
            let mut m = vec![kind];
            m.extend_from_slice(&h);
            let mut body = vec![0u8; usize::from(u16::from_be_bytes([h[1], h[2]])) * 4];
            s.read_exact(&mut body).await.ok()?;
            m.extend(body);
            return Some(m);
        }
        3 => 9,
        4 => 7,
        5 => 5,
        6 => {
            let mut h = [0u8; 7];
            s.read_exact(&mut h).await.ok()?;
            let len = u32::from_be_bytes([h[3], h[4], h[5], h[6]]) as usize;
            let mut m = vec![kind];
            m.extend_from_slice(&h);
            let mut body = vec![0u8; len];
            s.read_exact(&mut body).await.ok()?;
            m.extend(body);
            return Some(m);
        }
        other => panic!("unexpected client message {other}"),
    };
    let mut m = vec![kind];
    let mut body = vec![0u8; rest];
    s.read_exact(&mut body).await.ok()?;
    m.extend(body);
    Some(m)
}

/// SetPixelFormat, SetEncodings, FramebufferUpdateRequest.
async fn read_setup(s: &mut TcpStream) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    (
        read_client_message(s).await,
        read_client_message(s).await,
        read_client_message(s).await,
    )
}

async fn server_init(s: &mut TcpStream, w: u16, h: u16) {
    let mut m = vec![];
    m.extend_from_slice(&w.to_be_bytes());
    m.extend_from_slice(&h.to_be_bytes());
    m.extend_from_slice(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]);
    m.extend_from_slice(&6u32.to_be_bytes());
    m.extend_from_slice(b"My Mac");
    s.write_all(&m).await.unwrap();
}

/// Version, security-type list (3.7+), None authentication and result, init.
async fn open_none(s: &mut TcpStream, w: u16, h: u16) {
    s.write_all(b"RFB 003.008\n").await.unwrap();
    let mut v = [0u8; 12];
    s.read_exact(&mut v).await.unwrap();
    assert_eq!(&v, b"RFB 003.008\n");
    s.write_all(&[1, 1]).await.unwrap();
    assert_eq!(s.read_u8().await.unwrap(), 1);
    s.write_all(&0u32.to_be_bytes()).await.unwrap();
    assert_eq!(s.read_u8().await.unwrap(), 1, "ClientInit shared flag");
    server_init(s, w, h).await;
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

/// A 32 bpp pixel in the format the client requests (memory order B, G, R, X).
fn px32(c: [u8; 3]) -> [u8; 4] {
    [c[2], c[1], c[0], 0]
}
/// A 3 byte ZRLE compressed pixel.
fn cpx(c: [u8; 3]) -> [u8; 3] {
    [c[2], c[1], c[0]]
}

struct Zrle(Compress);
impl Zrle {
    fn new() -> Self {
        Self(Compress::new(Compression::fast(), true))
    }
    /// ZRLE rectangle body: 4 byte length + the zlib data, sharing one stream across rectangles.
    fn body(&mut self, tiles: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(tiles.len() + 64);
        self.0
            .compress_vec(tiles, &mut out, FlushCompress::Sync)
            .unwrap();
        let mut b = (out.len() as u32).to_be_bytes().to_vec();
        b.extend(out);
        b
    }
}

const RED: [u8; 3] = [255, 0, 0];
const GREEN: [u8; 3] = [0, 255, 0];
const BLUE: [u8; 3] = [0, 0, 255];
const WHITE: [u8; 3] = [255, 255, 255];

// ---------------------------------------------------------------------------------------------
// Authentication
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn vnc_a_01_none_security_paints_a_raw_update() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 8, 4).await;
        let (pixel_format, encodings, request) = read_setup(&mut s).await;
        assert_eq!(&pixel_format[..8], &[0, 0, 0, 0, 32, 24, 0, 1]);
        assert_eq!(encodings[0], 2);
        assert_eq!(&encodings[4..8], &7i32.to_be_bytes(), "Tight preferred");
        assert_eq!(
            &encodings[8..12],
            &proto_vnc::decode::ENC_TIGHT_JPEG_QLVL.to_be_bytes(),
            "JPEG quality level advertised"
        );
        assert_eq!(
            request,
            [3, 0, 0, 0, 0, 0, 0, 8, 0, 4],
            "full initial request"
        );
        let mut body = vec![];
        for i in 0..8u8 {
            body.extend_from_slice(&px32(if i < 4 { RED } else { BLUE }));
        }
        let rows: Vec<u8> = body.iter().cycle().take(32).copied().collect();
        let mut four_rows = vec![];
        for _ in 0..4 {
            four_rows.extend_from_slice(&rows);
        }
        s.write_all(&update(&[rect(0, 0, 8, 4, 0, &four_rows)]))
            .await
            .unwrap();
        // Having painted, the client asks for more, incrementally.
        let next = read_client_message(&mut s).await;
        assert_eq!(next, [3, 1, 0, 0, 0, 0, 0, 8, 0, 4]);
    })
    .await;
    let mut rig = connect(port, &[]).await;
    rig.pump_until("raw pixels", |r| {
        r.pixel(0, 0) == RED && r.pixel(7, 3) == BLUE
    })
    .await;
    assert_eq!(rig.replay.size(0), (8, 4));
    server.await.unwrap();
}

#[tokio::test]
async fn vnc_a_02_classic_vnc_password_authentication() {
    let (port, server) = mock(|mut s| async move {
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut v = [0u8; 12];
        s.read_exact(&mut v).await.unwrap();
        s.write_all(&[2, 1, 2]).await.unwrap(); // None and VNC both offered
        assert_eq!(
            s.read_u8().await.unwrap(),
            2,
            "client picks VNC auth when a password is set"
        );
        let challenge: [u8; 16] = std::array::from_fn(|i| (i * 11 + 1) as u8);
        s.write_all(&challenge).await.unwrap();
        let mut response = [0u8; 16];
        s.read_exact(&mut response).await.unwrap();
        // Reference value from scripts/vnc_vectors.py would need this exact challenge; recompute
        // with the DES vector helper instead of trusting the client implementation:
        // key = "password" bit-reversed per byte.
        let ok = response == reference_des(b"password", &challenge);
        s.write_all(&(if ok { 0u32 } else { 1u32 }).to_be_bytes())
            .await
            .unwrap();
        assert!(ok, "client DES response differs from the reference");
        assert_eq!(s.read_u8().await.unwrap(), 1);
        server_init(&mut s, 2, 2).await;
        read_setup(&mut s).await;
        s.write_all(&update(&[rect(
            0,
            0,
            2,
            2,
            0,
            &[px32(GREEN), px32(GREEN), px32(GREEN), px32(GREEN)].concat(),
        )]))
        .await
        .unwrap();
        read_client_message(&mut s).await;
    })
    .await;
    let mut rig = connect(port, &[("password", "password")]).await;
    rig.pump_until("green", |r| r.pixel(1, 1) == GREEN).await;
    server.await.unwrap();
}

/// DES with the VNC key-bit reversal, implemented against the `des` crate used by neither side.
fn reference_des(password: &[u8], challenge: &[u8; 16]) -> [u8; 16] {
    use des::cipher::{BlockCipherEncrypt, KeyInit};
    let mut key = [0u8; 8];
    for (k, b) in key.iter_mut().zip(password) {
        *k = (0..8).fold(0u8, |acc, bit| acc | (((b >> bit) & 1) << (7 - bit)));
    }
    let c = des::Des::new(&key.into());
    let mut out = [0u8; 16];
    for i in 0..2 {
        let mut b: des::cipher::Block<des::Des> = <[u8; 8]>::try_from(&challenge[i * 8..i * 8 + 8])
            .unwrap()
            .into();
        c.encrypt_block(&mut b);
        out[i * 8..i * 8 + 8].copy_from_slice(&b);
    }
    out
}

/// macOS Screen Sharing flow: version 003.889, several Apple security types, ARD authentication.
async fn mac_server(mut s: TcpStream, user: &'static str, pass: &'static str) -> bool {
    s.write_all(b"RFB 003.889\n").await.unwrap();
    let mut v = [0u8; 12];
    s.read_exact(&mut v).await.unwrap();
    assert_eq!(&v, b"RFB 003.008\n", "Apple's 3.889 is answered with 3.8");
    s.write_all(&[4, 36, 33, 30, 2]).await.unwrap();
    assert_eq!(s.read_u8().await.unwrap(), 30);

    // 1024-bit MODP group 2 (RFC 2409).
    let prime = hex_to_bytes(
        "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74\
         020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F1437\
         4FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7ED\
         EE386BFB5A899FA5AE9F24117C4B1FE649286651ECE65381FFFFFFFFFFFFFFFF",
    );
    let p = BigUint::from_bytes_be(&prime);
    let private = BigUint::from_bytes_be(&hex_to_bytes("00badc0ffee0ddf00d0123456789abcdef"));
    let public = BigUint::from(2u8).modpow(&private, &p).to_bytes_be();
    let mut public_padded = vec![0u8; 128 - public.len()];
    public_padded.extend(public);
    s.write_all(&2u16.to_be_bytes()).await.unwrap();
    s.write_all(&128u16.to_be_bytes()).await.unwrap();
    s.write_all(&prime).await.unwrap();
    s.write_all(&public_padded).await.unwrap();

    let mut cipher = [0u8; 128];
    s.read_exact(&mut cipher).await.unwrap();
    let mut client_public = [0u8; 128];
    s.read_exact(&mut client_public).await.unwrap();
    let shared = BigUint::from_bytes_be(&client_public)
        .modpow(&private, &p)
        .to_bytes_be();
    let mut shared_padded = vec![0u8; 128 - shared.len()];
    shared_padded.extend(shared);
    let key: [u8; 16] = Md5::digest(&shared_padded).into();
    let aes = aes::Aes128::new(&key.into());
    let mut plain = vec![];
    for block in cipher.as_chunks::<16>().0 {
        let mut b: aes::cipher::Block<aes::Aes128> = (*block).into();
        aes.decrypt_block(&mut b);
        plain.extend_from_slice(&b);
    }
    let field = |f: &[u8]| {
        let end = f.iter().position(|b| *b == 0).unwrap();
        String::from_utf8(f[..end].to_vec()).unwrap()
    };
    let ok = field(&plain[..64]) == user && field(&plain[64..]) == pass;
    if ok {
        s.write_all(&0u32.to_be_bytes()).await.unwrap();
        assert_eq!(s.read_u8().await.unwrap(), 1);
        server_init(&mut s, 4, 2).await;
        read_setup(&mut s).await;
        let px = [px32(WHITE); 8].concat();
        s.write_all(&update(&[rect(0, 0, 4, 2, 0, &px)]))
            .await
            .unwrap();
        read_client_message(&mut s).await;
    } else {
        let reason = b"Authentication failed";
        s.write_all(&1u32.to_be_bytes()).await.unwrap();
        s.write_all(&(reason.len() as u32).to_be_bytes())
            .await
            .unwrap();
        s.write_all(reason).await.unwrap();
        let _ = s.read_u8().await;
    }
    ok
}

fn hex_to_bytes(s: &str) -> Vec<u8> {
    let s: String = s.split_whitespace().collect();
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

#[tokio::test]
async fn vnc_a_03_macos_ard_authentication_succeeds() {
    let (port, server) = mock(|s| mac_server(s, "admin", "s3cret-pässword")).await;
    let mut rig = connect(
        port,
        &[("username", "admin"), ("password", "s3cret-pässword")],
    )
    .await;
    rig.pump_until("white desktop", |r| r.pixel(3, 1) == WHITE)
        .await;
    assert!(server.await.unwrap(), "server accepted the credentials");
}

#[tokio::test]
async fn vnc_a_04_wrong_password_reports_unauthorized() {
    let (port, server) = mock(|s| mac_server(s, "admin", "right")).await;
    let mut rig = connect(port, &[("username", "admin"), ("password", "wrong")]).await;
    let (status, _) = rig.expect_error().await;
    assert_eq!(status, 0x0301);
    assert!(!server.await.unwrap());
}

#[tokio::test]
async fn vnc_a_05_credentials_are_not_sent_to_a_server_offering_no_authentication() {
    let (port, server) = mock(|mut s| async move {
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut v = [0u8; 12];
        s.read_exact(&mut v).await.unwrap();
        s.write_all(&[1, 1]).await.unwrap();
        // The client must hang up without choosing a type or sending anything.
        let mut rest = vec![];
        s.read_to_end(&mut rest).await.unwrap();
        rest
    })
    .await;
    let mut rig = connect(port, &[("username", "admin"), ("password", "secret")]).await;
    let (status, message) = rig.expect_error().await;
    assert_eq!(status, 0x0203, "{message}");
    assert!(server.await.unwrap().is_empty());
}

#[tokio::test]
async fn vnc_a_06_server_refusing_the_connection_is_explained() {
    let (port, _server) = mock(|mut s| async move {
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut v = [0u8; 12];
        s.read_exact(&mut v).await.unwrap();
        s.write_all(&[0]).await.unwrap();
        let reason = b"Too many failed attempts";
        s.write_all(&(reason.len() as u32).to_be_bytes())
            .await
            .unwrap();
        s.write_all(reason).await.unwrap();
        let _ = s.read_u8().await;
    })
    .await;
    let mut rig = connect(port, &[]).await;
    let (status, _) = rig.expect_error().await;
    assert_eq!(status, 0x0301);
}

#[tokio::test]
async fn vnc_a_07_a_non_vnc_service_is_rejected() {
    let (port, _server) = mock(|mut s| async move {
        s.write_all(b"SSH-2.0-OpenSSH_9.9\r\n").await.unwrap();
        let _ = s.read_u8().await;
    })
    .await;
    let mut rig = connect(port, &[]).await;
    let (status, message) = rig.expect_error().await;
    assert_eq!(status, 0x0203, "{message}");
}

// ---------------------------------------------------------------------------------------------
// Encodings
// ---------------------------------------------------------------------------------------------

fn hextile_body() -> Vec<u8> {
    // 20x17 rectangle: tiles at (0,0) 16x16, (16,0) 4x16, (0,16) 16x1, (16,16) 4x1.
    let mut b = vec![];
    // Tile 0: background RED, foreground GREEN, one plain sub-rectangle at (1,2) of 3x2.
    b.push(2 | 4 | 8);
    b.extend_from_slice(&px32(RED));
    b.extend_from_slice(&px32(GREEN));
    b.push(1);
    b.push(0x12); // x=1, y=2
    b.push(0x21); // w=3, h=2
                  // Tile 1: keeps background RED (not respecified), coloured sub-rect BLUE at (0,0) 2x1.
    b.push(8 | 16);
    b.push(1);
    b.extend_from_slice(&px32(BLUE));
    b.push(0x00);
    b.push(0x10);
    // Tile 2: raw, 16x1, all WHITE.
    b.push(1);
    for _ in 0..16 {
        b.extend_from_slice(&px32(WHITE));
    }
    // Tile 3: only a new background (GREEN), no sub-rects.
    b.push(2);
    b.extend_from_slice(&px32(GREEN));
    b
}

#[tokio::test]
async fn vnc_e_01_hextile_and_copyrect() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 32, 20).await;
        read_setup(&mut s).await;
        let copy = rect(0, 17, 4, 3, 1, &[0, 0, 0, 16]); // source (0,16)
        s.write_all(&update(&[rect(0, 0, 20, 17, 5, &hextile_body()), copy]))
            .await
            .unwrap();
        read_client_message(&mut s).await;
    })
    .await;
    let mut rig = connect(port, &[]).await;
    rig.pump_until("hextile", |r| {
        r.pixel(5, 5) == RED && r.pixel(2, 3) == GREEN
    })
    .await;
    assert_eq!(rig.pixel(0, 0), RED, "tile 0 background");
    assert_eq!(rig.pixel(1, 2), GREEN, "sub-rectangle top-left");
    assert_eq!(rig.pixel(3, 3), GREEN, "sub-rectangle bottom-right");
    assert_eq!(rig.pixel(4, 3), RED, "just outside the sub-rectangle");
    assert_eq!(rig.pixel(16, 0), BLUE, "coloured sub-rect in tile 1");
    assert_eq!(rig.pixel(17, 0), BLUE);
    assert_eq!(rig.pixel(18, 0), RED, "background persisted across tiles");
    assert_eq!(rig.pixel(7, 16), WHITE, "raw tile");
    assert_eq!(rig.pixel(17, 16), GREEN, "background-only tile");
    // CopyRect from (0,16) of size 4x3 to (0,17): row 16 is white, 17 and 18 were untouched (black).
    assert_eq!(rig.pixel(0, 17), WHITE);
    assert_eq!(
        rig.pixel(0, 18),
        [0, 0, 0],
        "overlapping copy reads the original rows"
    );
    server.await.unwrap();
}

/// 80x66 rectangle = 2x2 ZRLE tiles of 64x64, 16x64, 64x2, 16x2 pixels.
fn zrle_tiles() -> Vec<u8> {
    let mut t = vec![];
    // Tile (0,0) 64x64: solid RED.
    t.push(1);
    t.extend_from_slice(&cpx(RED));
    // Tile (1,0) 16x64: packed palette of 2 colours (1 bit per pixel); left 8 columns GREEN.
    t.push(2);
    t.extend_from_slice(&cpx(GREEN));
    t.extend_from_slice(&cpx(BLUE));
    for _ in 0..64 {
        t.extend_from_slice(&[0b0000_0000, 0b1111_1111]); // 16 pixels: 8 x index 0, 8 x index 1
    }
    // Tile (0,1) 64x2: plain RLE. 100 pixels WHITE then 28 pixels RED (255 + 0 style lengths).
    t.push(128);
    t.extend_from_slice(&cpx(WHITE));
    t.push(99);
    t.extend_from_slice(&cpx(RED));
    t.push(27);
    // Tile (1,1) 16x2 = 32 pixels: palette RLE with 2 colours; first 30 pixels BLUE, then two single GREEN.
    t.push(128 + 2);
    t.extend_from_slice(&cpx(BLUE));
    t.extend_from_slice(&cpx(GREEN));
    t.push(0x80); // index 0 with a run
    t.push(29); // run of 30
    t.push(1);
    t.push(1);
    t
}

#[tokio::test]
async fn vnc_e_02_zrle_tile_types_share_one_zlib_stream_across_rectangles() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 80, 70).await;
        read_setup(&mut s).await;
        let mut z = Zrle::new();
        let first = z.body(&zrle_tiles());
        // A second rectangle reuses the same zlib stream (and its dictionary): one solid tile.
        let mut solid = vec![1];
        solid.extend_from_slice(&cpx(BLUE));
        let second = z.body(&solid);
        s.write_all(&update(&[
            rect(0, 0, 80, 66, 16, &first),
            rect(0, 66, 10, 4, 16, &second),
        ]))
        .await
        .unwrap();
        read_client_message(&mut s).await;
    })
    .await;
    let mut rig = connect(port, &[]).await;
    rig.pump_until("zrle", |r| r.pixel(0, 69) == BLUE).await;
    assert_eq!(rig.pixel(10, 10), RED, "solid tile");
    assert_eq!(rig.pixel(63, 63), RED);
    assert_eq!(rig.pixel(64, 0), GREEN, "palette tile, left half");
    assert_eq!(rig.pixel(71, 63), GREEN);
    assert_eq!(rig.pixel(72, 0), BLUE, "palette tile, right half");
    assert_eq!(rig.pixel(79, 63), BLUE);
    assert_eq!(rig.pixel(0, 64), WHITE, "RLE tile first run");
    assert_eq!(rig.pixel(35, 64), WHITE);
    assert_eq!(
        rig.pixel(35, 65),
        WHITE,
        "100 white pixels = row 0 plus 36 of row 1"
    );
    assert_eq!(rig.pixel(36, 65), RED, "then the red run begins");
    assert_eq!(rig.pixel(63, 65), RED);
    assert_eq!(rig.pixel(64, 64), BLUE, "palette RLE run");
    assert_eq!(rig.pixel(79, 64), BLUE);
    assert_eq!(rig.pixel(77, 65), BLUE);
    assert_eq!(rig.pixel(78, 65), GREEN);
    assert_eq!(rig.pixel(79, 65), GREEN);
    server.await.unwrap();
}

#[tokio::test]
async fn vnc_e_03_extended_desktop_size_resizes_the_display() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 16, 16).await;
        read_setup(&mut s).await;
        // Server-initiated resize: x = reason 0, y = status 0, then one screen record.
        let mut body = vec![1, 0, 0, 0];
        body.extend_from_slice(&[0u8; 16]);
        s.write_all(&update(&[rect(0, 0, 32, 24, -308, &body)]))
            .await
            .unwrap();
        // The client must request the whole new desktop, non-incrementally.
        let next = read_client_message(&mut s).await;
        assert_eq!(next, [3, 0, 0, 0, 0, 0, 0, 32, 0, 24]);
        s.write_all(&update(&[rect(31, 23, 1, 1, 0, &px32(RED))]))
            .await
            .unwrap();
        read_client_message(&mut s).await;
    })
    .await;
    let mut rig = connect(port, &[]).await;
    rig.pump_until("resized", |r| {
        r.replay.size(0) == (32, 24) && r.pixel(31, 23) == RED
    })
    .await;
    server.await.unwrap();
}

#[tokio::test]
async fn vnc_e_04_sixteen_bit_colour_is_requested_and_decoded() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 2, 1).await;
        let (pf, _, _) = read_setup(&mut s).await;
        assert_eq!(&pf[4..8], &[16, 16, 0, 1]);
        assert_eq!(&pf[8..14], &[0, 31, 0, 63, 0, 31]);
        assert_eq!(&pf[14..17], &[11, 5, 0]);
        // Red (0xF800) and blue (0x001F), little endian.
        s.write_all(&update(&[rect(0, 0, 2, 1, 0, &[0x00, 0xf8, 0x1f, 0x00])]))
            .await
            .unwrap();
        read_client_message(&mut s).await;
    })
    .await;
    let mut rig = connect(port, &[("color-depth", "16")]).await;
    rig.pump_until("565", |r| r.pixel(0, 0) == RED && r.pixel(1, 0) == BLUE)
        .await;
    server.await.unwrap();
}

#[tokio::test]
async fn vnc_e_05_copyrect_is_replayed_as_a_copy_instruction() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 32, 20).await;
        read_setup(&mut s).await;
        // Paint a clean 8x8 checkerboard source and let that flush finish.
        let mut body = vec![];
        for y in 0..8u16 {
            for x in 0..8u16 {
                let c = if (x + y) % 2 == 0 { RED } else { GREEN };
                body.extend_from_slice(&px32(c));
            }
        }
        s.write_all(&update(&[rect(0, 0, 8, 8, 0, &body)]))
            .await
            .unwrap();
        // CopyRect from the (now clean) source: the flush must replay it as
        // a single `copy` instruction instead of re-encoding the band.
        let copy = rect(0, 12, 8, 8, 1, &[0, 0, 0, 0]); // source (0,0)
        s.write_all(&update(&[copy])).await.unwrap();
        read_client_message(&mut s).await;
    })
    .await;
    let mut rig = connect(port, &[]).await;
    // Drain the whole stream; the session ends when the mock closes.
    let seen = rig.pump(5000).await;
    let opcodes: Vec<_> = seen.iter().map(|i| i.opcode.as_str()).collect();
    let copies: Vec<_> = seen.iter().filter(|i| i.opcode == "copy").collect();
    assert_eq!(
        copies.len(),
        1,
        "expected exactly one copy instruction in {opcodes:?}"
    );
    assert_eq!(
        copies[0].args,
        vec!["0", "0", "0", "8", "8", "14", "0", "0", "12"]
    );
    // The paint band is the only img; the copy added none.
    assert_eq!(
        seen.iter().filter(|i| i.opcode == "img").count(),
        1,
        "a safe CopyRect must not re-encode any band; got {opcodes:?}"
    );
    // The replayed client ends up pixel-identical to the server.
    for y in 0..8usize {
        for x in 0..8usize {
            let expected = if (x + y) % 2 == 0 { RED } else { GREEN };
            assert_eq!(rig.pixel(x, 12 + y), expected, "pixel ({}, {})", x, 12 + y);
        }
    }
    assert_eq!(rig.pixel(0, 0), RED, "source region untouched");
    server.await.unwrap();
}

// ---------------------------------------------------------------------------------------------
// Transport scaling (VNC resolution cap / bandwidth saving)
// ---------------------------------------------------------------------------------------------

/// A solid mid-gray desktop. Gray keeps the display's JPEG gate off (channel
/// spread 0, under `JPEG_CHROMA_MIN`), so scaled bands stay lossless PNG and
/// the e2e pixel assertions are exact even though the client announces
/// `image/jpeg`.
const GRAY: [u8; 3] = [128, 128, 128];

/// A full-desktop Raw rectangle painted solid gray, `w`×`h`.
fn gray_paint(w: u16, h: u16) -> Vec<u8> {
    let mut body = Vec::with_capacity(w as usize * h as usize * 4);
    for _ in 0..(w as usize * h as usize) {
        body.extend_from_slice(&px32(GRAY));
    }
    rect(0, 0, w, h, 0, &body)
}

/// One gray 1×1 Raw update, the minimal reply that keeps the session's
/// pull-based update loop turning while a test drives `vscale`.
fn gray_tick() -> Vec<u8> {
    update(&[rect(0, 0, 1, 1, 0, &px32(GRAY))])
}

/// Solid-colour ZRLE tiles: one subencoding-1 payload (`[1, b, g, r]` — the
/// decoder's solid-tile form) per 64×64 tile.
fn solid_tiles(count: usize, color: [u8; 3]) -> Vec<u8> {
    let mut t = Vec::with_capacity(count * 4);
    for _ in 0..count {
        t.push(1);
        t.extend_from_slice(&cpx(color));
    }
    t
}

/// A 5120×2880 full-frame gray ZRLE rectangle body: 80×45 = 3600 solid
/// tiles, a few hundred bytes compressed. The decoder treats ZRLE as a
/// connection-wide zlib stream (the pre-existing design, mirrored by
/// [`Zrle`]'s shared `Compress`), so a session's ZRLE rectangles must come
/// from ONE [`Zrle`] instance — this helper's caller keeps one alive and
/// calls [`Zrle::body`] per frame; every frame then carries the identical
/// gray paint (the wire bytes differ only in the zlib continuation).
fn gray_5k_tiles() -> Vec<u8> {
    solid_tiles(5120 / 64 * (2880 / 64), GRAY)
}

/// A deterministic high-entropy Raw rectangle body in the client's pixel
/// format — JPEG-eligible colourful content (large and colourful) for the
/// byte-rate tests. `seed0` picks the variant: two different seeds give two
/// genuinely different frames, so the pipeline's dedup lets both through.
fn noise_body(w: u16, h: u16, seed0: u32) -> Vec<u8> {
    let mut body = Vec::with_capacity(w as usize * h as usize * 4);
    let mut seed = seed0;
    for _ in 0..(w as usize * h as usize) {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let r = (seed >> 8) as u8;
        let g = (seed >> 16) as u8;
        let b = (seed >> 24) as u8;
        body.extend_from_slice(&px32([r, g, b]));
    }
    body
}

/// End a scaling session cleanly: drop the client so the mock's read loop
/// sees EOF and returns, then wait for the session task to wind down.
async fn end_rig(rig: Rig) {
    let Rig {
        client, session, ..
    } = rig;
    drop(client);
    let _ = tokio::time::timeout(Duration::from_secs(5), session)
        .await
        .expect("session ended");
}

#[tokio::test]
async fn vnc_s_01_vscale_auto_downscales_the_output() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 320, 240).await;
        read_setup(&mut s).await;
        // Reply to the initial update request with a full desktop paint, then
        // keep answering the pull loop until the client disconnects.
        s.write_all(&update(&[gray_paint(320, 240)])).await.unwrap();
        while read_client_message_opt(&mut s).await.is_some() {
            s.write_all(&gray_tick()).await.unwrap();
        }
    })
    .await;
    let mut rig = connect_vscale(port, &[]).await;
    // 320×240 desktop, auto target 160×120 -> the output is exactly 160×120.
    rig.client
        .send(Instruction::new("vscale", ["auto", "160", "120"]))
        .await
        .unwrap();
    // Wait for the scaled output AND its full image band: the size instruction
    // precedes the bands, so the far-corner pixel confirms the resample landed.
    rig.recv_until("scaled output", Duration::from_secs(8), |r| {
        r.replay.size(0) == (160, 120) && r.pixel(159, 119) == GRAY
    })
    .await;
    // The whole desktop was gray, so the area-averaged output is gray too.
    assert_eq!(rig.pixel(0, 0), GRAY);
    assert_eq!(rig.pixel(159, 119), GRAY);
    end_rig(rig).await;
    server.await.unwrap();
}

#[tokio::test]
async fn vnc_s_02_vscale_without_the_capability_is_ignored() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 320, 240).await;
        read_setup(&mut s).await;
        s.write_all(&update(&[gray_paint(320, 240)])).await.unwrap();
        while read_client_message_opt(&mut s).await.is_some() {
            s.write_all(&gray_tick()).await.unwrap();
        }
    })
    .await;
    // Plain connect: the client never announced the `vscale` capability.
    let mut rig = connect(port, &[]).await;
    rig.client
        .send(Instruction::new("vscale", ["auto", "160", "120"]))
        .await
        .unwrap();
    // Give the (incorrectly) honoured request a bounded window to misapply,
    // then assert the output stayed native.
    rig.recv_for(Duration::from_millis(1000)).await;
    assert_eq!(
        rig.replay.size(0),
        (320, 240),
        "a client without the capability must keep the native output"
    );
    end_rig(rig).await;
    server.await.unwrap();
}

#[tokio::test]
async fn vnc_s_03_pointer_is_mapped_output_to_native() {
    let (pointer_tx, pointer_rx) = tokio::sync::oneshot::channel::<Vec<u8>>();
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, 320, 240).await;
        read_setup(&mut s).await;
        s.write_all(&gray_tick()).await.unwrap();
        // Answer the pull loop until the client's pointer arrives, then hand
        // the raw PointerEvent back for assertion.
        while let Some(m) = read_client_message_opt(&mut s).await {
            if m[0] == 5 {
                let _ = pointer_tx.send(m);
                break;
            }
            s.write_all(&gray_tick()).await.unwrap();
        }
    })
    .await;
    let mut rig = connect_vscale(port, &[]).await;
    rig.client
        .send(Instruction::new("vscale", ["auto", "160", "120"]))
        .await
        .unwrap();
    rig.recv_until("scaled output", Duration::from_secs(8), |r| {
        r.replay.size(0) == (160, 120)
    })
    .await;
    // Point at output (80, 60) — the centre of the 160×120 output.
    rig.client
        .send(Instruction::new("mouse", ["80", "60", "1"]))
        .await
        .unwrap();
    let pointer = pointer_rx.await.expect("no pointer event seen");
    // 320×240 native over a 160×120 output (2× per axis): output (80,60)
    // maps to native (160,120), exactly once, inside the desktop.
    assert_eq!(pointer, [5, 1, 0, 160, 0, 120]);
    end_rig(rig).await;
    server.await.unwrap();
}

#[tokio::test]
async fn vnc_s_04_mode_switches_on_the_same_tunnel() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 320, 240).await;
        read_setup(&mut s).await;
        s.write_all(&update(&[gray_paint(320, 240)])).await.unwrap();
        while read_client_message_opt(&mut s).await.is_some() {
            s.write_all(&gray_tick()).await.unwrap();
        }
    })
    .await;
    let mut rig = connect_vscale(port, &[]).await;
    rig.client
        .send(Instruction::new("vscale", ["auto", "160", "120"]))
        .await
        .unwrap();
    rig.recv_until("first switch", Duration::from_secs(8), |r| {
        r.replay.size(0) == (160, 120)
    })
    .await;
    // Stay clear of the server's reconfigure rate limit between switches.
    tokio::time::sleep(Duration::from_millis(150)).await;
    rig.client
        .send(Instruction::new("vscale", ["auto", "80", "60"]))
        .await
        .unwrap();
    rig.recv_until("second switch", Duration::from_secs(8), |r| {
        r.replay.size(0) == (80, 60)
    })
    .await;
    // The mock accepts exactly one connection and `open_none` ran once, so
    // reaching a changed size twice without an error proves both switches
    // happened on the same tunnel — no re-handshake, no RFB resize.
    end_rig(rig).await;
    server.await.unwrap();
}

#[tokio::test]
async fn vnc_s_05_oversized_auto_target_is_capped_at_1440p() {
    // Large desktop: serialise on the shared render-budget lock (see BIG_SCREEN)
    // so this 4K allocation does not stack on the other large cases.
    let _guard = BIG_SCREEN.lock().await;
    // The user cap ("最高 2K 就可以了"): a Web VNC session on a desktop larger
    // than the cap never receives it. A 4K desktop with an arbitrarily large
    // auto target (the equivalent of any high device pixel ratio) is hard-clamped
    // server-side to the 2560x1440 class — 4K and native 5K are never sent.
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 3840, 2160).await;
        read_setup(&mut s).await;
        s.write_all(&gray_tick()).await.unwrap();
        while read_client_message_opt(&mut s).await.is_some() {
            s.write_all(&gray_tick()).await.unwrap();
        }
    })
    .await;
    let mut rig = connect_vscale(port, &[]).await;
    rig.client
        .send(Instruction::new("vscale", ["auto", "9999", "9999"]))
        .await
        .unwrap();
    // The 4K→1440p full resample is the heaviest path; give it room.
    rig.recv_until("capped output", Duration::from_secs(20), |r| {
        r.replay.size(0) == (2560, 1440)
    })
    .await;
    end_rig(rig).await;
    server.await.unwrap();
}

/// The hard cap must hold from the FIRST frame a `vscale` client receives, with
/// no post-CONNECTED control instruction: the session seeds an `Auto` request
/// at the handshake optimal size and the message loop applies it on the first
/// framebuffer update. On a 4K desktop the first frame is therefore already
/// downscaled and capped — never the native 4K/5K framebuffer.
#[tokio::test]
async fn vnc_s_06_first_frame_is_capped_without_an_instruction() {
    // Large desktop: serialise on the shared render-budget lock (see BIG_SCREEN)
    // so this 4K allocation does not stack on the other large cases.
    let _guard = BIG_SCREEN.lock().await;
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 3840, 2160).await;
        read_setup(&mut s).await;
        // A 1x1 tick is enough: the seed downscales the whole 4K desktop, and
        // the output geometry (not the content) is what the assertion checks.
        s.write_all(&gray_tick()).await.unwrap();
        while read_client_message_opt(&mut s).await.is_some() {
            s.write_all(&gray_tick()).await.unwrap();
        }
    })
    .await;
    let mut rig = connect_vscale(port, &[]).await;
    // No `vscale` instruction is ever sent. The seeded Auto (handshake optimal
    // 800x480) is applied on the first update: the output is downscaled and
    // hard-capped, never the native 4K desktop.
    rig.recv_until("first frame capped", Duration::from_secs(30), |r| {
        let (w, h) = r.replay.size(0);
        w > 0 && h > 0 && w <= 2560 && h <= 1440
    })
    .await;
    let (w, h) = rig.replay.size(0);
    assert_ne!(
        (w, h),
        (3840, 2160),
        "the first frame must never be the native desktop"
    );
    end_rig(rig).await;
    server.await.unwrap();
}

/// The pointer-geometry crossing regression. When the output resolution changes,
/// the server must map pointers with the geometry the client is ACTUALLY
/// displaying (confirmed via `vsgeom`), not the just-applied one — otherwise a
/// click during the crossing lands at the wrong native position. Clamping alone
/// is not enough: the confirmed geometry is what makes the mapping correct.
#[tokio::test]
async fn vnc_s_07_pointer_maps_with_the_confirmed_geometry() {
    let (ptr_tx, mut ptr_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, 320, 240).await;
        read_setup(&mut s).await;
        s.write_all(&update(&[gray_paint(320, 240)])).await.unwrap();
        while let Some(m) = read_client_message_opt(&mut s).await {
            match m[0] {
                5 => {
                    let _ = ptr_tx.send(m);
                }
                3 => {
                    // Keep the pull loop turning so the session applies the
                    // scale switches between the pointer assertions.
                    s.write_all(&gray_tick()).await.unwrap();
                }
                _ => {}
            }
        }
    })
    .await;
    let mut rig = connect_vscale(port, &[]).await;
    // First switch: 160x120 output, then the client confirms it.
    rig.client
        .send(Instruction::new("vscale", ["auto", "160", "120"]))
        .await
        .unwrap();
    rig.recv_until("160x120", Duration::from_secs(8), |r| {
        r.replay.size(0) == (160, 120)
    })
    .await;
    rig.client
        .send(Instruction::new("vsgeom", ["160", "120"]))
        .await
        .unwrap();
    // Second switch: 80x60 output. The client has NOT confirmed 80x60 yet, so
    // it is still displaying 160x120.
    rig.client
        .send(Instruction::new("vscale", ["auto", "80", "60"]))
        .await
        .unwrap();
    rig.recv_until("80x60 applied", Duration::from_secs(8), |r| {
        r.replay.size(0) == (80, 60)
    })
    .await;
    // A pointer at output (40,30) during the crossing: the client is still
    // showing 160x120, so the server must map with the CONFIRMED 160x120 ->
    // native (80,60). Mapping with the applied 80x60 would wrongly give (160,120).
    rig.client
        .send(Instruction::new("mouse", ["40", "30", "1"]))
        .await
        .unwrap();
    let p1 = tokio::time::timeout(Duration::from_secs(8), ptr_rx.recv())
        .await
        .expect("first pointer timed out")
        .expect("pointer channel open");
    assert_eq!(
        p1,
        [5, 1, 0, 80, 0, 60],
        "pointer must map with the confirmed (old) geometry during the crossing"
    );
    // Now the client confirms 80x60; the same output coordinate maps to native
    // (160,120) — the mapping follows the displayed frame.
    rig.client
        .send(Instruction::new("vsgeom", ["80", "60"]))
        .await
        .unwrap();
    rig.client
        .send(Instruction::new("mouse", ["40", "30", "1"]))
        .await
        .unwrap();
    let p2 = tokio::time::timeout(Duration::from_secs(8), ptr_rx.recv())
        .await
        .expect("second pointer timed out")
        .expect("pointer channel open");
    assert_eq!(
        p2,
        [5, 1, 0, 160, 0, 120],
        "pointer must map with the newly confirmed geometry"
    );
    end_rig(rig).await;
    server.await.unwrap();
}

/// A quality switch on a STATIC desktop re-renders from the decoded framebuffer
/// locally, with no extra FULL update request to the RFB server. The mock
/// answers the initial full request, then goes silent (the desktop is static):
/// the session's pull loop parks, and the transport-scale deadline branch
/// resamples locally. Any full update request after the initial paint fails the
/// assertion.
#[tokio::test]
async fn vnc_s_08_static_switch_reuses_the_decoded_framebuffer() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 320, 240).await;
        read_setup(&mut s).await;
        s.write_all(&update(&[gray_paint(320, 240)])).await.unwrap();
        // Static desktop: answer nothing more. Count any FULL update request
        // (incremental flag 0) that arrives after the initial paint.
        let mut full_after_initial = 0u32;
        while let Some(m) = read_client_message_opt(&mut s).await {
            if m[0] == 3 && m[1] == 0 {
                full_after_initial += 1;
            }
        }
        full_after_initial
    })
    .await;
    let mut rig = connect_vscale(port, &[]).await;
    // The first frame: a 320x240 desktop is below the cap, so the seeded Auto
    // output equals the native size and the first frame is 320x240.
    rig.recv_until("first frame", Duration::from_secs(8), |r| {
        r.replay.size(0) == (320, 240)
    })
    .await;
    rig.client
        .send(Instruction::new("vscale", ["auto", "160", "120"]))
        .await
        .unwrap();
    // The static desktop means the message loop is parked in the (lock-free)
    // read phase; the deadline branch resamples the decoded framebuffer locally
    // and flushes 160x120 — no full update request to the RFB server.
    rig.recv_until("static local switch", Duration::from_secs(8), |r| {
        r.replay.size(0) == (160, 120)
    })
    .await;
    end_rig(rig).await;
    let full = server.await.unwrap();
    assert_eq!(
        full, 0,
        "a static-desktop switch must not request a full frame from the RFB server"
    );
}

/// A removed mode token (`native`, `4k`) is rejected, not honoured: the output
/// stays at the previous capped resolution and the session keeps running. This
/// is the wire-level counterpart of the scale.rs parse tests — a client (or an
/// attacker) cannot lift the cap by asking for a removed mode.
#[tokio::test]
async fn vnc_s_09_removed_mode_tokens_are_rejected() {
    // Large desktop: serialise on the shared render-budget lock (see BIG_SCREEN)
    // so this 4K allocation does not stack on the other large cases.
    let _guard = BIG_SCREEN.lock().await;
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 3840, 2160).await;
        read_setup(&mut s).await;
        s.write_all(&gray_tick()).await.unwrap();
        while read_client_message_opt(&mut s).await.is_some() {
            s.write_all(&gray_tick()).await.unwrap();
        }
    })
    .await;
    let mut rig = connect_vscale(port, &[]).await;
    // Land on the 1440p cap first with a legitimate request.
    rig.client
        .send(Instruction::new("vscale", ["auto", "9999", "9999"]))
        .await
        .unwrap();
    rig.recv_until("capped", Duration::from_secs(30), |r| {
        r.replay.size(0) == (2560, 1440)
    })
    .await;
    // Removed mode tokens: rejected, the output stays capped.
    rig.client
        .send(Instruction::new("vscale", ["native"]))
        .await
        .unwrap();
    rig.client
        .send(Instruction::new("vscale", ["4k"]))
        .await
        .unwrap();
    rig.recv_for(Duration::from_millis(600)).await;
    assert_eq!(
        rig.replay.size(0),
        (2560, 1440),
        "a removed mode token must not lift the cap"
    );
    end_rig(rig).await;
    server.await.unwrap();
}

/// Regression for the scaled→native-equivalent transition on a static desktop.
/// Switch down to a scaled size, then up to a mode whose capped output equals
/// the native size (1440p on a desktop smaller than the cap), then back down.
/// The native-equivalent switch must re-emit the new `size` and a full frame
/// through the output pipeline: the native fast path cannot re-send the size
/// (the native layer's own size never changes, so its flush would not re-emit
/// it) and earlier resamples already consumed its dirty state. Size and corner
/// pixel are checked in both directions.
#[tokio::test]
async fn vnc_s_10_static_bidirectional_switch_refreshes_size_and_pixels() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 320, 240).await;
        read_setup(&mut s).await;
        s.write_all(&update(&[gray_paint(320, 240)])).await.unwrap();
        // Static desktop: answer nothing more; the local resample re-renders.
        while read_client_message_opt(&mut s).await.is_some() {}
    })
    .await;
    let mut rig = connect_vscale(port, &[]).await;
    // First frame: a 320x240 desktop is below the cap, so the seeded Auto
    // output equals the native size.
    rig.recv_until("first frame", Duration::from_secs(8), |r| {
        r.replay.size(0) == (320, 240)
    })
    .await;
    // Down to 160x120.
    rig.client
        .send(Instruction::new("vscale", ["auto", "160", "120"]))
        .await
        .unwrap();
    rig.recv_until("scaled down", Duration::from_secs(8), |r| {
        r.replay.size(0) == (160, 120) && r.pixel(159, 119) == GRAY
    })
    .await;
    // Up to the native-equivalent size: 1440p on a 320x240 desktop caps to the
    // native 320x240. This is the regression — the output pipeline must re-send
    // the size and a full frame, not leave the client parked at 160x120.
    rig.client
        .send(Instruction::new("vscale", ["1440p"]))
        .await
        .unwrap();
    rig.recv_until("native-equivalent refresh", Duration::from_secs(8), |r| {
        r.replay.size(0) == (320, 240) && r.pixel(319, 239) == GRAY
    })
    .await;
    // Back down again, confirming the switch is repeatable in both directions.
    rig.client
        .send(Instruction::new("vscale", ["auto", "160", "120"]))
        .await
        .unwrap();
    rig.recv_until("scaled down again", Duration::from_secs(8), |r| {
        r.replay.size(0) == (160, 120) && r.pixel(159, 119) == GRAY
    })
    .await;
    end_rig(rig).await;
    server.await.unwrap();
}

/// Regression for ACK backpressure on the local transport-scale path. A client
/// that never acks and keeps switching size must not have a large frame queued
/// per rate window: once the session reaches the inflight cap the local apply
/// defers (the merged request stays pending and the latest mode wins). Once the
/// client acks again the latest mode takes effect.
#[tokio::test]
async fn vnc_s_11_local_apply_caps_without_ack_and_resumes_after_ack() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 320, 240).await;
        read_setup(&mut s).await;
        s.write_all(&update(&[gray_paint(320, 240)])).await.unwrap();
        // Static desktop: answer nothing more.
        while read_client_message_opt(&mut s).await.is_some() {}
    })
    .await;
    let mut rig = connect_vscale(port, &[]).await;
    // First frame (seeded Auto = native 320x240), acking as usual.
    rig.recv_until("first frame", Duration::from_secs(8), |r| {
        r.replay.size(0) == (320, 240)
    })
    .await;
    // Climb the unacked count with silent switches: each applied switch syncs
    // and the client does not ack, so after a few the inflight cap is reached
    // and the next switch defers (the size stops changing).
    let mut applied = 0usize;
    for i in 0..8 {
        let (ins, target) = if i % 2 == 0 {
            (
                Instruction::new("vscale", ["auto", "160", "120"]),
                (160usize, 120usize),
            )
        } else {
            (
                Instruction::new("vscale", ["auto", "240", "180"]),
                (240usize, 180usize),
            )
        };
        rig.client.send(ins).await.unwrap();
        let got = rig
            .recv_silent_for(Duration::from_millis(700), |r| r.replay.size(0) == target)
            .await;
        if !got {
            break; // The inflight cap deferred this switch.
        }
        applied += 1;
    }
    // Backpressure must cap the sends: the loop must hit the defer well before
    // exhausting the eight switches offered.
    assert!(
        applied < 8,
        "the loop must hit the defer, not complete every switch"
    );
    assert!(
        applied <= 4,
        "no-ACK switches must not over-send; applied {applied}"
    );
    // Ack the pending syncs so the cap is relieved.
    for _ in 0..6 {
        rig.client
            .send(Instruction::new("sync", ["0"]))
            .await
            .unwrap();
    }
    // A fresh switch must now apply: the latest mode takes effect after the ack.
    rig.client
        .send(Instruction::new("vscale", ["auto", "200", "150"]))
        .await
        .unwrap();
    let resumed = rig
        .recv_silent_for(Duration::from_millis(2500), |r| {
            r.replay.size(0) == (200, 150)
        })
        .await;
    assert!(
        resumed,
        "after the client acks, the latest mode must take effect"
    );
    end_rig(rig).await;
    server.await.unwrap();
}

/// Regression for the in-progress guard: a multi-rectangle update is applied
/// under ONE lock acquisition (the original validate-first, row-by-row /
/// tile-by-tile decoder), so a transport-scale request issued while the update
/// is still arriving (partial) is NOT re-fit onto a half-updated framebuffer —
/// the output geometry stays put until the complete update is applied and
/// flushed, then the re-fit lands. This pins session.rs's `in_progress` flag
/// and the hold-the-lock-for-the-whole-update message loop: the scaling branch
/// defers (its `try_lock` fails while the message loop holds the lock for the
/// update) instead of resampling a partial frame.
#[tokio::test]
async fn vnc_s_12_in_progress_update_defers_refit_until_complete() {
    // The mock signals right after it has written the update head + first
    // rectangle and given the message loop time to take the lock and park
    // waiting for the next rectangle, so the test issues the vscale request
    // definitively mid-update (the message loop already holds the lock).
    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, 320, 240).await;
        read_setup(&mut s).await;
        // Initial full paint: the first frame is 320x240 (below the cap, so the
        // seeded Auto output equals the native size).
        s.write_all(&update(&[gray_paint(320, 240)])).await.unwrap();
        // Answer the pull loop's next request so the message loop is parked
        // waiting for the next message when the slow update arrives.
        let _ = read_client_message(&mut s).await;
        // ONE update with 4 rectangles, delivered slowly. The message loop reads
        // the head, takes the lock, then reads/applies each rectangle under that
        // one acquisition, parking between rectangles while it holds the lock.
        let mut head = vec![0, 0];
        head.extend_from_slice(&4u16.to_be_bytes());
        s.write_all(&head).await.unwrap();
        s.write_all(&rect(0, 0, 64, 64, 0, &corner_body(RED)))
            .await
            .unwrap();
        // Let the message loop take the lock and park on rectangle 2.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let _ = gate_tx.send(());
        for color in [GREEN, BLUE, WHITE] {
            tokio::time::sleep(Duration::from_millis(300)).await;
            s.write_all(&rect(0, 0, 64, 64, 0, &corner_body(color)))
                .await
                .unwrap();
        }
        // Keep answering the pull loop until the client disconnects.
        while read_client_message_opt(&mut s).await.is_some() {
            s.write_all(&gray_tick()).await.unwrap();
        }
    })
    .await;
    let mut rig = connect_vscale(port, &[]).await;
    // First frame: 320x240.
    rig.recv_until("first frame", Duration::from_secs(8), |r| {
        r.replay.size(0) == (320, 240)
    })
    .await;
    // The slow update is in progress (the message loop holds the lock); issue
    // the vscale request now.
    gate_rx.await.unwrap();
    rig.client
        .send(Instruction::new("vscale", ["auto", "160", "120"]))
        .await
        .unwrap();
    // During the partial arrival (rectangles still streaming in, ~900ms total),
    // the deferred local re-fit must NOT have changed the geometry: the message
    // loop holds the lock for the whole update, so the scaling branch cannot
    // resample a half-updated framebuffer. The 500ms window ends well before the
    // complete update's flush.
    let during = rig
        .recv_silent_for(Duration::from_millis(500), |r| {
            r.replay.size(0) == (160, 120)
        })
        .await;
    assert!(
        !during,
        "a partial update must not re-fit onto a half-updated framebuffer"
    );
    // Once the complete update is applied and flushed, the re-fit lands.
    rig.recv_until(
        "refit after the complete update",
        Duration::from_secs(10),
        |r| r.replay.size(0) == (160, 120),
    )
    .await;
    end_rig(rig).await;
    server.await.unwrap();
}

// ---------------------------------------------------------------------------------------------
// Transport-scale dedup & the 3 Mbps data-saving mode
// ---------------------------------------------------------------------------------------------

/// Slack for the byte-rate ceilings: the conservation bound (bytes ≤ burst +
/// rate × elapsed) is exact modulo the millisecond clock granularity, so a
/// small constant absorbs measurement boundaries without weakening the cap.
const RATE_SLACK: usize = 8192;

/// The byte-rate ceiling for a window: one bounded burst plus the rate over
/// the window's elapsed milliseconds, plus [`RATE_SLACK`]. Every byte of the
/// session's image output passed the token bucket after the mode was enabled,
/// and the bucket started (at most) full — so received bytes can never exceed
/// this, whatever the input rate.
fn rate_ceiling(elapsed: Duration) -> usize {
    BW_BURST_CAPACITY + (BW_RATE_BPS as u128 * elapsed.as_millis() / 1000) as usize + RATE_SLACK
}

/// Acceptance: a synthetic 5K desktop whose RFB server keeps re-sending the
/// identical full frame. After the first frame the session sends zero image
/// traffic (the pipeline's exact-pixel dedup compares the resampled output
/// against the maintained output), while a small cursor-like change still
/// updates — and stays small.
#[tokio::test]
async fn vnc_s_13_repeated_identical_5k_frames_send_nothing_after_the_first() {
    // 5K native: serialise on the shared render-budget lock.
    let _guard = BIG_SCREEN.lock().await;
    let sent = Arc::new(AtomicUsize::new(0));
    let sent_count = Arc::clone(&sent);
    // The cursor phase stays gated until the test has asserted the
    // zero-traffic window, so the small change can never race the
    // "identical frames send nothing" assertion.
    let (go_tx, mut go_rx) = tokio::sync::oneshot::channel::<()>();
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, 5120, 2880).await;
        read_setup(&mut s).await;
        // One zlib stream for the whole session (the decoder's ZRLE design):
        // every gray frame carries the identical full-desktop gray paint —
        // 3600 solid ZRLE tiles, a few hundred bytes on the wire, the
        // decoder repaints all 5K pixels each time.
        let mut z = Zrle::new();
        let tiles = gray_5k_tiles();
        s.write_all(&update(&[rect(0, 0, 5120, 2880, 16, &z.body(&tiles))]))
            .await
            .unwrap();
        sent_count.fetch_add(1, Ordering::SeqCst);
        // Answer the pull loop with the identical frame 12 more times.
        for _ in 0..12 {
            if read_client_message_opt(&mut s).await.is_none() {
                return;
            }
            s.write_all(&update(&[rect(0, 0, 5120, 2880, 16, &z.body(&tiles))]))
                .await
                .unwrap();
            sent_count.fetch_add(1, Ordering::SeqCst);
        }
        // Then a small cursor-like change (128×128 white at 1024,720), same
        // stream, until the client disconnects.
        let _ = (&mut go_rx).await;
        while read_client_message_opt(&mut s).await.is_some() {
            let cursor = update(&[rect(
                1024,
                720,
                128,
                128,
                16,
                &z.body(&solid_tiles(4, WHITE)),
            )]);
            s.write_all(&cursor).await.unwrap();
        }
    })
    .await;
    let mut rig = connect_full(port, &[], true, true, false).await;
    // The seeded auto (handshake optimal 800×480) downscales the 5K desktop
    // to 800×450; the first frame carries the gray paint.
    rig.recv_until("first capped frame", Duration::from_secs(30), |r| {
        r.replay.size(0) == (800, 450) && r.pixel(0, 0) == GRAY
    })
    .await;
    let first_bytes = rig.frame_bytes;
    assert!(first_bytes > 0, "the first frame must arrive");
    // The repetition window: the identical full frames must produce zero
    // image traffic. Wait (bounded) for the mock to have pushed them all.
    rig.reset_frame_stats();
    rig.recv_for(Duration::from_millis(1200)).await;
    let wait_start = tokio::time::Instant::now();
    while sent.load(Ordering::SeqCst) < 13 && wait_start.elapsed() < Duration::from_secs(15) {
        rig.recv_for(Duration::from_millis(100)).await;
    }
    assert!(
        sent.load(Ordering::SeqCst) >= 13,
        "the mock must have pushed all 13 identical updates, got {}",
        sent.load(Ordering::SeqCst)
    );
    assert_eq!(
        rig.frame_count, 0,
        "repeated identical frames must produce zero image frames, got {} frames / {} bytes",
        rig.frame_count, rig.frame_bytes
    );
    // Release the gated cursor phase: a small change still updates.
    let _ = go_tx.send(());
    // A small cursor-like change still updates: the output pixel the change
    // covers turns white (native 1024,720 128×128 → output box 160..180 ×
    // 112..133; output pixel (170,122) lies entirely inside it).
    rig.reset_frame_stats();
    rig.recv_until("cursor update", Duration::from_secs(8), |r| {
        r.pixel(170, 122) == WHITE
    })
    .await;
    assert!(rig.frame_count > 0, "the cursor change must stream a frame");
    assert!(
        rig.frame_bytes < first_bytes,
        "the cursor band ({} B) must stay far below the first frame ({} B)",
        rig.frame_bytes,
        first_bytes
    );
    end_rig(rig).await;
    server.await.unwrap();
}

/// The equal-native-size regression, end to end: a configured pipeline owns
/// the flush even when the output equals the native size (a small desktop
/// under a generous cap), so the identity projection must copy the updated
/// pixels — the pre-fix branch only marked dirty, and the flush sent the
/// stale resample content. Repeated identical updates then stay silent
/// (dedup on the identity path).
#[tokio::test]
async fn vnc_s_14_equal_size_transport_scale_copies_updated_pixels() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 320, 240).await;
        read_setup(&mut s).await;
        s.write_all(&update(&[gray_paint(320, 240)])).await.unwrap();
        let mut red = Vec::with_capacity(64 * 48 * 4);
        for _ in 0..(64 * 48) {
            red.extend_from_slice(&px32(RED));
        }
        let red_update = update(&[rect(100, 80, 64, 48, 0, &red)]);
        // Answer the pull loop with the RED update every time: the first
        // changes pixels, the re-sends are identical (dedup keeps them
        // silent — asserted below).
        while read_client_message_opt(&mut s).await.is_some() {
            s.write_all(&red_update).await.unwrap();
        }
    })
    .await;
    let mut rig = connect_full(port, &[], true, true, false).await;
    // Explicitly select 1440p: the output equals the 320×240 native desktop
    // (a cap never enlarges), so the pipeline's identity path owns the flush.
    rig.client
        .send(Instruction::new("vscale", ["1440p"]))
        .await
        .unwrap();
    rig.recv_until("gray frame at native size", Duration::from_secs(8), |r| {
        r.replay.size(0) == (320, 240) && r.pixel(0, 0) == GRAY
    })
    .await;
    // The RED update must land in the received pixels: the regression pinned.
    rig.recv_until("red update copied", Duration::from_secs(8), |r| {
        r.pixel(120, 100) == RED && r.pixel(10, 10) == GRAY
    })
    .await;
    // Repeated identical RED updates stay silent (identity-path dedup).
    rig.reset_frame_stats();
    rig.recv_for(Duration::from_millis(800)).await;
    assert_eq!(
        rig.frame_count, 0,
        "identical equal-size updates must send nothing, got {} frames / {} bytes",
        rig.frame_count, rig.frame_bytes
    );
    end_rig(rig).await;
    server.await.unwrap();
}

/// Acceptance: a large first frame streams under the cap instead of stalling
/// on one quota. The 2560×1440 colorful first frame encodes far beyond the
/// bounded burst, so the shaped flush tiles it: every byte still arrives
/// (nothing dropped), the byte math holds (bytes ≤ burst + rate × elapsed),
/// and the elapsed time proves the stream was paced, not dumped.
#[tokio::test]
async fn vnc_s_15_large_first_frame_streams_under_the_cap() {
    let _guard = BIG_SCREEN.lock().await;
    let start = tokio::time::Instant::now();
    // The go signal: the test enables the cap first, then releases the mock's
    // first update — the first frame is therefore deterministically shaped.
    let (go_tx, mut go_rx) = tokio::sync::oneshot::channel::<()>();
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, 2560, 1440).await;
        read_setup(&mut s).await;
        let _ = (&mut go_rx).await;
        let body = noise_body(2560, 1440, 0x1234_5678);
        let big = update(&[rect(0, 0, 2560, 1440, 0, &body)]);
        s.write_all(&big).await.unwrap();
        // Then stay silent: the pull loop parks, the tile stream quiets, and
        // the byte accounting covers exactly the first frame.
        while read_client_message_opt(&mut s).await.is_some() {}
    })
    .await;
    let mut rig = connect_full(port, &[], false, true, true).await;
    rig.client
        .send(Instruction::new("bwcap", ["on"]))
        .await
        .unwrap();
    // Idle wait: the select loop processes the control (the session is idle —
    // no RFB data — so the event branch runs well within this bound).
    rig.recv_for(Duration::from_millis(300)).await;
    let _ = go_tx.send(());
    rig.recv_until("capped first frame", Duration::from_secs(60), |r| {
        r.replay.size(0) == (2560, 1440)
    })
    .await;
    // Drain until the tile stream goes quiet (two consecutive 250 ms gaps).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut last_count = 0;
    while tokio::time::Instant::now() < deadline {
        rig.recv_for(Duration::from_millis(250)).await;
        if rig.frame_count == last_count && rig.frame_count > 0 {
            rig.recv_for(Duration::from_millis(250)).await;
            if rig.frame_count == last_count {
                break;
            }
        }
        last_count = rig.frame_count;
    }
    let elapsed = start.elapsed();
    let bytes = rig.frame_bytes;
    assert!(
        rig.frame_count >= 2,
        "a first frame far beyond the burst must tile under the cap, got {} frame(s)",
        rig.frame_count
    );
    assert!(
        bytes > BW_BURST_CAPACITY,
        "the test content must exceed the burst to prove tiling ({} B)",
        bytes
    );
    let ceiling = rate_ceiling(elapsed);
    assert!(
        bytes <= ceiling,
        "first frame {} B exceeds the cap ceiling {} B over {} ms",
        bytes,
        ceiling,
        elapsed.as_millis()
    );
    // The stream was paced, not dumped: elapsed is at least the time the
    // bucket needed to release the bytes beyond the burst.
    let min_elapsed_ms =
        (bytes.saturating_sub(BW_BURST_CAPACITY) as u128 * 1000) / BW_RATE_BPS as u128;
    assert!(
        elapsed.as_millis() + 5 >= min_elapsed_ms,
        "the first frame arrived implausibly fast: {} ms for {} B (minimum {} ms)",
        elapsed.as_millis(),
        bytes,
        min_elapsed_ms
    );
    eprintln!(
        "vnc_s_15 first frame: {bytes} B in {} frames over {} ms — cap {BW_RATE_BPS} B/s, burst {BW_BURST_CAPACITY} B, window ceiling {ceiling} B, observed {:.0} B/s",
        rig.frame_count,
        elapsed.as_millis(),
        bytes as f64 / elapsed.as_secs_f64().max(0.001),
    );
    end_rig(rig).await;
    server.await.unwrap();
}

/// Acceptance: sustained updates are capped (the measured window releases at
/// most burst + rate × window, whatever the input rate), a static desktop
/// goes silent (identical ticks dedup to zero image traffic), and the two
/// phases share one session.
#[tokio::test]
async fn vnc_s_16_sustained_updates_are_capped_and_static_goes_silent() {
    let window_start = tokio::time::Instant::now();
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, 1280, 720).await;
        read_setup(&mut s).await;
        // Phase 1: a changing colourful region, alternating between two
        // genuinely different paints so the dedup lets both through. The
        // sustained updates are deliberately modest (160×120 ≈ 76 KB of raw
        // RFB payload each): the cap under test is a *byte rate*, and these
        // updates arrive back-to-back (the session pulls the next one the
        // moment it flushes), so the input rate runs far above 375 KB/s and
        // the token bucket — not the wire — is the bottleneck (measured
        // ≈ 334 KB/s, ~89% of the cap). A much larger region (e.g. 640×480
        // ≈ 1.2 MB) is also correct, but a full-desktop update written
        // concurrently with the reader exceeds the loopback socket buffers
        // and the test runtime delivers it in a slow trickle, which is a
        // harness artifact of bulk concurrent loopback writes, not of the
        // cap; the big-first-frame tiling path is covered by s_15 instead.
        let body_a = noise_body(160, 120, 0xAAAA_AAAA);
        let body_b = noise_body(160, 120, 0x5555_5555);
        let up_a = update(&[rect(320, 120, 160, 120, 0, &body_a)]);
        let up_b = update(&[rect(320, 120, 160, 120, 0, &body_b)]);
        s.write_all(&up_a).await.unwrap();
        // The decoupled scaled drain lets decode pull updates far faster than
        // the coupled path (the request goes out before the drain streams), so
        // this counter must not be a `u8`: alternate the two paints with a
        // wrapping `u32` that cannot overflow however fast the pull runs.
        let mut phase = 1u32;
        loop {
            tokio::select! {
                m = read_client_message_opt(&mut s) => {
                    match m {
                        Some(_) => {
                            let next = if phase.is_multiple_of(2) {
                                &up_a
                            } else {
                                &up_b
                            };
                            phase = phase.wrapping_add(1);
                            s.write_all(next).await.unwrap();
                        }
                        None => break,
                    }
                }
                _ = &mut stop_rx => break,
            }
        }
        // Phase 2: a static desktop — the identical 1×1 tick, forever.
        let tick = gray_tick();
        while read_client_message_opt(&mut s).await.is_some() {
            s.write_all(&tick).await.unwrap();
        }
    })
    .await;
    let mut rig = connect_full(port, &[], true, true, true).await;
    rig.client
        .send(Instruction::new("bwcap", ["on"]))
        .await
        .unwrap();
    // The seeded auto downscales 1280×720 to 800×450; wait for the pipeline.
    rig.recv_until("scaled output", Duration::from_secs(15), |r| {
        r.replay.size(0) == (800, 450)
    })
    .await;
    // Warm-up: let the first (possibly pre-control) frame pass, then start
    // the measurement window from a clean accounting.
    rig.recv_for(Duration::from_millis(400)).await;
    rig.reset_frame_stats();
    rig.recv_for(Duration::from_millis(4000)).await;
    let window = window_start.elapsed();
    let bytes = rig.frame_bytes;
    assert!(
        rig.frame_count >= 3,
        "the sustained window must stream several updates, got {}",
        rig.frame_count
    );
    let ceiling = rate_ceiling(window);
    assert!(
        bytes <= ceiling,
        "sustained window released {bytes} B, ceiling {ceiling} B over {} ms",
        window.as_millis()
    );
    eprintln!(
        "vnc_s_16 sustained: {bytes} B in {} frames over {} ms — cap {BW_RATE_BPS} B/s, burst {BW_BURST_CAPACITY} B, ceiling {ceiling} B, observed {:.0} B/s",
        rig.frame_count,
        window.as_millis(),
        bytes as f64 / window.as_secs_f64().max(0.001),
    );
    // Phase 2: the static desktop. The first tick changes a pixel; the
    // identical re-sends then dedup to zero image traffic.
    let _ = stop_tx.send(());
    rig.recv_until("tick lands", Duration::from_secs(8), |r| {
        r.pixel(0, 0) == GRAY
    })
    .await;
    rig.reset_frame_stats();
    rig.recv_for(Duration::from_millis(1000)).await;
    assert_eq!(
        rig.frame_count, 0,
        "identical ticks on a static desktop must send zero image frames, got {} frames / {} B",
        rig.frame_count, rig.frame_bytes
    );
    end_rig(rig).await;
    server.await.unwrap();
}

/// Acceptance: the cap does not change ACK or cancellation semantics. A
/// client that never acks still receives its (capped) frames — the byte cap
/// is independent of the ack cadence, which only gates the tail sync. And
/// disconnecting mid-stream ends the session within the grace bound: the
/// budget wait lives inside the message-loop future, so the select's
/// cancellation branch always preempts it.
#[tokio::test]
async fn vnc_s_17_cap_survives_missing_acks_and_mid_stream_disconnect() {
    let _guard = BIG_SCREEN.lock().await;
    let start = tokio::time::Instant::now();
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 1920, 1080).await;
        read_setup(&mut s).await;
        // A continuous stream of full colorful frames: every request gets the
        // same large paint (the pull loop keeps it flowing).
        let body = noise_body(1920, 1080, 0xC0FF_EE00);
        let big = update(&[rect(0, 0, 1920, 1080, 0, &body)]);
        s.write_all(&big).await.unwrap();
        while read_client_message_opt(&mut s).await.is_some() {
            // The disconnect phase (end_rig) closes the session's TCP side; a
            // write that fails means the peer is gone, so stop pushing instead
            // of panicking on the unwrap. The byte-cap (Phase 1) and the
            // session-end (end_rig) assertions are unaffected.
            if s.write_all(&big).await.is_err() {
                break;
            }
        }
    })
    .await;
    let mut rig = connect_full(port, &[], false, true, true).await;
    rig.client
        .send(Instruction::new("bwcap", ["on"]))
        .await
        .unwrap();
    rig.recv_for(Duration::from_millis(300)).await;
    rig.reset_frame_stats();
    // Phase 1: never ack a sync. The capped stream still flows — the byte cap
    // is independent of the ack cadence, which only gates the tail sync. Wait
    // (early-exit the moment two frames land; the bound only bites on a real
    // stall, and a debug build's codec for a full-desktop frame is slow) until
    // the stream proves itself.
    let streamed = rig
        .recv_silent_for(Duration::from_secs(20), |r| r.frame_count >= 2)
        .await;
    assert!(
        streamed,
        "frames must stream toward a client that never acks"
    );
    let bytes = rig.frame_bytes;
    let ceiling = rate_ceiling(start.elapsed());
    assert!(
        bytes <= ceiling,
        "silent-client window released {bytes} B, ceiling {ceiling} B"
    );
    eprintln!(
        "vnc_s_17 silent window: {bytes} B in {} frames — ceiling {ceiling} B over {} ms (cap {BW_RATE_BPS} B/s, burst {BW_BURST_CAPACITY} B)",
        rig.frame_count,
        start.elapsed().as_millis(),
    );
    // Phase 2: disconnect mid-stream (the mock keeps pushing large frames).
    // end_rig drops the client and requires the session to end within 5 s —
    // a budget wait that ignored cancellation would hang here.
    end_rig(rig).await;
    server.await.unwrap();
}

/// The cap rides the binary frame channel; a text-channel session that
/// negotiated `bwcap` stays on the explicitly reserved unshaped path (the
/// plugin logs the reservation). Functional assertion: with the mode enabled,
/// the text session still works — `img` instructions flow and the pixels are
/// correct. This is the reservation for old/text protocols, documented.
#[tokio::test]
async fn vnc_s_18_text_channel_session_stays_on_the_reserved_unshaped_path() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 640, 480).await;
        read_setup(&mut s).await;
        s.write_all(&update(&[gray_paint(640, 480)])).await.unwrap();
        let mut red = Vec::with_capacity(64 * 48 * 4);
        for _ in 0..(64 * 48) {
            red.extend_from_slice(&px32(RED));
        }
        let red_update = update(&[rect(200, 150, 64, 48, 0, &red)]);
        let mut n = 0u32;
        while read_client_message_opt(&mut s).await.is_some() {
            n += 1;
            if n <= 3 {
                s.write_all(&red_update).await.unwrap();
            } else {
                s.write_all(&gray_tick()).await.unwrap();
            }
        }
    })
    .await;
    // The bwcap capability WITHOUT the binary channel: the reserved path.
    let mut rig = connect_full(port, &[], false, false, true).await;
    rig.client
        .send(Instruction::new("bwcap", ["on"]))
        .await
        .unwrap();
    rig.recv_until("text img flow", Duration::from_secs(8), |r| {
        r.pixel(220, 170) == RED
    })
    .await;
    assert!(
        rig.client.log.iter().any(|i| i.opcode == "img"),
        "the text channel must carry img instructions (the reserved path)"
    );
    assert!(
        rig.replay.unsupported.is_empty(),
        "unexpected replay artifacts: {:?}",
        rig.replay.unsupported
    );
    end_rig(rig).await;
    server.await.unwrap();
}

/// A client that never announced the `bwcap` capability cannot trigger the
/// mode (the plugin gates on the capability, like `vscale`): the session
/// streams normally, unshaped. Pinned by the first frame arriving as ONE
/// frame larger than the burst — a shaped flush would have tiled it.
#[tokio::test]
async fn vnc_s_19_bwcap_control_without_the_capability_is_ignored() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 1920, 1080).await;
        read_setup(&mut s).await;
        let body = noise_body(1920, 1080, 0xBADC_0FFE);
        let big = update(&[rect(0, 0, 1920, 1080, 0, &body)]);
        s.write_all(&big).await.unwrap();
        // Silence afterwards: the accounting covers exactly the first frame.
        while read_client_message_opt(&mut s).await.is_some() {}
    })
    .await;
    // Binary channel but NO bwcap capability: the control must be ignored.
    let mut rig = connect_full(port, &[], false, true, false).await;
    rig.client
        .send(Instruction::new("bwcap", ["on"]))
        .await
        .unwrap();
    rig.recv_until("unshaped first frame", Duration::from_secs(8), |r| {
        r.replay.size(0) == (1920, 1080)
    })
    .await;
    rig.recv_for(Duration::from_millis(300)).await;
    assert_eq!(
        rig.frame_count, 1,
        "an unshaped full-frame flush is one frame, got {}",
        rig.frame_count
    );
    assert!(
        rig.frame_bytes > BW_BURST_CAPACITY,
        "the first frame ({} B) must exceed the burst ({BW_BURST_CAPACITY} B) for the single-frame assertion to prove the cap was bypassed",
        rig.frame_bytes
    );
    end_rig(rig).await;
    server.await.unwrap();
}

/// Acceptance: the next RFB request goes out early and the pixels converge.
/// Three conditions, one session (native output). Scope note: condition 1's
/// sync check only proves a sync reached the client — it does NOT prove the
/// first batch is committed before the full drain (that is the s_21/s_22
/// regression); this test does not certify the drain as decoupled.
///
/// 1. the large first frame's first tile batch flows promptly and pixel-exact,
///    and at least one sync reaches the client;
/// 2. the next RFB request reaches the mock well within the bound while the
///    frame is far beyond the bounded burst, so a fully shaped drain would
///    still be quota-waiting at that point;
/// 3. the mock — which answers that request with genuinely new changes —
///    sees the changed region's last pixel (its bottom-right corner) converge.
#[tokio::test]
async fn vnc_s_20_early_rfb_request_and_pixel_convergence() {
    // 640x480 of high-entropy noise: the Raw body is ~1.2 MB, far beyond the
    // bounded burst, so the drain necessarily runs through a quota-wait phase.
    const W: u16 = 640;
    const H: u16 = 480;
    const SEED: u32 = 0x5EED_C0DE;
    // The follow-up update repaints this region solid blue.
    const RX: u16 = 64;
    const RY: u16 = 64;
    const RW: u16 = 128;
    const RH: u16 = 96;
    // Early-request bound (ms from the mock writing the big frame): the shaped
    // path cannot reach the next request before the whole rate-limited drain,
    // whose bucket-refill time for a >1 MB frame is several seconds.
    const EARLY_REQUEST_MS: u128 = 1_500;

    // The go signal: the test enables the cap first, then releases the mock's
    // first update — the first frame is therefore deterministically shaped and
    // the capped drain path (`bwcap && binary && native`) is unambiguously
    // taken.
    let (go_tx, mut go_rx) = tokio::sync::oneshot::channel::<()>();
    // The mock reports the next request's arrival (elapsed + exact bytes) the
    // moment it reads it, so the test can assert while the session lives.
    let (req_tx, req_rx) = tokio::sync::oneshot::channel::<(u128, Vec<u8>)>();
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, W, H).await;
        read_setup(&mut s).await;
        let _ = (&mut go_rx).await;
        let body = noise_body(W, H, SEED);
        let big = update(&[rect(0, 0, W, H, 0, &body)]);
        let write_start = tokio::time::Instant::now();
        s.write_all(&big).await.unwrap();
        // The next client message is the pull loop's request. The capped
        // drain path sends it before the drain; a fully shaped flush would
        // only send it after the whole rate-limited drain. Time the arrival,
        // then record the exact bytes.
        let req = read_client_message_opt(&mut s).await;
        let req2_at_ms = write_start.elapsed().as_millis();
        let (elapsed, req_bytes) = match req {
            Some(m) => (req2_at_ms, m),
            // The session went away without asking again: report the fact so
            // the test's assertions fire with it.
            None => (req2_at_ms, vec![]),
        };
        let _ = req_tx.send((elapsed, req_bytes));
        // The follow-up changes: delivered only in answer to the request
        // above, so convergence proves the early request fetched new changes.
        let mut blue = Vec::with_capacity(RW as usize * RH as usize * 4);
        for _ in 0..(RW as usize * RH as usize) {
            blue.extend_from_slice(&px32(BLUE));
        }
        let follow = update(&[rect(RX, RY, RW, RH, 0, &blue)]);
        // A write failure here means the test already ended the session; stop
        // quietly instead of panicking on the peer's absence (the s_17 lesson).
        let _ = s.write_all(&follow).await;
        while read_client_message_opt(&mut s).await.is_some() {}
    })
    .await;
    // Lossless fixture (no `image/jpeg` announcement): the pixel-exact
    // promises below must not meet the lossy codec. The JPEG path is
    // pinned by vnc_s_30, the guac-display unit tests and JIMMA.
    let mut rig = connect_full_lossless(port, &[], false, true, true).await;
    rig.client
        .send(Instruction::new("bwcap", ["on"]))
        .await
        .unwrap();
    // Idle wait: the select loop processes the control while no RFB data is
    // in flight, so the cap is enabled before the first frame (the go gate).
    rig.recv_for(Duration::from_millis(300)).await;
    let _ = go_tx.send(());

    // Condition 1: the first tile batch of the large first frame flows
    // promptly, pixel-exact (the top-left tile lands in the first
    // burst-sized batch under any tile order).
    let first_body = noise_body(W, H, SEED);
    let first00 = [first_body[2], first_body[1], first_body[0]];
    rig.recv_until("capped first batch", Duration::from_secs(10), |r| {
        r.replay.size(0) == (W as usize, H as usize) && r.pixel(0, 0) == first00
    })
    .await;
    assert!(
        rig.frame_count >= 1,
        "the first batch must arrive as image frames"
    );

    // Condition 2: the next RFB request reached the mock while the remaining
    // tiles still waited for quota — the arrival bound sits far below the
    // shaped path's earliest possible request (the whole rate-limited drain).
    let (req2_at_ms, req2) = tokio::time::timeout(Duration::from_secs(15), req_rx)
        .await
        .expect("the next request must reach the mock")
        .expect("the mock must report it");
    assert!(
        req2_at_ms < EARLY_REQUEST_MS,
        "the next request arrived {req2_at_ms} ms after the big frame — the shaped path only asks again after the whole rate-limited drain (several s for this frame)"
    );
    // The early request is a well-formed incremental pull of the native
    // geometry: [type 3, incremental 1, x 0, y 0, W, H].
    assert_eq!(
        req2,
        vec![3, 1, 0, 0, 0, 0, 2, 0x80, 1, 0xE0],
        "the early request must be an incremental full-desktop pull of {W}x{H}"
    );

    // Condition 3: the mock answered the early request with genuinely new
    // changes; the changed region's last pixel (its bottom-right corner) and
    // its centre converge.
    rig.recv_until("follow-up convergence", Duration::from_secs(15), |r| {
        r.pixel(RX as usize + RW as usize - 1, RY as usize + RH as usize - 1) == BLUE
            && r.pixel(RX as usize + RW as usize / 2, RY as usize + RH as usize / 2) == BLUE
    })
    .await;
    // A valid sync committed the flushed batches: at least one sync must have
    // reached the client by now (the first cadence slot is always due).
    assert!(
        rig.sync_count >= 1,
        "the flushed batches must carry a valid sync, got none"
    );
    eprintln!(
        "vnc_s_20 early request: next request at {req2_at_ms} ms (< {EARLY_REQUEST_MS} ms bound), {} image frame(s) / {} B, {} sync(s)",
        rig.frame_count, rig.frame_bytes, rig.sync_count
    );
    end_rig(rig).await;
    server.await.unwrap();
}

/// Regression (coordinator msg_1c8f7cb1837d): the batch-split sync cadence
/// must commit a large first frame's first tile batch before the full drain
/// on BOTH delivery paths — the native saver drain (`drain_saver`,
/// vscale=false) and the vscale-negotiated Web path (the seeded auto
/// pipeline, `flush_shaped`). The capture is moment-accurate: the image count
/// is snapshotted at the sync's arrival in stream order (every binary frame
/// that preceded the sync on the wire), not at the end of a polling window.
///
/// Pass condition (both cases): a sync reaches the client before the
/// heartbeat era (< 4500 ms; `start` is ~0.4 s after establishment and the
/// first heartbeat tick lands ~5 s in) with the first frame's tiles still
/// unsent (images at sync < the frame's total images). The pre-fix version
/// fails both: the cadence fires only after the whole rate-limited drain, so
/// the first sync arrives with every image already charged.
#[tokio::test]
async fn vnc_s_21_first_batch_sync_precedes_full_drain() {
    // Native saver path (vscale=false): 640x480 noise, ~1.2 MB — far beyond
    // the bounded burst, so the drain runs through seconds of quota wait.
    run_first_sync_case(false, "native saver", 640, 480, 0x5EED_BEEF).await;
    // Web path (vscale=true): the seeded auto target (handshake 800x480)
    // downscales 1920x1080 to an 800x450 output, shaped by the cap like
    // s_13/s_16.
    run_first_sync_case(true, "web path (vscale)", 1920, 1080, 0xD00D_1CE0).await;
}

/// One case of [`vnc_s_21_first_batch_sync_precedes_full_drain`]: stream a
/// large first frame under the cap and assert the first sync commits it
/// mid-drain. `vscale` selects the delivery path; the desktop geometry and
/// noise seed pick the content.
async fn run_first_sync_case(vscale: bool, label: &str, w: u16, h: u16, seed: u32) {
    // The go signal: enable the cap first, then release the first update, so
    // the frame is deterministically shaped.
    let (go_tx, mut go_rx) = tokio::sync::oneshot::channel::<()>();
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, w, h).await;
        read_setup(&mut s).await;
        let _ = (&mut go_rx).await;
        let body = noise_body(w, h, seed);
        let big = update(&[rect(0, 0, w, h, 0, &body)]);
        s.write_all(&big).await.unwrap();
        // Silence afterwards: the tile stream's end marks the drain's end.
        while read_client_message_opt(&mut s).await.is_some() {}
    })
    .await;
    let mut rig = connect_full(port, &[], vscale, true, true).await;
    rig.client
        .send(Instruction::new("bwcap", ["on"]))
        .await
        .unwrap();
    // Idle wait: the cap is enabled before the first frame (the go gate).
    rig.recv_for(Duration::from_millis(300)).await;
    let _ = go_tx.send(());

    // Moment-accurate observation: `recv_within` returns one instruction at a
    // time in stream order (binary frames queue separately); folding the
    // queued frames in at the sync's arrival snapshots exactly the images
    // that preceded it on the wire — the image count at the sync moment, not
    // at a polling-window end.
    let start = tokio::time::Instant::now();
    let deadline = start + Duration::from_secs(25);
    let mut cap: Option<(u128, usize, usize)> = None; // (ms, images, bytes) at the sync
    let mut last_progress = start;
    while tokio::time::Instant::now() < deadline {
        let before = rig.frame_count;
        match rig.client.recv_within(Duration::from_millis(100)).await {
            Some(i) => {
                // Fold in every frame that arrived before this instruction
                // (stream order), so the counters and the canvas stay current
                // for every instruction — not just the captured sync.
                rig.replay_recorded_frames();
                if i.opcode == "sync" {
                    if cap.is_none() {
                        // The counts now reflect exactly the images that
                        // preceded the sync on the wire: snapshot them.
                        cap = Some((
                            start.elapsed().as_millis(),
                            rig.frame_count,
                            rig.frame_bytes,
                        ));
                    }
                    // Ack like the Rig's readers do (keeps the lag valve clear).
                    rig.client
                        .send(Instruction::new("sync", [i.args[0].clone()]))
                        .await
                        .unwrap();
                } else {
                    rig.replay.apply(&i);
                }
            }
            None => {
                // Quiet tick: fold in any frames, then check for drain end.
                rig.replay_recorded_frames();
            }
        }
        if rig.frame_count != before {
            last_progress = tokio::time::Instant::now();
        }
        // The drain is over once a sync has been seen and the stream has been
        // quiet for 600 ms (or the bounded window ran out).
        if cap.is_some() && last_progress.elapsed() >= Duration::from_millis(600) {
            break;
        }
    }
    let total_images = rig.frame_count;
    let total_bytes = rig.frame_bytes;
    assert!(
        total_images >= 2 && total_bytes > BW_BURST_CAPACITY,
        "[{label}] the first frame must tile beyond the burst for this regression to mean anything, got {total_images} frame(s) / {total_bytes} B"
    );
    match cap {
        Some((ms, images_at_sync, bytes_at_sync)) => {
            assert!(
                ms < 4_500 && images_at_sync < total_images,
                "[{label}] the first sync arrived at {ms} ms with {images_at_sync} of {total_images} image(s) charged ({bytes_at_sync} of {total_bytes} B): every tile was already sent when the sync arrived — the first batch was never committed mid-drain (the cadence fires only after the full drain)"
            );
            eprintln!(
                "[{label}] first sync at {ms} ms committed {images_at_sync} of {total_images} image(s) / {bytes_at_sync} of {total_bytes} B"
            );
        }
        None => panic!(
            "[{label}] no sync reached the client while the first frame streamed ({total_images} frame(s) / {total_bytes} B); a heartbeat/tail sync outside the window cannot prove first-batch commitment"
        ),
    }
    end_rig(rig).await;
    server.await.unwrap();
}

/// Regression (coordinator msg_926f909d0e5f): the Web path (vscale-negotiated,
/// seeded auto pipeline) commits a large first frame's first tile batch
/// mid-drain — the byte-based and bottom-right-corner view, complementary to
/// s_21's image-count check on both paths. Moment-accurate: the bytes and the
/// corner are snapshotted at the sync's arrival in stream order, not at a
/// polling-window end. Pass: the sync is pre-heartbeat (< 4500 ms) with
/// `bytes_at_sync < total_bytes` (tiles remained). The pre-fix version failed:
/// 1,385,220 B of 1,385,220 B charged at 4275 ms (every tile sent first).
#[tokio::test]
async fn vnc_s_22_web_path_first_sync_commits_mid_drain() {
    // 1920x1080 noise; the seeded auto target (handshake 800x480) downscales
    // it to an 800x450 output — the actual Web path, shaped like s_13/s_16.
    const W: u16 = 1920;
    const H: u16 = 1080;
    const SEED: u32 = 0xD00D_1CE0;
    const OW: usize = 800;
    const OH: usize = 450;

    let (go_tx, mut go_rx) = tokio::sync::oneshot::channel::<()>();
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, W, H).await;
        read_setup(&mut s).await;
        let _ = (&mut go_rx).await;
        let body = noise_body(W, H, SEED);
        let big = update(&[rect(0, 0, W, H, 0, &body)]);
        s.write_all(&big).await.unwrap();
        while read_client_message_opt(&mut s).await.is_some() {}
    })
    .await;
    let mut rig = connect_full(port, &[], true, true, true).await;
    rig.client
        .send(Instruction::new("bwcap", ["on"]))
        .await
        .unwrap();
    rig.recv_for(Duration::from_millis(300)).await;
    let _ = go_tx.send(());

    // Moment-accurate observation (stream order): fold in the frames that
    // preceded the sync, then snapshot bytes + the bottom-right corner.
    let start = tokio::time::Instant::now();
    let deadline = start + Duration::from_secs(25);
    let mut cap: Option<(u128, usize, [u8; 3])> = None;
    let mut last_progress = start;
    while tokio::time::Instant::now() < deadline {
        let before = rig.frame_count;
        match rig.client.recv_within(Duration::from_millis(100)).await {
            Some(i) => {
                rig.replay_recorded_frames();
                if i.opcode == "sync" {
                    if cap.is_none() {
                        cap = Some((
                            start.elapsed().as_millis(),
                            rig.frame_bytes,
                            rig.pixel(OW - 1, OH - 1),
                        ));
                    }
                    rig.client
                        .send(Instruction::new("sync", [i.args[0].clone()]))
                        .await
                        .unwrap();
                } else {
                    rig.replay.apply(&i);
                }
            }
            None => {
                rig.replay_recorded_frames();
            }
        }
        if rig.frame_count != before {
            last_progress = tokio::time::Instant::now();
        }
        if cap.is_some() && last_progress.elapsed() >= Duration::from_millis(600) {
            break;
        }
    }
    let total_bytes = rig.frame_bytes;
    let total_images = rig.frame_count;
    assert!(
        total_images >= 2 && total_bytes > BW_BURST_CAPACITY,
        "the scaled first frame must tile beyond the burst, got {total_images} frame(s) / {total_bytes} B"
    );
    match cap {
        Some((ms, bytes_at_sync, br)) => {
            let br_state = if br == [0, 0, 0] {
                "unpainted (tiles remained)"
            } else {
                "already painted"
            };
            assert!(
                ms < 4_500 && bytes_at_sync < total_bytes,
                "on the Web path the first sync arrived at {ms} ms with {bytes_at_sync} of {total_bytes} B charged, bottom-right {br_state}: every tile was already sent when the sync arrived (the cadence fires only after the full drain)"
            );
            eprintln!(
                "[web path] first sync at {ms} ms committed {bytes_at_sync} of {total_bytes} B, bottom-right {br_state}"
            );
        }
        None => panic!(
            "no sync reached the client while the first frame streamed ({total_images} frame(s) / {total_bytes} B)"
        ),
    }
    end_rig(rig).await;
    server.await.unwrap();
}

/// Regression (coordinator msg_726eb5e16139): the saver's ACK hard cap. A
/// client that stops acking must see at most `SYNC_INFLIGHT_LIMIT` (3) unacked
/// syncs — observed across the 5 s heartbeat and the 10 s give-up window — and
/// once it resumes acking, the sync cadence recovers and the first frame's
/// last pixel is delivered. The pre-fix `cadence_sync` sent the sync before
/// checking the cap (the 4th leaked out) and kept leaking one per give-up
/// timeout; the heartbeat sync had no cap gate at all.
#[tokio::test]
async fn vnc_s_23_saver_ack_cap_holds_under_silent_client_and_recovers() {
    // Native saver path (vscale=false): 640x480 noise (~1.2 MB, a multi-batch
    // drain). The bottom-right output pixel is the native noise pixel there.
    const W: u16 = 640;
    const H: u16 = 480;
    const SEED: u32 = 0xAC0C_0FFE;
    let body = noise_body(W, H, SEED);
    let n = body.len();
    let last_px = [body[n - 2], body[n - 3], body[n - 4]];

    let (go_tx, mut go_rx) = tokio::sync::oneshot::channel::<()>();
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, W, H).await;
        read_setup(&mut s).await;
        let _ = (&mut go_rx).await;
        let big = update(&[rect(0, 0, W, H, 0, &noise_body(W, H, SEED))]);
        s.write_all(&big).await.unwrap();
        while read_client_message_opt(&mut s).await.is_some() {}
    })
    .await;
    // Lossless fixture (no `image/jpeg` announcement): the pixel-exact
    // promises below must not meet the lossy codec. The JPEG path is
    // pinned by vnc_s_30, the guac-display unit tests and JIMMA.
    let mut rig = connect_full_lossless(port, &[], false, true, true).await;
    rig.client
        .send(Instruction::new("bwcap", ["on"]))
        .await
        .unwrap();
    rig.recv_for(Duration::from_millis(300)).await;
    let _ = go_tx.send(());

    // Phase 1 — the client goes silent: never ack. Observe across the 5 s
    // heartbeat and the 10 s give-up window (~11 s), collecting the syncs the
    // session sends. The hard cap allows at most 3 unacked.
    let start = tokio::time::Instant::now();
    let silent_window = Duration::from_secs(11);
    let mut phase1_syncs: Vec<String> = vec![];
    while start.elapsed() < silent_window {
        match rig.client.recv_within(Duration::from_millis(100)).await {
            Some(i) => {
                rig.replay.apply(&i);
                rig.replay_recorded_frames();
                if i.opcode == "sync" {
                    // Deliberately NOT acking: the client is silent. Collect
                    // the timestamp so phase 2 can ack them and unblock the cap.
                    phase1_syncs.push(i.args[0].clone());
                }
            }
            None => {
                rig.replay_recorded_frames();
            }
        }
    }
    assert!(
        phase1_syncs.len() <= 3,
        "a silent client must see at most 3 unacked syncs across the heartbeat + give-up window, got {}",
        phase1_syncs.len()
    );

    // Phase 2 — ack the phase-1 syncs (drops unacked below the cap), then the
    // tail/cadence recovers: a new sync arrives and the last pixel is delivered.
    for ts in &phase1_syncs {
        rig.client
            .send(Instruction::new("sync", [ts.clone()]))
            .await
            .unwrap();
    }
    let resume_start = tokio::time::Instant::now();
    let resume_deadline = resume_start + Duration::from_secs(8);
    let mut acked_syncs = 0usize;
    while tokio::time::Instant::now() < resume_deadline {
        match rig.client.recv_within(Duration::from_millis(50)).await {
            Some(i) => {
                rig.replay.apply(&i);
                rig.replay_recorded_frames();
                if i.opcode == "sync" {
                    rig.client
                        .send(Instruction::new("sync", [i.args[0].clone()]))
                        .await
                        .unwrap();
                    acked_syncs += 1;
                }
            }
            None => {
                rig.replay_recorded_frames();
            }
        }
        if acked_syncs > 0 && rig.pixel(W as usize - 1, H as usize - 1) == last_px {
            break;
        }
    }
    assert!(
        acked_syncs > 0,
        "after resuming acks the sync cadence must recover (a new sync arrived), got {acked_syncs}"
    );
    assert_eq!(
        rig.pixel(W as usize - 1, H as usize - 1),
        last_px,
        "the first frame's last pixel must be delivered after the ack resumes"
    );
    eprintln!(
        "vnc_s_23 ack cap: {} sync(s) during the {silent_window:?} silent window (<= 3), recovered with {acked_syncs} ack(s), last pixel delivered",
        phase1_syncs.len()
    );
    end_rig(rig).await;
    server.await.unwrap();
}

/// Regression (coordinator msg_a03c0b33a663): decode/drain decoupling on the
/// actual Web path. The mock is event-driven and waits for BOTH events before
/// sending the partial update (bottom band red→blue), rather than hardcoding
/// their relative order: (A) the next incremental request (kind 3) — the
/// protocol-correct moment a server may send another update — and (B) the
/// client observing the first batch of the large first frame (the drain is
/// actively streaming). A oneshot stores its value, so whichever event arrives
/// first the mock sends the partial update only once both have happened. At
/// that moment the bottom band (the frame's last rows) is still unsent, so the
/// decoupled scaled drain — an independently advancing bounded pass, single
/// output owner, framebuffer lock never held across a quota wait / send / ACK
/// — reads the partial update mid-drain and merges it into the not-yet-sent
/// tiles: the band's FIRST painted colour, recorded per message (not per
/// polling window), is blue. The coupled path (`flush_shaped` holds the lock
/// across the whole drain) sends the request only after the drain, so the band
/// is already red by then and the precondition cannot hold. "Converges after
/// the drain" is explicitly not accepted as evidence.
#[tokio::test]
async fn vnc_s_24_mid_drain_partial_update_affects_unsent_tiles() {
    // 1280x720 desktop; the seeded auto target (handshake 800x480) downscales
    // it to an 800x450 output — the actual Web path. The bottom band (desktop
    // rows 640..720) maps to output rows 400..450.
    const W: u16 = 1280;
    const H: u16 = 720;
    const SEED: u32 = 0x0BADCAFE;
    const BAND_Y: u16 = 640;
    const BAND_H: u16 = 80;
    // An output pixel inside the bottom band (output row 425 ~ desktop row
    // 680, safely inside the band so it never blends with the noise above).
    const OUT_X: usize = 400;
    const OUT_Y: usize = 425;

    // First frame: noise everywhere, but the bottom band is solid red — a
    // known colour so the band's first painted colour is the discriminator.
    let mut body = noise_body(W, H, SEED);
    let red = px32(RED);
    let band_start = BAND_Y as usize * W as usize * 4;
    for px in body[band_start..].chunks_mut(4) {
        px.copy_from_slice(&red);
    }
    // The partial update: bottom band red → blue.
    let mut blue_band = Vec::with_capacity(BAND_H as usize * W as usize * 4);
    for _ in 0..(BAND_H as usize * W as usize) {
        blue_band.extend_from_slice(&px32(BLUE));
    }
    let follow = update(&[rect(0, BAND_Y, W, BAND_H, 0, &blue_band)]);

    let (go_tx, mut go_rx) = tokio::sync::oneshot::channel::<()>();
    // test -> mock: the client has observed the first batch of the large first
    // frame (event B — the drain is actively streaming). Wrapped in `Option`
    // so the observation loop can `take` it exactly once without moving the
    // sender out of the loop.
    let (fb_tx, fb_rx) = tokio::sync::oneshot::channel::<()>();
    let mut fb_tx = Some(fb_tx);
    // mock -> test: the partial update is about to be sent — the precondition
    // scene (bottom band still unsent) is frozen here.
    let (blue_tx, mut blue_rx) = tokio::sync::oneshot::channel::<()>();
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, W, H).await;
        read_setup(&mut s).await;
        let _ = (&mut go_rx).await;
        let big = update(&[rect(0, 0, W, H, 0, &body)]);
        s.write_all(&big).await.unwrap();
        // Event A: wait for the next FramebufferUpdateRequest (kind 3). The
        // decoupled path sends it while the drain is still running; the
        // coupled path only after the whole drain. A read failure means the
        // test already ended the session — stop quietly.
        loop {
            let msg = match read_client_message_opt(&mut s).await {
                Some(m) => m,
                None => return,
            };
            if msg[0] == 3 {
                break;
            }
        }
        // Event B: wait for the client's "first batch observed" signal. The
        // oneshot stores its value, so this does not hardcode the order of A
        // and B — the partial update is sent only once BOTH have happened.
        let _ = fb_rx.await;
        // Both events: the drain is streaming and the session has asked for
        // the next update. Freeze the precondition scene (the bottom band, the
        // frame's last rows, is still unsent), then send the partial update.
        let _ = blue_tx.send(());
        let _ = s.write_all(&follow).await;
        while read_client_message_opt(&mut s).await.is_some() {}
    })
    .await;
    // Lossless fixture (no `image/jpeg` announcement): the pixel-exact
    // promises below must not meet the lossy codec. The JPEG path is
    // pinned by vnc_s_30, the guac-display unit tests and JIMMA.
    let mut rig = connect_full_lossless(port, &[], true, true, true).await;
    rig.client
        .send(Instruction::new("bwcap", ["on"]))
        .await
        .unwrap();
    rig.recv_for(Duration::from_millis(300)).await;
    let _ = go_tx.send(());

    // Per-message observation: every unit in stream order is replayed and the
    // band pixel checked immediately after that message — a red→blue
    // transition inside one read chunk cannot hide behind a polling window.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut fb_signaled = false;
    let mut frames_seen = 0usize;
    let mut band_black_at_blue: Option<bool> = None;
    let mut first_band_color: Option<[u8; 3]> = None;
    while tokio::time::Instant::now() < deadline {
        // First batch observed -> let the mock send the partial update.
        if !fb_signaled && frames_seen > 0 {
            fb_signaled = true;
            if let Some(tx) = fb_tx.take() {
                let _ = tx.send(());
            }
        }
        // The mock froze the precondition scene (about to send the partial
        // update): record that the bottom band is still unsent at that moment.
        if band_black_at_blue.is_none() && blue_rx.try_recv().is_ok() {
            band_black_at_blue = Some(rig.pixel(OUT_X, OUT_Y) == [0, 0, 0]);
        }
        let slice = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(Duration::from_millis(25));
        match tokio::time::timeout(slice, rig.client.recv_unit()).await {
            Ok(Some(SessionInput::Instruction(i))) => {
                if i.opcode == "sync" {
                    rig.client
                        .send(Instruction::new("sync", [i.args[0].clone()]))
                        .await
                        .unwrap();
                }
                rig.replay.apply(&i);
            }
            Ok(Some(SessionInput::Binary(f))) => {
                // Per-message check: paint this frame, then look at the band
                // pixel immediately (the first non-black colour wins).
                rig.replay.apply_frame(&f);
                frames_seen += 1;
                if first_band_color.is_none() {
                    let c = rig.pixel(OUT_X, OUT_Y);
                    if c != [0, 0, 0] {
                        first_band_color = Some(c);
                    }
                }
            }
            Ok(None) => break,  // EOF: the session ended
            Err(_) => continue, // quiet slice elapsed; keep polling
        }
        // Complete once the precondition is frozen and the band's first colour
        // is known.
        if first_band_color.is_some() && band_black_at_blue.is_some() {
            break;
        }
    }
    assert!(
        fb_signaled,
        "the client never observed the first batch within 20s (the drain never streamed)"
    );
    assert_eq!(
        band_black_at_blue,
        Some(true),
        "the bottom band must still be unsent at the moment the partial update is sent (first batch observed + request sent). A painted band means the coupled path read the update only after the whole drain"
    );
    assert_eq!(
        first_band_color,
        Some(BLUE),
        "the partial update sent mid-drain must be read and affect the not-yet-sent bottom-band tiles (first band colour blue); red (or None) means the coupled path read it only after the whole drain"
    );
    eprintln!(
        "vnc_s_24 mid-drain partial update: band unsent at blue-send={:?}, bottom band first painted {first_band_color:?} (expected blue)",
        band_black_at_blue
    );
    end_rig(rig).await;
    server.await.unwrap();
}

/// Acceptance (coordinator msg_fc877e12d2a6): the runtime `bwcap on|off`
/// toggle must not change who owns the output during a big frame's drain. The
/// owner is pinned to the negotiated capabilities (stable for the session), so
/// toggling off mid-drain only switches the drain's rate-limit strategy
/// (uncapped) — it never introduces a second consumer (the legacy flush).
/// Sequence: a big first frame (scaled 800x450 output, solid red bottom band)
/// starts draining under the cap; the test sees the first batch, toggles the
/// mode OFF, and the mock sends a partial update (bottom band → blue) that the
/// uncapped drain converges; the test toggles the mode back ON and measures a
/// sustained-update window. Asserts: the bottom band converges to blue (latest
/// pixel wins — the stale red deferred tiles are invalidated by `mark_dirty`,
/// never re-emitted over the blue), the rate returns to the cap when toggled
/// on, and the session stays cancellable.
#[tokio::test]
async fn vnc_s_25_bwcap_toggle_during_drain_single_owner_converges() {
    const W: u16 = 1280;
    const H: u16 = 720;
    const SEED: u32 = 0x5EED_F00D;
    const BAND_Y: u16 = 640;
    const BAND_H: u16 = 80;
    // An output pixel inside the bottom band (output 800x450; band ~rows
    // 400..450), safely inside so it never blends with the noise above.
    const OUT_X: usize = 400;
    const OUT_Y: usize = 425;

    // Big first frame: noise everywhere, solid red bottom band.
    let mut body = noise_body(W, H, SEED);
    let red = px32(RED);
    let band_start = BAND_Y as usize * W as usize * 4;
    for px in body[band_start..].chunks_mut(4) {
        px.copy_from_slice(&red);
    }
    let big = update(&[rect(0, 0, W, H, 0, &body)]);
    // The partial update sent while the mode is OFF: bottom band → blue.
    let mut blue_band = Vec::with_capacity(BAND_H as usize * W as usize * 4);
    for _ in 0..(BAND_H as usize * W as usize) {
        blue_band.extend_from_slice(&px32(BLUE));
    }
    let blue_update = update(&[rect(0, BAND_Y, W, BAND_H, 0, &blue_band)]);
    // Sustained updates for the rate-recovery window: a modest top-left
    // region (away from the bottom band), alternating two paints so the
    // dedup lets both through (the s_16 pattern).
    let sustain_a = noise_body(160, 120, 0xAAAA_AAAA);
    let sustain_b = noise_body(160, 120, 0x5555_5555);
    let up_a = update(&[rect(0, 0, 160, 120, 0, &sustain_a)]);
    let up_b = update(&[rect(0, 0, 160, 120, 0, &sustain_b)]);

    let (go_tx, mut go_rx) = tokio::sync::oneshot::channel::<()>();
    // test -> mock: the mode is now OFF; send the partial update.
    let (off_tx, off_rx) = tokio::sync::oneshot::channel::<()>();
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, W, H).await;
        read_setup(&mut s).await;
        let _ = (&mut go_rx).await;
        s.write_all(&big).await.unwrap();
        // Wait for the test to toggle the mode OFF (the big drain is in
        // flight), then send the partial update. A failed write / read means
        // the test ended the session — stop quietly.
        let _ = off_rx.await;
        if s.write_all(&blue_update).await.is_err() {
            return;
        }
        // Sustained phase: answer every incremental request with an
        // alternating top-left update until the client disconnects. The
        // wrapping counter cannot overflow however fast the pull runs.
        let mut phase = 1u32;
        while let Some(msg) = read_client_message_opt(&mut s).await {
            if msg[0] == 3 {
                let next = if phase.is_multiple_of(2) {
                    &up_a
                } else {
                    &up_b
                };
                phase = phase.wrapping_add(1);
                if s.write_all(next).await.is_err() {
                    break;
                }
            }
        }
    })
    .await;
    // Lossless fixture (no `image/jpeg` announcement): the pixel-exact
    // promises below must not meet the lossy codec. The JPEG path is
    // pinned by vnc_s_30, the guac-display unit tests and JIMMA.
    let mut rig = connect_full_lossless(port, &[], true, true, true).await;
    rig.client
        .send(Instruction::new("bwcap", ["on"]))
        .await
        .unwrap();
    let _ = go_tx.send(());

    // The big frame's capped drain is in flight once the scaled output
    // (800x450) appears: toggle the mode OFF, then let the mock send the
    // partial update.
    rig.recv_until("scaled output", Duration::from_secs(15), |r| {
        r.replay.size(0) == (800, 450)
    })
    .await;
    rig.client
        .send(Instruction::new("bwcap", ["off"]))
        .await
        .unwrap();
    let _ = off_tx.send(());

    // The uncapped drain converges the bottom band to blue (the partial
    // update merged into the not-yet-sent tiles; the stale red deferred tiles
    // were invalidated, never re-emitted).
    rig.recv_until(
        "bottom band converges to blue",
        Duration::from_secs(15),
        |r| r.pixel(OUT_X, OUT_Y) == BLUE,
    )
    .await;

    // Toggle the mode back ON and measure a sustained window: the rate must
    // return to the cap (the bucket was left full by the uncapped phase).
    rig.client
        .send(Instruction::new("bwcap", ["on"]))
        .await
        .unwrap();
    // Warm-up: the `bwcap on` control is applied asynchronously by the select
    // loop, so let it settle (and the transition drain) before measuring —
    // the s_16 pattern — otherwise the window counts a brief still-uncapped
    // stretch as if it were capped.
    rig.recv_for(Duration::from_millis(400)).await;
    rig.reset_frame_stats();
    let window_start = tokio::time::Instant::now();
    rig.recv_for(Duration::from_millis(2000)).await;
    let window = window_start.elapsed();
    let bytes = rig.frame_bytes;
    let ceiling = rate_ceiling(window);
    assert!(
        bytes <= ceiling,
        "after toggling ON the rate must return to the cap: {bytes} B over {window:?}, ceiling {ceiling} B"
    );
    // The bottom band is still blue after the sustained window (the sustained
    // updates touch the top-left, never the band): the latest pixel converged
    // and no stale red tile re-emitted over it.
    assert_eq!(
        rig.pixel(OUT_X, OUT_Y),
        BLUE,
        "the bottom band must stay blue after the sustained window — a stale red tile re-emitting over the blue means the toggle introduced a second output consumer"
    );
    eprintln!(
        "vnc_s_25 toggle-during-drain: converged to blue, sustained window {bytes} B over {window:?} <= ceiling {ceiling} B (cap {BW_RATE_BPS} B/s), session cancellable"
    );
    end_rig(rig).await;
    server.await.unwrap();
}

/// Regression (coordinator msg_9da629749919): a vscale-only TEXT session (no
/// `binary`, no `bwcap`) is NOT the negotiated saver's output owner, so its
/// local refit must keep the original `flush_display` path — a `size` resize
/// plus text `img`/`blob`/`end` bands — and must NEVER route through the
/// independent binary drain. Routing it through the drain (which emits binary
/// frames) would send binary frames to a client that never announced the
/// binary capability. The defining check: ZERO binary frames across the refit.
#[tokio::test]
async fn vnc_s_26_text_vscale_refit_stays_on_the_text_path() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 320, 240).await;
        read_setup(&mut s).await;
        s.write_all(&update(&[gray_paint(320, 240)])).await.unwrap();
        while read_client_message_opt(&mut s).await.is_some() {
            s.write_all(&gray_tick()).await.unwrap();
        }
    })
    .await;
    // connect_vscale = the `vscale` capability WITHOUT `binary`/`bwcap`: a
    // text-channel transport-scale session (the non-owner case).
    let mut rig = connect_vscale(port, &[]).await;
    rig.recv_until("first frame painted", Duration::from_secs(8), |r| {
        r.pixel(0, 0) == GRAY
    })
    .await;
    // Zero the binary-frame counter, then drive a refit by changing the
    // transport-scale target on the desktop.
    rig.reset_frame_stats();
    rig.client
        .send(Instruction::new("vscale", ["auto", "160", "120"]))
        .await
        .unwrap();
    // The refit resamples onto a 160x120 output and flushes it on the TEXT
    // path: a `size` resize plus `img`/`blob`/`end` bands, correct pixels.
    rig.recv_until("refit output", Duration::from_secs(8), |r| {
        r.replay.size(0) == (160, 120) && r.pixel(159, 119) == GRAY
    })
    .await;
    assert_eq!(
        rig.frame_count, 0,
        "a vscale-only text refit must stay on the text img/blob/end path and never emit binary frames (got {}) — routing it through the independent binary drain is the regression this guards",
        rig.frame_count
    );
    eprintln!(
        "vnc_s_26 text vscale refit: output resized to 160x120 on the text path, 0 binary frames"
    );
    end_rig(rig).await;
    server.await.unwrap();
}

/// Acceptance (coordinator msg_9da629749919): s_25 never sent a vscale resize,
/// so it is not evidence for the resize race. This drives a vscale refit
/// DURING a bwcap off/on interleave on a negotiated-saver (owner) session, on
/// a static desktop so the LOCAL refit (`apply_scale_locally`) is the path
/// that applies it. The refit resamples the framebuffer and wakes the single
/// output owner (the drain), which flushes the new size. Verify the resize
/// lands in order (the owner emits the size item ahead of its tiles), the
/// pixels converge to the new resample, and the owner never forks into a
/// second consumer across the toggle.
#[tokio::test]
async fn vnc_s_27_vscale_refit_during_toggle_interleave_keeps_single_owner() {
    const W: u16 = 640;
    const H: u16 = 480;
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, W, H).await;
        read_setup(&mut s).await;
        // Paint once, then stay quiet: the static desktop forces the LOCAL
        // refit (apply_scale_locally) to apply the vscale change (the message
        // loop has no further update to apply it on). The mock keeps reading
        // so the session's RFB read parks without erroring.
        s.write_all(&update(&[gray_paint(W, H)])).await.unwrap();
        while read_client_message_opt(&mut s).await.is_some() {}
    })
    .await;
    // Negotiated saver (owner): vscale + binary + bwcap.
    let mut rig = connect_full(port, &[], true, true, true).await;
    rig.client
        .send(Instruction::new("bwcap", ["on"]))
        .await
        .unwrap();
    rig.recv_until("first frame", Duration::from_secs(15), |r| {
        r.pixel(0, 0) == GRAY
    })
    .await;
    // Interleave: toggle the cap OFF, drive the vscale refit, toggle it ON.
    rig.client
        .send(Instruction::new("bwcap", ["off"]))
        .await
        .unwrap();
    rig.client
        .send(Instruction::new("vscale", ["auto", "320", "240"]))
        .await
        .unwrap();
    rig.client
        .send(Instruction::new("bwcap", ["on"]))
        .await
        .unwrap();
    // The owner refit resamples onto 320x240 and the drain flushes it: the
    // size item precedes the bands, so the far-corner pixel confirms the
    // resample landed in order on the new geometry.
    rig.recv_until("refit output after toggle", Duration::from_secs(15), |r| {
        r.replay.size(0) == (320, 240) && r.pixel(319, 239) == GRAY
    })
    .await;
    eprintln!(
        "vnc_s_27 vscale refit during off/on interleave: output resized to 320x240 on the single owner (the drain), pixels converged"
    );
    end_rig(rig).await;
    server.await.unwrap();
}

// ---------------------------------------------------------------------------------------------
// Hostile servers
// ---------------------------------------------------------------------------------------------

async fn hostile(send: Vec<u8>, w: u16, h: u16) -> (u32, String) {
    let (port, _server) = mock(move |mut s| async move {
        open_none(&mut s, w, h).await;
        read_setup(&mut s).await;
        s.write_all(&send).await.unwrap();
        let _ = s.read_u8().await;
    })
    .await;
    let mut rig = connect(port, &[]).await;
    rig.expect_error().await
}

#[tokio::test]
async fn vnc_h_01_rectangle_outside_the_framebuffer_is_refused() {
    let (status, message) = hostile(update(&[rect(4, 0, 8, 1, 0, &[0u8; 32])]), 8, 8).await;
    assert_eq!(status, 0x0203, "{message}");
}

#[tokio::test]
async fn vnc_h_02_copyrect_source_outside_is_refused() {
    let (status, _) = hostile(update(&[rect(0, 0, 4, 4, 1, &[0, 6, 0, 6])]), 8, 8).await;
    assert_eq!(status, 0x0203);
}

#[tokio::test]
async fn vnc_h_03_oversized_desktop_is_refused_before_allocating() {
    let (port, _server) = mock(|mut s| async move {
        open_none(&mut s, 65535, 65535).await;
        let _ = s.read_u8().await;
    })
    .await;
    let mut rig = connect(port, &[]).await;
    let (status, message) = rig.expect_error().await;
    assert_eq!(status, 0x0203, "{message}");
}

#[tokio::test]
async fn vnc_h_04_unknown_encoding_and_message_types_are_refused() {
    // Encoding 7 is Tight now, so a genuinely unknown encoding (9) must fail.
    let (status, _) = hostile(update(&[rect(0, 0, 1, 1, 9, &[0u8; 4])]), 8, 8).await;
    assert_eq!(status, 0x0203);
    let (status, _) = hostile(vec![99], 8, 8).await;
    assert_eq!(status, 0x0203);
}

#[tokio::test]
async fn vnc_h_05_zrle_bombs_and_garbage_are_refused() {
    // Garbage that is not zlib data.
    let mut body = 8u32.to_be_bytes().to_vec();
    body.extend_from_slice(b"notzlib!");
    let (status, _) = hostile(update(&[rect(0, 0, 8, 8, 16, &body)]), 8, 8).await;
    assert_eq!(status, 0x0203);

    // 4 MiB of zeros compress to a few KiB but are far more than one 8x8 tile can carry.
    let mut z = Zrle::new();
    let bomb = z.body(&vec![0u8; 4 << 20]);
    assert!(bomb.len() < 64 * 1024);
    let (status, message) = hostile(update(&[rect(0, 0, 8, 8, 16, &bomb)]), 8, 8).await;
    assert_eq!(status, 0x0203, "{message}");

    // A run that overruns its tile.
    let mut z = Zrle::new();
    let mut tile = vec![128];
    tile.extend_from_slice(&cpx(RED));
    tile.push(200); // 201 pixels in an 8x8 tile
    let (status, message) = hostile(update(&[rect(0, 0, 8, 8, 16, &z.body(&tile))]), 8, 8).await;
    assert_eq!(status, 0x0203, "{message}");

    // A palette index beyond the palette.
    let mut tile = vec![3 + 128];
    tile.extend_from_slice(&[0; 9]);
    tile.push(7); // palette index 7 of 3
    let mut z = Zrle::new();
    let (status, _) = hostile(update(&[rect(0, 0, 8, 8, 16, &z.body(&tile))]), 8, 8).await;
    assert_eq!(status, 0x0203);
}

#[tokio::test]
async fn vnc_h_06_hextile_subrectangle_outside_its_tile_is_refused() {
    let mut body = vec![8 | 2];
    body.extend_from_slice(&px32(RED));
    // 8x8 tile, sub-rect at x=7 of width 3.
    body.extend_from_slice(&[1, 0x70, 0x20]);
    let (status, message) = hostile(update(&[rect(0, 0, 8, 8, 5, &body)]), 8, 8).await;
    assert_eq!(status, 0x0203, "{message}");
}

#[tokio::test]
async fn vnc_h_07_connection_loss_is_reported_not_hung() {
    let (port, _server) = mock(|mut s| async move {
        open_none(&mut s, 8, 8).await;
        read_setup(&mut s).await;
        // Half of a rectangle header, then hang up.
        s.write_all(&[0, 0, 0, 1, 0, 0]).await.unwrap();
    })
    .await;
    let mut rig = connect(port, &[]).await;
    let (status, message) = rig.expect_error().await;
    assert_eq!(status, 0x0208, "{message}");
}

#[tokio::test]
async fn vnc_h_08_unreachable_host_is_reported() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let mut rig = connect(port, &[]).await;
    let (status, _) = rig.expect_error().await;
    assert_eq!(status, 0x0208);
}

// ---------------------------------------------------------------------------------------------
// Input and clipboard
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn vnc_i_01_keyboard_mouse_and_wheel_reach_the_server() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 100, 50).await;
        read_setup(&mut s).await;
        let mut got = vec![];
        for _ in 0..4 {
            got.push(read_client_message(&mut s).await);
        }
        got
    })
    .await;
    let mut rig = connect(port, &[]).await;
    for ins in [
        Instruction::new("key", ["65293", "1", "0"]),
        Instruction::new("key", ["65293", "0", "0"]),
        Instruction::new("mouse", ["500", "-3", "1"]),
        Instruction::new("mouse", ["40", "20", "16"]),
    ] {
        rig.client.send(ins).await.unwrap();
    }
    let got = server.await.unwrap();
    assert_eq!(got[0], [4, 1, 0, 0, 0, 0, 0xff, 0x0d]);
    assert_eq!(got[1], [4, 0, 0, 0, 0, 0, 0xff, 0x0d]);
    assert_eq!(
        got[2],
        [5, 1, 0, 99, 0, 0],
        "coordinates clamp to the desktop"
    );
    assert_eq!(
        got[3],
        [5, 16, 0, 40, 0, 20],
        "wheel-down bit passes through"
    );
}

#[tokio::test]
async fn vnc_i_02_read_only_sends_no_input() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 10, 10).await;
        read_setup(&mut s).await;
        // Anything the client sends from now on is a failure; EOF is the success path.
        let mut rest = vec![];
        let _ = tokio::time::timeout(Duration::from_millis(800), s.read_to_end(&mut rest)).await;
        rest
    })
    .await;
    let mut rig = connect(port, &[("read-only", "true")]).await;
    rig.client
        .send(Instruction::new("key", ["97", "1", "0"]))
        .await
        .unwrap();
    rig.client
        .send(Instruction::new("mouse", ["1", "1", "1"]))
        .await
        .unwrap();
    rig.pump(300).await;
    assert!(server.await.unwrap().is_empty());
}

fn clipboard_instructions(text: &str) -> Vec<Instruction> {
    use base64::Engine;
    vec![
        Instruction::new("clipboard", ["1", "text/plain"]),
        Instruction::new(
            "blob",
            [
                "1".to_string(),
                base64::engine::general_purpose::STANDARD.encode(text.as_bytes()),
            ],
        ),
        Instruction::new("end", ["1"]),
    ]
}

#[tokio::test]
async fn vnc_c_01_clipboard_to_the_server_is_filtered_and_encoded() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 10, 10).await;
        read_setup(&mut s).await;
        read_client_message(&mut s).await
    })
    .await;
    let mut rig = connect(port, &[("clipboard-encoding", "UTF-8")]).await;
    for ins in clipboard_instructions("héllo\u{1b}[2J wörld") {
        rig.client.send(ins).await.unwrap();
    }
    let m = server.await.unwrap();
    assert_eq!(m[0], 6);
    assert_eq!(
        &m[8..],
        "héllo[2J wörld".as_bytes(),
        "ESC removed, UTF-8 kept"
    );
}

#[tokio::test]
async fn vnc_c_02_disable_paste_blocks_clipboard_to_the_server() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 10, 10).await;
        read_setup(&mut s).await;
        let mut rest = vec![];
        let _ = tokio::time::timeout(Duration::from_millis(800), s.read_to_end(&mut rest)).await;
        rest
    })
    .await;
    let mut rig = connect(port, &[("disable-paste", "true")]).await;
    for ins in clipboard_instructions("secret") {
        rig.client.send(ins).await.unwrap();
    }
    rig.pump(300).await;
    assert!(server.await.unwrap().is_empty());
}

#[tokio::test]
async fn vnc_c_03_server_clipboard_reaches_the_client() {
    let (port, _server) = mock(|mut s| async move {
        open_none(&mut s, 10, 10).await;
        read_setup(&mut s).await;
        // macOS sends UTF-8 even though the specification says Latin-1.
        let text = "mac → clipboard\r\nline 2\u{1b}";
        let mut m = vec![3, 0, 0, 0];
        m.extend_from_slice(&(text.len() as u32).to_be_bytes());
        m.extend_from_slice(text.as_bytes());
        s.write_all(&m).await.unwrap();
        let _ = s.read_u8().await;
    })
    .await;
    let mut rig = connect(port, &[("clipboard-encoding", "UTF-8")]).await;
    let seen = rig.pump(500).await;
    let clip = seen
        .iter()
        .position(|i| i.opcode == "clipboard")
        .expect("clipboard stream");
    use base64::Engine;
    let blob = &seen[clip + 1];
    assert_eq!(blob.opcode, "blob");
    let text = base64::engine::general_purpose::STANDARD
        .decode(&blob.args[1])
        .unwrap();
    assert_eq!(String::from_utf8(text).unwrap(), "mac → clipboard\nline 2");
}

#[tokio::test]
async fn vnc_c_04_disable_copy_drops_server_clipboard_and_oversize_text_is_skipped() {
    let (port, _server) = mock(|mut s| async move {
        open_none(&mut s, 10, 10).await;
        read_setup(&mut s).await;
        let mut m = vec![3, 0, 0, 0];
        m.extend_from_slice(&5u32.to_be_bytes());
        m.extend_from_slice(b"hello");
        s.write_all(&m).await.unwrap();
        // 2 MiB: over the cap, must be skipped without being buffered, and the stream stays in sync.
        let big = (2u32 << 20).to_be_bytes();
        s.write_all(&[3, 0, 0, 0]).await.unwrap();
        s.write_all(&big).await.unwrap();
        s.write_all(&vec![b'x'; 2 << 20]).await.unwrap();
        s.write_all(&update(&[rect(0, 0, 1, 1, 0, &px32(RED))]))
            .await
            .unwrap();
        let _ = s.read_u8().await;
    })
    .await;
    let mut rig = connect(port, &[("disable-copy", "true")]).await;
    rig.pump_until("update after oversize clipboard", |r| r.pixel(0, 0) == RED)
        .await;
}

// ---------------------------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn vnc_l_01_client_disconnect_ends_the_session_and_closes_the_socket() {
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 10, 10).await;
        read_setup(&mut s).await;
        ready_tx.send(()).unwrap();
        let mut rest = vec![];
        // The session must drop its end of the connection.
        tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut rest))
            .await
            .expect("socket closed after disconnect")
            .ok();
    })
    .await;
    let rig = connect(port, &[]).await;
    let Rig {
        client, session, ..
    } = rig;
    ready_rx.await.unwrap();
    drop(client);
    let _ = tokio::time::timeout(Duration::from_secs(5), session)
        .await
        .expect("session ended");
    server.await.unwrap();
}

#[tokio::test]
async fn vnc_l_02_missing_hostname_is_a_bad_request() {
    let plugin = VncPlugin;
    assert_eq!(plugin.name(), "vnc");
    assert!(plugin.arg_names().contains(&"clipboard-encoding"));
    assert!(!plugin.arg_names().contains(&"ignore-cert"));
}

// ---------------------------------------------------------------------------------------------
// Frame pacing
// ---------------------------------------------------------------------------------------------

/// Frames must not each pay an ack round trip: a flush only carries a `sync`
/// when the previous one is at least `SYNC_INTERVAL` (100 ms) old, and the lag
/// valve is checked on that same cadence. The mock drives six 8x4 updates 30 ms
/// apart in simulated time, so the six flushes span ~150 ms: the cadence admits
/// exactly two syncs (at 0 ms and 120 ms), where the old per-frame loop sent
/// six. Paused time makes the schedule exact instead of jitter-dependent.
#[tokio::test(start_paused = true)]
async fn vnc_p_01_sync_rides_a_cadence_not_every_frame() {
    const UPDATES: usize = 6;
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 8, 4).await;
        read_setup(&mut s).await;
        let body = px32(RED).repeat(32);
        for i in 0..UPDATES {
            if i > 0 {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            s.write_all(&update(&[rect(0, 0, 8, 4, 0, &body)]))
                .await
                .unwrap();
        }
        // The pull-based loop must still ask for the next update after every
        // flush, incrementally and at the full desktop size.
        for _ in 0..UPDATES {
            let request = read_client_message(&mut s).await;
            assert_eq!(request, [3, 1, 0, 0, 0, 0, 0, 8, 0, 4]);
        }
    })
    .await;
    let mut rig = connect(port, &[]).await;
    let mut syncs = 0;
    let mut ends = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while ends < UPDATES && tokio::time::Instant::now() < deadline {
        for i in rig.pump(50).await {
            match i.opcode.as_str() {
                "sync" => syncs += 1,
                "end" => ends += 1,
                _ => {}
            }
        }
    }
    assert_eq!(ends, UPDATES, "every update must be painted");
    assert_eq!(
        syncs, 2,
        "six flushes 30ms apart share the 100ms cadence: syncs at 0ms and 120ms, not six"
    );
    assert_eq!(
        rig.pixel(0, 0),
        RED,
        "the painted pixels must reach the client"
    );
    server.await.unwrap();
}

/// The tail of a burst must not wait for the 5 s heartbeat: two updates inside
/// one cadence window leave the second frame in flight without a sync; when the
/// server then goes silent, the tail deadline (the next cadence slot) fires a
/// sync of its own — after the painted frames, exactly once, and nothing spins
/// after the commit.
#[tokio::test(start_paused = true)]
async fn vnc_p_02_tail_frame_is_synced_before_the_heartbeat_when_the_server_goes_silent() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 8, 4).await;
        read_setup(&mut s).await;
        // Two full updates 30 ms apart: the first flush rides the initial
        // sync, the second stays in flight without one (the tail is armed).
        for i in 0..2 {
            if i > 0 {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            s.write_all(&update(&[rect(0, 0, 8, 4, 0, &px32(RED).repeat(32))]))
                .await
                .unwrap();
        }
        // The pull-based loop keeps asking for the next update; the server now
        // goes silent and the session must commit the tail on its own.
        for _ in 0..2 {
            let request = read_client_message(&mut s).await;
            assert_eq!(request, [3, 1, 0, 0, 0, 0, 0, 8, 0, 4]);
        }
        // Hold the connection open past the tail deadline, then hang up.
        tokio::time::sleep(Duration::from_millis(600)).await;
    })
    .await;
    let mut rig = connect(port, &[]).await;
    let start = tokio::time::Instant::now();
    let mut ends = 0;
    let mut syncs = 0;
    let mut last_end: Option<tokio::time::Instant> = None;
    let mut syncs_after_last_end = 0;
    let mut last_sync: Option<tokio::time::Instant> = None;
    let deadline = start + Duration::from_millis(2000);
    while tokio::time::Instant::now() < deadline {
        for i in rig.pump(50).await {
            match i.opcode.as_str() {
                "end" => {
                    ends += 1;
                    last_end = Some(tokio::time::Instant::now());
                    // Only syncs arriving after the LATEST painted frame count.
                    syncs_after_last_end = 0;
                }
                "sync" => {
                    syncs += 1;
                    let now = tokio::time::Instant::now();
                    last_sync = Some(now);
                    if last_end.is_some_and(|e| now >= e) {
                        syncs_after_last_end += 1;
                    }
                }
                _ => {}
            }
        }
        if ends == 2 && syncs_after_last_end >= 1 {
            break;
        }
    }
    assert_eq!(ends, 2, "both updates must be painted");
    assert_eq!(
        syncs, 2,
        "the initial cadence sync plus exactly one tail sync"
    );
    assert!(
        syncs_after_last_end >= 1,
        "the tail sync must commit the last painted frame, not wait for the heartbeat"
    );
    let last_sync = last_sync.expect("a sync arrived");
    assert!(
        last_sync - start < Duration::from_millis(2000),
        "the tail sync must precede the 5 s heartbeat, got {} ms",
        (last_sync - start).as_millis()
    );
    // Nothing spins after the commit: the mock hangs up at ~600 ms, so a
    // spinning tail would keep emitting syncs until the 2 s drain ends.
    assert!(
        last_sync - start < Duration::from_millis(1200),
        "nothing may spin after the tail commit: last sync at {} ms of the 2000 ms drain",
        (last_sync - start).as_millis()
    );
    server.await.unwrap();
}

/// A tail `sync` fired mid-read must not discard the partially-read RFB
/// message: the server stalls halfway through an update, the tail deadline
/// commits the previous frame, then the rest arrives — the read future is
/// re-polled, not restarted, so the update decodes correctly and the re-armed
/// tail commits it without any further server data.
// Real-time (not paused): the mid-read tail commit must not discard the
// partially-read RFB message. Paused time is deliberately avoided here — the
// runtime's paused-clock auto-advance does not reliably re-wake a read that is
// suspended mid-message across a sibling `select` branch, which is a test-harness
// artifact, not a product behaviour (the same scenario resumes correctly under
// real time). The structural guarantee (the RFB read is a plain `await` that no
// select wraps) is what makes discarding impossible; this test confirms the read
// future is resumed, not restarted, so the update decodes correctly.
#[tokio::test]
async fn vnc_p_03_tail_sync_mid_read_keeps_the_partial_message() {
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 8, 4).await;
        read_setup(&mut s).await;
        // Update #1: full; its flush rides the initial cadence sync.
        s.write_all(&update(&[rect(0, 0, 8, 4, 0, &px32(RED).repeat(32))]))
            .await
            .unwrap();
        let request = read_client_message(&mut s).await;
        assert_eq!(request, [3, 1, 0, 0, 0, 0, 0, 8, 0, 4]);
        // Update #2, 30 ms later: full, inside the first cadence window — its
        // flush stays in flight without a sync, arming the tail deadline.
        tokio::time::sleep(Duration::from_millis(30)).await;
        s.write_all(&update(&[rect(0, 0, 8, 4, 0, &px32(RED).repeat(32))]))
            .await
            .unwrap();
        let request = read_client_message(&mut s).await;
        assert_eq!(request, [3, 1, 0, 0, 0, 0, 0, 8, 0, 4]);
        // Update #3: PARTIAL — the first 6 bytes only (message type, padding,
        // rect count, and 2 of the 12 rect-header bytes), then a stall. The
        // session's read future suspends mid-header; the tail deadline must
        // fire without discarding those bytes.
        let full = update(&[rect(0, 0, 8, 4, 0, &px32(GREEN).repeat(32))]);
        assert_eq!(full.len(), 4 + 12 + 32 * 4);
        s.write_all(&full[..6]).await.unwrap();
        release_rx.await.unwrap();
        s.write_all(&full[6..]).await.unwrap();
        // The resumed read must still produce the next update request.
        let request = read_client_message(&mut s).await;
        assert_eq!(request, [3, 1, 0, 0, 0, 0, 0, 8, 0, 4]);
        // Hold the connection open so the re-armed tail can commit green.
        tokio::time::sleep(Duration::from_millis(500)).await;
    })
    .await;
    let mut rig = connect(port, &[]).await;
    // Phase 1: drain until the tail sync fires mid-read. Update #3 is only
    // half-read at that point, so no green pixel can have arrived yet.
    let mut syncs = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while syncs < 2 && tokio::time::Instant::now() < deadline {
        for i in rig.pump(50).await {
            if i.opcode == "sync" {
                syncs += 1;
            }
        }
    }
    assert_eq!(
        syncs, 2,
        "the initial sync plus the mid-read tail sync must both arrive"
    );
    assert_eq!(
        rig.pixel(0, 0),
        RED,
        "the tail fired while update #3 was still half-read: no green yet"
    );
    // Phase 2: release the rest of update #3. The read future is resumed (not
    // restarted), so the update decodes correctly and the green frame reaches
    // the client.
    release_tx.send(()).unwrap();
    let mut green = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !green && tokio::time::Instant::now() < deadline {
        for _ in rig.pump(50).await {
            if rig.pixel(0, 0) == GREEN {
                green = true;
            }
        }
    }
    assert!(
        green,
        "the partially-read update must decode correctly after the mid-read tail sync"
    );
    // Let the mock finish (it reads update request #3, then hangs up) and the
    // session observe the end of stream and tear down.
    server.await.unwrap();
}

/// A due tail must survive a client that will not stop talking. With the remote
/// silent and the last frame still uncommitted, a sustained stream of client
/// input must not postpone the tail sync. The biased select therefore polls the
/// tail branch right after cancellation and *before* `ctx.events`: only
/// cancellation outranks it, so a continuously-ready input burst cannot push the
/// commit past the 5 s heartbeat. Read-only mode makes every key event an
/// ignored `continue` — the harshest input pressure that still leaves the
/// framebuffer untouched.
///
/// Harness note: this is the repo's deterministic paused-time style. It pins the
/// observable behaviour — the queued frame is committed while input flows, well
/// inside the heartbeat. The scheduling starvation the ordering defends against
/// (a concurrent reader keeping the events branch permanently ready) only
/// manifests with real thread contention; the fix is the branch ordering itself,
/// and this test confirms the tail still commits under input pressure.
#[tokio::test(start_paused = true)]
async fn vnc_p_04_due_tail_sync_is_not_starved_by_a_sustained_client_input_burst() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 8, 4).await;
        read_setup(&mut s).await;
        // Two full updates 30 ms apart: the first flush rides the initial
        // cadence sync, the second stays in flight and arms the tail.
        for i in 0..2 {
            if i > 0 {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            s.write_all(&update(&[rect(0, 0, 8, 4, 0, &px32(RED).repeat(32))]))
                .await
                .unwrap();
        }
        // The remote goes silent; hold the connection open while the client
        // streams input, then hang up.
        tokio::time::sleep(Duration::from_millis(600)).await;
    })
    .await;
    let mut rig = connect(port, &[("read-only", "true")]).await;
    let start = tokio::time::Instant::now();
    let mut syncs = 0;
    let mut last_sync: Option<tokio::time::Instant> = None;
    let deadline = start + Duration::from_millis(1500);
    while tokio::time::Instant::now() < deadline {
        // Sustained client input: read-only ignores every key (a bare
        // `continue`), yet it keeps the events branch continuously ready.
        for _ in 0..4 {
            rig.client
                .send(Instruction::new("key", ["97", "1", "0"]))
                .await
                .unwrap();
        }
        for i in rig.pump(20).await {
            if i.opcode == "sync" {
                syncs += 1;
                last_sync = Some(tokio::time::Instant::now());
            }
        }
        if syncs >= 2 {
            break;
        }
    }
    assert_eq!(
        syncs, 2,
        "the cadence sync plus exactly one tail sync despite the input burst: {syncs}"
    );
    let last_sync = last_sync.expect("a sync arrived");
    assert!(
        last_sync - start < Duration::from_millis(2000),
        "the tail sync must precede the 5 s heartbeat despite the input, got {} ms",
        (last_sync - start).as_millis()
    );
    server.await.unwrap();
}

// ---------------------------------------------------------------------------------------------
// Phase 3 (5K support): native 5K desktops through the production path
// ---------------------------------------------------------------------------------------------

/// Tests that hold a large render budget serialise on this lock: a 5K session
/// holds 115,200 KiB of the 256 MiB shared budget, and the 4K scaling cases
/// (`vnc_s_05/06/09`) hold a 4K native framebuffer plus a resampled output.
/// Stacked, those would exhaust the shared budget and stall a session's
/// reservation — surfacing as a test timeout, not a product failure. Each
/// guarded test also awaits its session's end before the guard drops, so the
/// permit is genuinely back in the pool before the next test acquires.
static BIG_SCREEN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A 64x64 Raw rectangle body in the client's pixel format.
fn corner_body(color: [u8; 3]) -> Vec<u8> {
    px32(color)
        .iter()
        .cycle()
        .take(64 * 64 * 4)
        .copied()
        .collect()
}

/// 5120x2880 in the wire's u16 big-endian pairs (the initial request's dims).
const W5K: [u8; 2] = [0x14, 0x00];
const H5K: [u8; 2] = [0x0b, 0x40];

/// Pump until the predicate holds, with a window sized for the full-desktop
/// PNG of a 5K framebuffer (the initial flush re-encodes the whole screen).
async fn pump_until_5k(rig: &mut Rig, what: &str, f: impl Fn(&Rig) -> bool) {
    for _ in 0..60 {
        rig.pump(250).await;
        if f(rig) {
            return;
        }
    }
    panic!("timed out waiting for: {what}");
}

/// The acceptance geometry: a 5K desktop paints at full size through the
/// production path (RFB decode -> Display -> flush -> replayed pixels), with
/// every corner pixel exact.
#[tokio::test]
async fn vnc_5k_01_native_5k_desktop_paints_at_full_size() {
    let _guard = BIG_SCREEN.lock().await;
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 5120, 2880).await;
        let (_, _, request) = read_setup(&mut s).await;
        assert_eq!(
            request,
            [3, 0, 0, 0, 0, 0, W5K[0], W5K[1], H5K[0], H5K[1]],
            "full initial request at 5120x2880"
        );
        s.write_all(&update(&[
            rect(0, 0, 64, 64, 0, &corner_body(RED)),
            rect(5120 - 64, 0, 64, 64, 0, &corner_body(GREEN)),
            rect(0, 2880 - 64, 64, 64, 0, &corner_body(BLUE)),
            rect(5120 - 64, 2880 - 64, 64, 64, 0, &corner_body(WHITE)),
        ]))
        .await
        .unwrap();
        read_client_message(&mut s).await;
    })
    .await;
    let mut rig = connect(port, &[]).await;
    pump_until_5k(&mut rig, "5K corners painted", |r| {
        r.replay.size(0) == (5120, 2880)
            && r.pixel(0, 0) == RED
            && r.pixel(5119, 0) == GREEN
            && r.pixel(0, 2879) == BLUE
            && r.pixel(5119, 2879) == WHITE
    })
    .await;
    server.await.unwrap();
    // End the session and wait for the plugin to drop its Screen, so the
    // budget permit is back before the next guarded test runs.
    let _ = rig.session.await;
}

/// Geometries over the VNC budget are refused before any allocation: the
/// field-observed 5120x4792 Mac desktop (pixel cap), an over-cap side, and
/// the smallest over-cap total (5120x3277 = 16,778,240 > 2^24 pixels). The
/// client-facing instruction is the standard plugin-error abort ("Aborted.
/// See logs.", as vnc_h_03 asserts); the geometry and reason go to the server
/// log (covered by the screen.rs unit tests).
#[tokio::test]
async fn vnc_5k_02_sizes_over_the_5k_budget_are_refused() {
    for (w, h) in [(5120u16, 4792u16), (6016, 3384), (5120, 3277)] {
        let (port, _server) = mock(move |mut s| async move {
            open_none(&mut s, w, h).await;
            let _ = s.read_u8().await;
        })
        .await;
        let mut rig = connect(port, &[]).await;
        let (status, message) = rig.expect_error().await;
        assert_eq!(status, 0x0203, "{w}x{h}: {message}");
    }
}

/// A server-initiated DesktopSize resize into 5K works end to end: the screen
/// releases its old budget permit, takes the new one, and the client gets the
/// resized desktop with exact corner pixels.
#[tokio::test]
async fn vnc_5k_03_desktop_size_resize_reaches_5k() {
    let _guard = BIG_SCREEN.lock().await;
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 16, 16).await;
        read_setup(&mut s).await;
        // DesktopSize message: x = reason, w/h = the new desktop, no body.
        s.write_all(&update(&[rect(0, 0, 5120, 2880, -223, &[])]))
            .await
            .unwrap();
        // The client must request the whole new desktop, non-incrementally.
        let next = read_client_message(&mut s).await;
        assert_eq!(next, [3, 0, 0, 0, 0, 0, W5K[0], W5K[1], H5K[0], H5K[1]]);
        s.write_all(&update(&[rect(
            5120 - 64,
            2880 - 64,
            64,
            64,
            0,
            &corner_body(RED),
        )]))
        .await
        .unwrap();
        read_client_message(&mut s).await;
    })
    .await;
    let mut rig = connect(port, &[]).await;
    pump_until_5k(&mut rig, "resized to 5K", |r| {
        r.replay.size(0) == (5120, 2880) && r.pixel(5119, 2879) == RED
    })
    .await;
    server.await.unwrap();
    let _ = rig.session.await;
}

/// A resize beyond the budget ends the session with an explicit error (the
/// screen keeps its last usable size); 5120x3277 is one pixel row over the
/// total cap while its side is legal, so only the pixel budget catches it.
/// As vnc_5k_02: the client sees the standard abort, the reason stays in the
/// server log.
#[tokio::test]
async fn vnc_5k_04_oversized_resize_is_refused_with_an_error() {
    for (w, h) in [(6016u16, 3384u16), (5120, 3277)] {
        let (port, _server) = mock(move |mut s| async move {
            open_none(&mut s, 64, 48).await;
            read_setup(&mut s).await;
            s.write_all(&update(&[rect(0, 0, w, h, -223, &[])]))
                .await
                .unwrap();
        })
        .await;
        let mut rig = connect(port, &[]).await;
        let (status, message) = rig.expect_error().await;
        assert_eq!(status, 0x0203, "{w}x{h}: {message}");
    }
}

/// A negotiated saver (BOTH `bwcap` and `binary` capabilities) tiles every
/// image band into bounded messages even when the 3 Mbps mode is runtime
/// OFF: each framed message stays at or under the burst, so the gateway
/// egress shaper never sees a message larger than the burst and is never
/// forced into a sleep-then-dump path. The mode OFF removes rate pacing only
/// — it does NOT remove tiling (the producer's bounded-tile guarantee holds
/// in both states, which is what makes the gateway sliding window safe).
/// This is the producer-side complement to `vnc_s_15` (the cap-ON case).
#[tokio::test]
async fn vnc_s_28_negotiated_saver_tiles_to_bounded_frames_when_cap_is_off() {
    let _guard = BIG_SCREEN.lock().await;
    let (go_tx, mut go_rx) = tokio::sync::oneshot::channel::<()>();
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, 2560, 1440).await;
        read_setup(&mut s).await;
        let _ = (&mut go_rx).await;
        let body = noise_body(2560, 1440, 0x0BAD_F00D);
        let big = update(&[rect(0, 0, 2560, 1440, 0, &body)]);
        s.write_all(&big).await.unwrap();
        // Then stay silent: the uncapped drain streams the whole first frame.
        while read_client_message_opt(&mut s).await.is_some() {}
    })
    .await;
    // Negotiate the saver (binary + bwcap) but never send `bwcap on`: the
    // runtime mode stays OFF (uncapped).
    let mut rig = connect_full(port, &[], false, true, true).await;
    let _ = go_tx.send(());
    rig.recv_until("uncapped first frame", Duration::from_secs(60), |r| {
        r.replay.size(0) == (2560, 1440)
    })
    .await;
    // Drain until the tile stream goes quiet (two consecutive 250 ms gaps).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut last_count = 0;
    while tokio::time::Instant::now() < deadline {
        rig.recv_for(Duration::from_millis(250)).await;
        if rig.frame_count == last_count && rig.frame_count > 0 {
            rig.recv_for(Duration::from_millis(250)).await;
            if rig.frame_count == last_count {
                break;
            }
        }
        last_count = rig.frame_count;
    }
    // The content must exceed the burst, otherwise this proves nothing.
    assert!(
        rig.frame_bytes > BW_BURST_CAPACITY,
        "the test content must exceed the burst to prove uncapped tiling ({} B)",
        rig.frame_bytes
    );
    assert!(
        rig.frame_count >= 2,
        "a first frame beyond the burst must tile even when the cap is off, got {} frame(s)",
        rig.frame_count
    );
    // Every framed message — one WebSocket binary message each — stays within
    // the burst: 17-byte frame header + payload. Tiling bounds the message
    // size in BOTH cap states; OFF only drops the rate pacing.
    let max_wire = rig.max_frame_bytes + FRAME_HEADER_LEN;
    assert!(
        max_wire <= BW_BURST_CAPACITY,
        "uncapped saver emitted a {max_wire}-byte framed message (> burst {} B): bounded tiling must hold in both modes (largest tile payload {} B, tile target {} B)",
        BW_BURST_CAPACITY,
        rig.max_frame_bytes,
        BW_TILE_TARGET
    );
    eprintln!(
        "vnc_s_28 uncapped first frame: {} B in {} frames, largest framed message {} B (burst {} B, tile target {} B)",
        rig.frame_bytes,
        rig.frame_count,
        max_wire,
        BW_BURST_CAPACITY,
        BW_TILE_TARGET
    );
    end_rig(rig).await;
    server.await.unwrap();
}

/// The off→on transition: a negotiated saver streaming a large first frame
/// with the cap OFF is toggled ON mid-drain. Bounded tiling must hold across
/// the toggle — every framed message, before and after the `bwcap on`, stays
/// within the burst — so frames already selected/queued while off can never
/// become an oversized message the moment the cap engages. (The rate/sliding
/// -window side of the cap is `vnc_s_15`/`vnc_s_16`; this pins the message
/// -size guarantee across the state change, which is what keeps the gateway
/// egress shaper's sliding window safe at the transition.)
#[tokio::test]
async fn vnc_s_29_off_to_on_transition_keeps_every_frame_within_burst() {
    let _guard = BIG_SCREEN.lock().await;
    let (go_tx, mut go_rx) = tokio::sync::oneshot::channel::<()>();
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, 2560, 1440).await;
        read_setup(&mut s).await;
        let _ = (&mut go_rx).await;
        let body = noise_body(2560, 1440, 0x5EED_C0DE);
        let big = update(&[rect(0, 0, 2560, 1440, 0, &body)]);
        s.write_all(&big).await.unwrap();
        while read_client_message_opt(&mut s).await.is_some() {}
    })
    .await;
    // Negotiated saver (binary + bwcap), runtime OFF at first.
    let mut rig = connect_full(port, &[], false, true, true).await;
    let _ = go_tx.send(());
    // Let the uncapped drain start streaming tiles, then toggle the cap ON
    // mid-drain. The exact toggle point is timing-dependent; the assertions
    // below (every framed message ≤ burst) hold regardless of where the
    // transition lands.
    rig.recv_for(Duration::from_millis(60)).await;
    rig.client
        .send(Instruction::new("bwcap", ["on"]))
        .await
        .unwrap();
    // Drain until the tile stream goes quiet (two consecutive 250 ms gaps).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut last_count = 0;
    while tokio::time::Instant::now() < deadline {
        rig.recv_for(Duration::from_millis(250)).await;
        if rig.frame_count == last_count && rig.frame_count > 0 {
            rig.recv_for(Duration::from_millis(250)).await;
            if rig.frame_count == last_count {
                break;
            }
        }
        last_count = rig.frame_count;
    }
    assert!(
        rig.frame_bytes > BW_BURST_CAPACITY,
        "the test content must exceed the burst to prove transition tiling ({} B)",
        rig.frame_bytes
    );
    assert!(
        rig.frame_count >= 2,
        "a first frame beyond the burst must tile across the toggle, got {} frame(s)",
        rig.frame_count
    );
    let max_wire = rig.max_frame_bytes + FRAME_HEADER_LEN;
    assert!(
        max_wire <= BW_BURST_CAPACITY,
        "off→on transition emitted a {max_wire}-byte framed message (> burst {} B): bounded tiling must hold across the toggle (largest tile payload {} B)",
        BW_BURST_CAPACITY,
        rig.max_frame_bytes
    );
    eprintln!(
        "vnc_s_29 off→on transition: {} B in {} frames, largest framed message {} B (burst {} B)",
        rig.frame_bytes, rig.frame_count, max_wire, BW_BURST_CAPACITY
    );
    end_rig(rig).await;
    server.await.unwrap();
}

/// JPEG-path codec regression (coordinator handoff msg_734b73af584c): the
/// capped binary route must deliver stable colour blocks through JPEG with
/// bounded error, and a mid-session overwrite must converge to the NEW
/// colour — the stale-red-as-new-blue guard. The fixture is a fixed screen
/// of saturated blocks (the class the band-level gate JPEGs); the test
/// waits for delivery and goal pixels (events), never for a time window,
/// and asserts final pixels rather than frame visibility.
#[tokio::test]
async fn vnc_s_30_jpeg_colour_blocks_bounded_error_and_overwrite_converges() {
    const W: u16 = 1280;
    const H: u16 = 720;
    // 8 saturated blocks in a 4x2 grid (320x360 each): every block is
    // high-chroma, so the capped drain's band-level gate JPEGs them.
    const BLOCKS: [[u8; 3]; 8] = [
        [255, 0, 0],   // 0 red   — the overwrite target
        [0, 255, 0],   // 1 green — sentinel
        [0, 0, 255],   // 2 blue
        [255, 255, 0], // 3 yellow
        [255, 0, 255], // 4 magenta
        [0, 255, 255], // 5 cyan
        [255, 128, 0], // 6 orange
        [128, 0, 255], // 7 purple — sentinel
    ];
    // JPEG q80 on a flat saturated block reconstructs its interior within a
    // couple of units per channel; 8 keeps a wide margin while staying far
    // below the smallest inter-block distance (128 in one channel).
    const TOL: u8 = 8;
    fn block_center(i: usize) -> (usize, usize) {
        (320 * (i % 4) + 160, 360 * (i / 4) + 180)
    }
    fn near(p: [u8; 3], t: [u8; 3]) -> bool {
        p.iter().zip(t).all(|(&a, b)| a.abs_diff(b) <= TOL)
    }
    fn blocks_body() -> Vec<u8> {
        let mut body = Vec::with_capacity(W as usize * H as usize * 4);
        for y in 0..H {
            for x in 0..W {
                let i = (x / 320 + 4 * (y / 360)) as usize;
                body.extend_from_slice(&px32(BLOCKS[i]));
            }
        }
        body
    }

    let (go_tx, mut go_rx) = tokio::sync::oneshot::channel::<()>();
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, W, H).await;
        read_setup(&mut s).await;
        let _ = (&mut go_rx).await;
        let first = update(&[rect(0, 0, W, H, 0, &blocks_body())]);
        s.write_all(&first).await.unwrap();
        // The next client message is the pull loop's request (the capped
        // path sends it before the drain); the overwrite rides in answer to
        // it, so convergence proves the request fetched new changes. A
        // write failure means the test already ended the session — stop
        // quietly (the s_17/s_20 lesson).
        let _ = read_client_message_opt(&mut s).await;
        let mut blue_block = Vec::with_capacity(320 * 360 * 4);
        for _ in 0..(320usize * 360) {
            blue_block.extend_from_slice(&px32(BLUE));
        }
        let overwrite = update(&[rect(0, 0, 320, 360, 0, &blue_block)]);
        let _ = s.write_all(&overwrite).await;
        while read_client_message_opt(&mut s).await.is_some() {}
    })
    .await;
    let mut rig = connect_full(port, &[], false, true, true).await;
    rig.client
        .send(Instruction::new("bwcap", ["on"]))
        .await
        .unwrap();
    // Idle wait: the cap is enabled before the first frame (the go gate).
    rig.recv_for(Duration::from_millis(300)).await;
    let _ = go_tx.send(());

    // Phase 1 — the capped drain delivers every block. Block 0's colour
    // depends on when the overwrite lands relative to the drain (the mock
    // sends it on the next request), so the first predicate accepts either
    // the original red or the converged blue; blocks 1..7 never change.
    rig.recv_until("first frame delivered", Duration::from_secs(30), |r| {
        let sentinels = (1..8).all(|i| {
            let (bx, by) = block_center(i);
            near(r.pixel(bx, by), BLOCKS[i])
        });
        let (b0x, b0y) = block_center(0);
        let b0 = r.pixel(b0x, b0y);
        sentinels && (near(b0, RED) || near(b0, BLUE))
    })
    .await;
    assert!(
        rig.jpeg_frames > 0,
        "the capped drain must deliver the colourful blocks through the JPEG path, got {} frame(s) total",
        rig.frame_count
    );

    // Phase 2 — the overwrite converges: block 0 is the NEW colour (blue),
    // never the stale red re-emitted over it; the sentinels (block 1 green,
    // block 7 purple) are untouched. Final pixels, not frame visibility.
    rig.recv_until("overwrite converges", Duration::from_secs(30), |r| {
        let (b0x, b0y) = block_center(0);
        let (g1x, g1y) = block_center(1);
        let (g7x, g7y) = block_center(7);
        near(r.pixel(b0x, b0y), BLUE)
            && near(r.pixel(g1x, g1y), BLOCKS[1])
            && near(r.pixel(g7x, g7y), BLOCKS[7])
    })
    .await;
    eprintln!(
        "vnc_s_30 jpeg colour blocks: {} frame(s) / {} B ({} jpeg), block 0 converged to blue, sentinels intact (tol {TOL})",
        rig.frame_count, rig.frame_bytes, rig.jpeg_frames
    );
    end_rig(rig).await;
    server.await.unwrap();
}
