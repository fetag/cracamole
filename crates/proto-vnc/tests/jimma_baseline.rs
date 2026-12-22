//! JIMMA-class fixed-screen replay fixture — the measurement harness for the
//! VNC image pipeline's codec choice under the negotiated-saver tiling.
//!
//! # What this measures
//!
//! A fixed, deterministic desktop (wallpaper bands, a terminal-style text
//! region, a scrolling document) is replayed through the real session stack
//! (VncPlugin ↔ mock RFB server ↔ guac-session ↔ binary frames) at two
//! geometries — 5120×2880 (5K-class) and 2560×1440 — under three capability
//! configurations:
//!
//! * **A — legacy proxy** (`vscale` + `binary`, no `bwcap`): the output path
//!   of the previous 1440p-candidate snapshot. A session without the `bwcap`
//!   capability keeps the original `flush_shaped` → `flush_display` →
//!   `flush_binary` route (band-level codec decision), documented in
//!   proto-vnc's session.rs as "byte-for-byte the old behavior".
//! * **B — current, runtime OFF** (`vscale` + `binary` + `bwcap` negotiated,
//!   no `bwcap on`): the negotiated-saver drain runs uncapped
//!   (`flush_binary_limited(usize::MAX)`).
//! * **C — current, runtime ON** (`bwcap on`): the same drain capped at the
//!   3 Mbps token bucket.
//!
//! The hypothesis under test: the saver drain tiles every band at
//! `min(budget, BW_TILE_TARGET = 32 KiB)` of worst-case raw bytes, so a tile
//! never exceeds 8192 pixels — below `JPEG_MIN_PIXELS` (16384) — and
//! `prefers_jpeg` can never fire: **every tile is PNG even when the 3 Mbps
//! mode is off**, while configuration A encodes the same colourful wallpaper
//! as JPEG. This fixture records, per configuration and phase: PNG/JPEG frame
//! counts and bytes, the largest single wire frame, first-frame and
//! last-frame latency against the server's update-send window, the sustained
//! byte rate under the cap, and the end-to-end pixel sanity of the replayed
//! content.
//!
//! # Stage segmentation (methodology)
//!
//! * **RFB**: the mock server times each update's `write_all` (socket
//!   backpressure included) — the server-side observable of the RFB stage.
//! * **decode + scale + encode + queue + first send**: the first-frame
//!   latency (phase send start → first frame of that phase observed by the
//!   client) is the combined client-side figure; the splits come from:
//! * **scale**: native runs (no `vscale`) vs capped runs — the delta of the
//!   first-frame latency isolates the resample cost (approximate: the output
//!   size also differs).
//! * **encode**: the direct-`Display` microbenchmark at the bottom of this
//!   file measures `flush_binary` vs `flush_binary_limited` on identical
//!   content with no session in the way — the clean encode-stage isolate.
//! * **queue**: under the cap (C) the batch arrival pattern (frames per
//!   measurement window) plus first-frame vs steady-state latency shows the
//!   quota queueing; deferred-tile merging is exercised by the scroll phase.
//!
//! Client-side decode-to-framebuffer time is not separately observable
//! without instrumenting product code (out of scope until review); it is
//! folded into the first-frame latency and stated as such.
//!
//! # Content
//!
//! * **wallpaper**: full-width bands, smooth gradient + block noise —
//!   colourful (clears `prefers_jpeg`'s chroma gate) and high-entropy (the
//!   class where JPEG's win over PNG is largest). Phase 1.
//! * **text**: a terminal-style region — black ground with white glyph-like
//!   blocks, chroma 0. Stays PNG in every configuration (the control that
//!   proves the fixture distinguishes text from wallpaper). Phase 2.
//! * **scroll**: a document window re-sent eight times, shifted 200 rows per
//!   step — consecutive updates that merge into the framebuffer while a
//!   capped drain streams (the s_24 class). Phase 3.
//! * **static**: identical 1×1 ticks — the scale pipeline's exact-pixel
//!   dedup (`scale.rs` `project`) must silence image traffic (the first
//!   tick paints one 1×1 frame; repeats dedup — the vnc_s_16 semantics).
//!   The native isolate (no `vscale`, hence no pipeline) has NO content
//!   dedup — the legacy path re-encodes every identical update by design —
//!   so its run skips the tick phase (the server stays silent after the
//!   phases instead of flooding 1×1 frames).
//!
//! Updates are request-paced (the server sends the next update when the
//! client asks; each phase's first update goes out immediately), which is
//! both protocol-realistic and avoids the bulk-write loopback trickle that
//! distorts timings (the vnc_s_16 harness note).
//!
//! # Running
//!
//! Fast deterministic regressions run with the plain suite:
//!
//! ```text
//! cargo test -p proto-vnc --test jimma_baseline --release
//! ```
//!
//! The heavy measurement runs (5K/1440p sessions, encode microbench) are
//! opt-in — they encode megabytes per phase and take ~70 s in total:
//!
//! ```text
//! CRACAMOLE_JIMMA_FIXTURE=1 cargo test -p proto-vnc --test jimma_baseline --release -- --nocapture --test-threads=1
//! ```
//!
//! Release is strongly recommended. The fixture is measurement-only: it
//! changes no product code. Its assertions pin the POST-FIX codec
//! behaviour: the band-level codec decision (the coordinator ruling of
//! 2026-12-22, "decide the codec once per dirty band, subtiles follow")
//! flipped the pre-fix MEASUREMENT PINs that asserted PNG-only starvation;
//! each test notes the flip. Invariants asserted in every applicable
//! configuration: pixel-exact text (identity scale), bounded wallpaper
//! error, delivery, cap adherence, quiescence, static zero-resend, and
//! per-message boundedness + sliding window across the off→on toggle.
//!
//! Configuration A is a PROXY for the previous 1440p-candidate output path
//! on the CURRENT repo code (the `bwcap`-less, unshaped route that
//! session.rs documents as "byte-for-byte the old behavior"). It is not a
//! run of the old image, of Apache Guacamole, or of a real machine — its
//! numbers must never be quoted as real-machine measurements.
//!
//! "JIMMA-class" content is a synthetic reproduction of that content class
//! (text + wallpaper + scrolling at 5K/1440p); no real-machine capture or
//! credentials are involved.

use guac_display::{Display, FlushItem, Rect};
use guac_protocol::{Instruction, Mime, FRAME_HEADER_LEN};
use guac_session::*;
use guac_testkit::{DisplayReplay, SimClient};
use proto_vnc::bandwidth::{BW_BURST_CAPACITY, BW_RATE_BPS, BW_TILE_TARGET};
use proto_vnc::VncPlugin;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// Serialise the heavy (5K) runs inside this file, like vnc_cases.rs's
/// BIG_SCREEN: the encode stages are CPU- and memory-heavy and two concurrent
/// 5K sessions would contend for the same budgets.
static BIG_SCREEN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const RATE_SLACK: usize = 8192;

// ---------------------------------------------------------------------------------------------
// Content generators (deterministic; pre-built once per scenario and reused)
// ---------------------------------------------------------------------------------------------

/// A 32 bpp pixel in the memory order the client requests (B, G, R, X).
fn px32(c: [u8; 3]) -> [u8; 4] {
    [c[2], c[1], c[0], 0]
}

/// One LCG step (same constants as vnc_cases.rs's noise_body).
fn lcg(seed: &mut u32) -> u32 {
    *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    *seed
}

/// Wallpaper band: a smooth diagonal gradient plus block noise — colourful
/// and high-entropy, the photo/wallpaper content class.
fn wallpaper_band(w: u32, rows: u32, y0: u32, seed: u32) -> Vec<u8> {
    let mut body = Vec::with_capacity(w as usize * rows as usize * 4);
    for y in 0..rows {
        for x in 0..w {
            // 16px noise blocks over the gradient: photographic entropy
            // without per-pixel noise's worst-case PNG incompressibility.
            let block = (x / 16 + (y0 + y) / 16 + seed) & 3;
            let n = [40u32, 90, 150, 210][block as usize];
            let r = ((x * 3 + (y0 + y) * 5 + seed) % 128 + n) as u8;
            let g = ((x * 7 + (y0 + y) * 11) % 160) as u8;
            let b = ((x * 13 + (y0 + y) * 17 + seed) % 224 + n / 2) as u8;
            body.extend_from_slice(&px32([r, g, b]));
        }
    }
    body
}

/// Terminal-style text region: black ground, white glyph-like blocks on a
/// 24px line grid — monochrome (chroma 0), the class that must stay PNG.
fn text_region(w: u32, h: u32, seed: u32) -> Vec<u8> {
    let mut body = vec![0u8; w as usize * h as usize * 4];
    let mut s = seed;
    let line_h = 24u32;
    let glyph_w = 10u32;
    let gap = 6u32;
    for row in 0..h / line_h {
        let mut x = 8;
        while x + glyph_w < w {
            let v = lcg(&mut s);
            if !v.is_multiple_of(7) {
                // Glyph-like bright block (some cells are "spaces").
                for dy in 4..line_h - 4 {
                    let y = row * line_h + dy;
                    if y >= h {
                        break;
                    }
                    for dx in 0..glyph_w {
                        let o = ((y * w + x + dx) * 4) as usize;
                        body[o] = 235;
                        body[o + 1] = 235;
                        body[o + 2] = 235;
                    }
                }
            }
            x += glyph_w + gap;
        }
    }
    body
}

/// Document for the scroll phase: ruled lines with seeded marker blocks —
/// a scrolling document, re-sent as shifted windows.
fn document(w: u32, h: u32, seed: u32) -> Vec<u8> {
    let mut body = Vec::with_capacity(w as usize * h as usize * 4);
    let mut s = seed;
    for y in 0..h {
        let ruled = y % 28 < 2;
        let marker_line = (y / 28) % 3 == 0;
        for x in 0..w {
            let c = if ruled {
                [90, 120, 200]
            } else if marker_line && x < 200 + (y % 5) * 40 {
                let n = (lcg(&mut s) % 96) as u8;
                [40 + n, 60 + n, 220 - n]
            } else {
                [245, 245, 245]
            };
            body.extend_from_slice(&px32(c));
        }
    }
    body
}

// ---------------------------------------------------------------------------------------------
// RFB wire helpers (same shapes as vnc_cases.rs)
// ---------------------------------------------------------------------------------------------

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

async fn read_setup(s: &mut TcpStream) {
    for _ in 0..3 {
        read_client_message_opt(s)
            .await
            .expect("client gone during setup");
    }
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

// ---------------------------------------------------------------------------------------------
// The scenario: a fixed scripted desktop, request-paced, with server-side
// write timing. Phases are told apart by the frame rectangles they produce:
// every phase owns a distinct source x (wallpaper 0, text w/2, scroll w/8)
// and a distinct y band.
// ---------------------------------------------------------------------------------------------

/// One update of the scripted desktop: the source rectangle and its RAW body.
struct Update {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    body: Vec<u8>,
}

struct Phase {
    name: &'static str,
    /// Frame classification: source x and the y band this phase paints.
    x: u32,
    y0: u32,
    y1: u32,
    updates: Vec<Update>,
}

struct Scenario {
    phases: Arc<Vec<Phase>>,
    /// Server-side write durations per update, in send order (ms).
    write_ms: Arc<Mutex<Vec<f64>>>,
    /// Per-phase send windows (start_ms, end_ms) on the SHARED clock,
    /// parallel to `phases`: when the phase's first/last update was sent.
    phase_windows: Arc<Mutex<Vec<(f64, f64)>>>,
    /// Whether the static-tick phase runs. Only the scaled configurations
    /// (a scale pipeline exists, with its exact-pixel dedup) exercise it;
    /// the native isolate skips it (see `Scenario::run`).
    ticks: bool,
}

impl Scenario {
    fn new(w: u32, h: u32, ticks: bool) -> Scenario {
        let mut phases = vec![];
        // Phase 1: wallpaper — full-width 180-row bands, top to bottom.
        let mut wp = vec![];
        let mut y = 0u32;
        let mut band = 0u32;
        while y < h {
            let rows = 180u32.min(h - y);
            wp.push(Update {
                x: 0,
                y,
                w,
                h: rows,
                body: wallpaper_band(w, rows, y, 0x5EED),
            });
            y += rows;
            band += 1;
        }
        let _ = band;
        phases.push(Phase {
            name: "wallpaper",
            x: 0,
            y0: 0,
            y1: h,
            updates: wp,
        });
        // Phase 2: text region (centre-right), two updates (full, then half).
        let (tx, ty) = (w / 2, h / 4);
        let (tw, th) = (1024.min(w / 2), 768.min(h / 2));
        phases.push(Phase {
            name: "text",
            x: tx,
            y0: ty,
            y1: ty + th,
            updates: vec![
                Update {
                    x: tx,
                    y: ty,
                    w: tw,
                    h: th,
                    body: text_region(tw, th, 0x7E71),
                },
                Update {
                    x: tx,
                    y: ty,
                    w: tw,
                    h: th / 2,
                    body: text_region(tw, th / 2, 0x7E72),
                },
            ],
        });
        // Phase 3: scroll — eight shifted windows of a document region.
        let (dx, dy) = (w / 8, h / 4);
        let (dw, dh) = (1024.min(w / 2), 1600.min(h - dy));
        let scroll_step = 200u32;
        let doc = document(dw, dh + scroll_step * 8, 0x5C40);
        let mut sc = vec![];
        for step in 0..8u32 {
            let offset = (step * scroll_step) as usize;
            let start = offset * dw as usize * 4;
            let end = start + dh as usize * dw as usize * 4;
            sc.push(Update {
                x: dx,
                y: dy,
                w: dw,
                h: dh,
                body: doc[start..end].to_vec(),
            });
        }
        phases.push(Phase {
            name: "scroll",
            x: dx,
            y0: dy,
            y1: dy + dh,
            updates: sc,
        });
        Scenario {
            phases: Arc::new(phases),
            write_ms: Arc::new(Mutex::new(vec![])),
            phase_windows: Arc::new(Mutex::new(vec![])),
            ticks,
        }
    }

    /// The mock server script: handshake, then each phase's updates paced by
    /// the client's requests (each phase's first update goes out immediately);
    /// write durations and per-phase send windows recorded on the SHARED
    /// clock (the rig timestamps frame arrivals on the same `t0`); then
    /// static identical ticks. Writes are peer-tolerant: when the rig ends
    /// and the client side closes, a failed write ends the script instead of
    /// panicking (the vnc_s_17 pattern).
    async fn run(self, mut s: TcpStream, w: u16, h: u16, t0: Arc<Instant>) {
        open_none(&mut s, w, h).await;
        read_setup(&mut s).await;
        let write_ms = self.write_ms.clone();
        let phase_windows = self.phase_windows.clone();
        for phase in self.phases.iter() {
            let start_ms = t0.elapsed().as_secs_f64() * 1000.0;
            for (i, upd) in phase.updates.iter().enumerate() {
                // The first update of a phase goes out immediately (the
                // client's initial request was consumed by read_setup);
                // the rest wait for the next client message (request).
                if i > 0 && read_client_message_opt(&mut s).await.is_none() {
                    return;
                }
                let msg = update(&[rect(
                    upd.x as u16,
                    upd.y as u16,
                    upd.w as u16,
                    upd.h as u16,
                    0,
                    &upd.body,
                )]);
                let started = Instant::now();
                if s.write_all(&msg).await.is_err() {
                    return; // peer gone: the rig is ending
                }
                write_ms
                    .lock()
                    .unwrap()
                    .push(started.elapsed().as_secs_f64() * 1000.0);
            }
            let end_ms = t0.elapsed().as_secs_f64() * 1000.0;
            phase_windows.lock().unwrap().push((start_ms, end_ms));
        }
        if !self.ticks {
            // Native isolate: no scale pipeline means no content dedup, so a
            // tick phase would only flood identical 1×1 frames (the legacy
            // path re-encodes every update by design — the old behavior).
            // Stay silent instead: the pull loop parks, the drain quiets and
            // the run ends cleanly (the vnc_s_15 "then stay silent" pattern).
            while read_client_message_opt(&mut s).await.is_some() {}
            return;
        }
        // Static phase: identical 1×1 ticks — the scale pipeline's
        // exact-pixel dedup must silence the repeats (the first tick paints
        // one frame; the vnc_s_16 static-desktop semantics).
        let tick = update(&[rect(0, 0, 1, 1, 0, &px32([128, 128, 128]))]);
        while read_client_message_opt(&mut s).await.is_some() {
            if s.write_all(&tick).await.is_err() {
                return; // peer gone: the rig is ending
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The measurement rig
// ---------------------------------------------------------------------------------------------

/// One observed binary frame with its arrival time and classification inputs.
#[derive(Clone)]
struct FrameMark {
    at_ms: f64,
    x: i32,
    y: i32,
    jpeg: bool,
    payload: usize,
    wire: usize,
}

/// One phase's frame-classification window in OUTPUT coordinates: the
/// scale pipeline flushes the output display, so binary-frame x/y are
/// output-layer coordinates (source geometry ÷ the resample factor).
struct PhaseClass {
    name: &'static str,
    x: u32,
    y0: u32,
    y1: u32,
}

struct PhaseStats {
    name: &'static str,
    frames: usize,
    png: usize,
    jpeg: usize,
    payload: usize,
    wire: usize,
    max_wire: usize,
    first_ms: Option<f64>,
    last_ms: Option<f64>,
}

struct Report {
    frames: Vec<FrameMark>,
    syncs: usize,
    write_sum_ms: f64,
    write_max_ms: f64,
    replay_size: (usize, usize),
    corner_probe: Option<[u8; 3]>,
    /// Near-white pixel counts of the replayed text / scroll regions — the
    /// content-delivery proof (see [`bright_count`]).
    text_bright: usize,
    scroll_bright: usize,
    /// First sync arrival (ms, shared clock): the first committed batch
    /// boundary ("first sync").
    first_sync_ms: Option<f64>,
    /// Last frame arrival (ms, shared clock): full-update completion.
    last_frame_ms: Option<f64>,
    /// Pixel-exact text-region mismatch count — identity-scale configs only
    /// (`None` when the output was resampled: area-averaging is lossy by
    /// design there, and the delivery probe covers those runs).
    text_mismatch: Option<usize>,
    /// Mean absolute error (per channel) of the pure-wallpaper sample rows
    /// vs the fixture content — identity-scale configs only. JPEG's lossy
    /// image error must stay bounded; PNG runs measure ~0.
    wallpaper_mae: Option<f64>,
}

impl Report {
    /// 1×1 static-tick frames (tiny payloads at the wallpaper origin): the
    /// dedup must let the first tick through and silence the identical
    /// re-sends — at most one such frame per run (the vnc_s_16 static
    /// semantics). A larger count is a dedup regression.
    fn tick_frames(&self) -> usize {
        self.frames
            .iter()
            .filter(|m| m.x == 0 && m.y == 0 && m.payload < 256)
            .count()
    }
}

struct Rig {
    client: SimClient,
    session: JoinHandle<Result<(), SessionError>>,
    replay: DisplayReplay,
    marks: Vec<FrameMark>,
    sync_count: usize,
    /// Sync arrival times (ms on the shared clock) — the first entry is the
    /// first committed batch boundary ("first sync").
    syncs_ms: Vec<f64>,
    /// The shared scenario clock (the mock server timestamps its send
    /// windows on the same `Instant`).
    t0: Arc<Instant>,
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

async fn connect_full(port: u16, vscale: bool, bwcap_negotiated: bool, t0: Arc<Instant>) -> Rig {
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
    let port_str = port.to_string();
    let values = vec![
        ("hostname", "127.0.0.1"),
        ("port", port_str.as_str()),
        ("timeout", "30"),
    ];
    let mut client = SimClient::new(c);
    client.vscale = vscale;
    client.binary = true; // every configuration rides the binary channel
    client.bwcap = bwcap_negotiated;
    client.timeout = Duration::from_secs(120);
    client.handshake("vnc", &values, 800, 480).await;
    Rig {
        client,
        session,
        replay: DisplayReplay::new(),
        marks: vec![],
        sync_count: 0,
        syncs_ms: vec![],
        t0,
    }
}

impl Rig {
    fn elapsed_ms(&self) -> f64 {
        self.t0.elapsed().as_secs_f64() * 1000.0
    }

    /// Read units for `duration`, recording every frame (arrival time,
    /// position, mime, bytes) and every sync, auto-acking and replaying.
    async fn recv_marked_for(&mut self, duration: Duration) {
        let deadline = tokio::time::Instant::now() + duration;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let slice = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(20));
            if let Some(i) = self.client.recv_within(slice).await {
                let at = self.elapsed_ms();
                if i.opcode == "sync" {
                    self.sync_count += 1;
                    self.syncs_ms.push(at);
                    self.client
                        .send(Instruction::new("sync", [i.args[0].clone()]))
                        .await
                        .unwrap();
                }
                self.replay.apply(&i);
                self.record_frames(at);
            }
        }
        self.record_frames(self.elapsed_ms());
    }

    fn record_frames(&mut self, at: f64) {
        for f in self.client.drain_frames() {
            self.replay.apply_frame(&f);
            self.marks.push(FrameMark {
                at_ms: at,
                x: f.x,
                y: f.y,
                jpeg: f.mime == Mime::Jpeg,
                payload: f.data.len(),
                wire: f.payload_len(),
            });
        }
    }

    /// Read until no new frames arrive for `quiet` ms, bounded by `cap` —
    /// the drain is done when the frame output goes quiet. Syncs are NOT
    /// part of the quiescence test: the static-tick phase keeps the pull
    /// loop turning while the dedup silences image traffic (the vnc_s_16
    /// static-desktop semantics).
    async fn recv_until_quiet(&mut self, quiet: Duration, cap: Duration) {
        let start = tokio::time::Instant::now();
        let mut last_activity = start;
        let mut last_count = self.marks.len();
        while start.elapsed() < cap {
            self.recv_marked_for(Duration::from_millis(100)).await;
            let count = self.marks.len();
            if count != last_count {
                last_count = count;
                last_activity = tokio::time::Instant::now();
            } else if last_activity.elapsed() >= quiet {
                return;
            }
        }
    }

    /// Classify frames by their OUTPUT-layer rect and measure latency
    /// against the phase's server-side send window. The wallpaper filter
    /// also excludes the 1×1 static-tick frames (they paint at the
    /// wallpaper's origin); text/scroll phases own distinct output x.
    fn phase_stats(&self, class: &PhaseClass, window: (f64, f64)) -> PhaseStats {
        let frames: Vec<&FrameMark> = self
            .marks
            .iter()
            .filter(|m| {
                m.x as u32 == class.x
                    && (m.y as u32) >= class.y0
                    && (m.y as u32) < class.y1
                    && (class.x != 0 || m.payload >= 256)
            })
            .collect();
        let png = frames.iter().filter(|m| !m.jpeg).count();
        let jpeg = frames.iter().filter(|m| m.jpeg).count();
        let payload: usize = frames.iter().map(|m| m.payload).sum();
        let wire: usize = frames.iter().map(|m| m.wire).sum();
        let max_wire = frames.iter().map(|m| m.wire).max().unwrap_or(0);
        let first_ms = frames.first().map(|m| m.at_ms - window.0);
        let last_ms = frames.last().map(|m| m.at_ms - window.0);
        PhaseStats {
            name: class.name,
            frames: frames.len(),
            png,
            jpeg,
            payload,
            wire,
            max_wire,
            first_ms,
            last_ms,
        }
    }

    async fn end(self) {
        drop(self.client);
        let _ = tokio::time::timeout(Duration::from_secs(10), self.session)
            .await
            .expect("session ended");
    }
}

fn print_phase(s: &PhaseStats, config: &str) {
    eprintln!(
        "[{config}] {:>9}: frames={:>5} png={:>5} jpeg={:>4} payload={:>9}B wire={:>9}B max_frame={:>7}B first={:?} last={:?}",
        s.name,
        s.frames,
        s.png,
        s.jpeg,
        s.payload,
        s.wire,
        s.max_wire,
        s.first_ms.map(|v| format!("{v:.0}ms")),
        s.last_ms.map(|v| format!("{v:.0}ms")),
    );
}

fn rate_ceiling(elapsed: Duration) -> usize {
    BW_BURST_CAPACITY + (BW_RATE_BPS as u128 * elapsed.as_millis() / 1000) as usize + RATE_SLACK
}

/// Count near-white pixels (R/G/B all ≥ 190) of a replayed output rect.
///
/// The fixture's glyph white (235) and document white (245) are channel-
/// symmetric, and the wallpaper's green channel never exceeds 159 — so a
/// nonzero count proves the phase's content reached the client framebuffer
/// even when the drain's merged dirty bands carry it inside full-width
/// tiles (under the cap, text/scroll spans merge with the wallpaper rows
/// into bounding-box bands, so those phases classify as wallpaper in the
/// per-phase table). JPEG's lossy whites stay far above 190 at q80; the
/// monochrome text region is always PNG (exact).
fn bright_count(replay: &DisplayReplay, x0: u32, y0: u32, w: u32, h: u32) -> usize {
    let (ow, oh) = replay.size(0);
    let mut n = 0;
    for y in y0..(y0 + h).min(oh as u32) {
        for x in x0..(x0 + w).min(ow as u32) {
            if let Some(p) = replay.pixel(0, x as usize, y as usize) {
                n += usize::from(p[0] >= 190 && p[1] >= 190 && p[2] >= 190);
            }
        }
    }
    n
}

// ---------------------------------------------------------------------------------------------
// The configuration matrix
// ---------------------------------------------------------------------------------------------

/// Run the fixture for one capability configuration and print the table.
///
/// * `vscale_target`: `Some((w, h))` sends the `vscale auto` control (the
///   capped Web output); `None` stays native (the scale-stage isolate).
/// * `bwcap_negotiated`: whether the client announces `bwcap` (A: false —
///   the legacy proxy; B/C: true — the negotiated saver).
/// * `bwcap_on`: sends the runtime `bwcap on` control (configuration C).
/// * `bounded_window`: `Some(d)` stops reading after `d` regardless of drain
///   state (the C-5K sustained-rate window); `None` waits for quiescence.
async fn measure(
    label: &str,
    geometry: (u32, u32),
    vscale_target: Option<(u32, u32)>,
    bwcap_negotiated: bool,
    bwcap_on: bool,
    bounded_window: Option<Duration>,
    drain_cap: Duration,
) -> Report {
    // The shared clock: the server timestamps its send windows and the rig
    // timestamps frame arrivals against the same `t0`.
    let t0 = Arc::new(Instant::now());
    // The tick phase only exercises the scale pipeline's exact-pixel dedup;
    // the native isolate (no `vscale`, no pipeline) skips it.
    let with_ticks = vscale_target.is_some();
    let scenario = Scenario::new(geometry.0, geometry.1, with_ticks);
    let phases = scenario.phases.clone();
    let write_ms = scenario.write_ms.clone();
    let phase_windows = scenario.phase_windows.clone();
    let (w, h) = (geometry.0 as u16, geometry.1 as u16);
    let rig_t0 = Arc::clone(&t0);
    let (port, server) = mock(move |s| scenario.run(s, w, h, t0)).await;

    // Output geometry: the `vscale auto` target when negotiated, else native.
    let (ow, oh) = vscale_target.unwrap_or(geometry);
    // Per-phase classification windows in OUTPUT coordinates (the scale
    // pipeline flushes the output display, so frame x/y are output coords).
    let sx = |v: u32| (u64::from(v) * u64::from(ow) / u64::from(geometry.0)) as u32;
    let sy = |v: u32| (u64::from(v) * u64::from(oh) / u64::from(geometry.1)) as u32;
    let classes: Vec<PhaseClass> = phases
        .iter()
        .map(|p| match p.name {
            "wallpaper" => PhaseClass {
                name: p.name,
                x: 0,
                y0: 0,
                y1: oh,
            },
            _ => PhaseClass {
                name: p.name,
                x: sx(p.x),
                y0: sy(p.y0),
                y1: sy(p.y1),
            },
        })
        .collect();

    let mut rig = connect_full(port, vscale_target.is_some(), bwcap_negotiated, rig_t0).await;
    if let Some((tw, th)) = vscale_target {
        rig.client
            .send(Instruction::new(
                "vscale",
                ["auto".to_string(), tw.to_string(), th.to_string()],
            ))
            .await
            .unwrap();
    }
    if bwcap_on {
        rig.client
            .send(Instruction::new("bwcap", ["on".to_string()]))
            .await
            .unwrap();
    }

    // Drive the scenario: the server paces updates off the client's requests,
    // so the rig just keeps reading. Phase completion comes from the server's
    // recorded windows; a bounded window stops early (C-5K).
    let total = bounded_window.unwrap_or(Duration::from_secs(300));
    let start = Instant::now();
    loop {
        rig.recv_marked_for(Duration::from_millis(250)).await;
        let phases_done = phase_windows.lock().unwrap().len() >= phases.len();
        if phases_done || start.elapsed() >= total {
            break;
        }
    }
    if bounded_window.is_none() {
        // Let the drain finish: quiet = 2.5s of no frames, capped.
        rig.recv_until_quiet(Duration::from_millis(2500), drain_cap)
            .await;
        if with_ticks {
            // Give the static-tick phase a bounded chance to land: the dedup
            // assertion needs the first tick frame (and its silenced re-sends).
            let tick_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while tokio::time::Instant::now() < tick_deadline {
                rig.recv_marked_for(Duration::from_millis(100)).await;
                if rig
                    .replay
                    .pixel(0, 0, 0)
                    .is_some_and(|p| p[0] == 128 && p[1] == 128 && p[2] == 128)
                {
                    break;
                }
            }
        }
    } else {
        rig.recv_marked_for(Duration::from_millis(250)).await;
    }

    let writes = write_ms.lock().unwrap().clone();
    let windows = phase_windows.lock().unwrap().clone();
    // Content-delivery probes: near-white pixel counts of the replayed text
    // and scroll regions (output coordinates). Under the cap the drain's
    // merged dirty spans make bounding-box bands that carry the
    // text/document pixels inside wallpaper-classified tiles (the per-phase
    // table shows text/scroll = 0 there); the probes prove the content
    // reached the client framebuffer in every configuration.
    let text_phase = phases
        .iter()
        .find(|p| p.name == "text")
        .expect("text phase");
    let scroll_phase = phases
        .iter()
        .find(|p| p.name == "scroll")
        .expect("scroll phase");
    let tu = &text_phase.updates[0];
    let su = &scroll_phase.updates[0];
    let text_bright = bright_count(&rig.replay, sx(tu.x), sy(tu.y), sx(tu.w), sy(tu.h));
    let scroll_bright = bright_count(&rig.replay, sx(su.x), sy(su.y), sx(su.w), sy(su.h));

    // Coordinator criteria, identity-scale configs only (a resampled output
    // is area-averaged — lossy by design there, covered by the delivery
    // probes): pixel-exact text and a bounded wallpaper image error.
    let identity = ow == geometry.0 && oh == geometry.1;
    let text_mismatch = identity.then(|| {
        // Final text region: the upper half comes from the second update
        // (text_region(tw, th/2, …)), the lower half from the first
        // (text_region(tw, th, …)). The x range excludes the sliver the
        // scroll phase overwrites (scroll x-range starts left of the text
        // and covers its first columns where they overlap) — converted to
        // TEXT-RELATIVE columns for the body indexing, absolute columns
        // for the replay lookup.
        let tw = tu.w as usize;
        let th = tu.h as usize;
        let half = th / 2;
        let upper = &text_phase.updates[1].body;
        let x_rel_start = (su.x + su.w).saturating_sub(tu.x).min(tu.w);
        let mut mismatch = 0usize;
        for y in 0..th {
            let body = if y < half { upper } else { &tu.body };
            for x in x_rel_start..tu.w {
                let o = (y * tw + x as usize) * 4;
                // The fixture's text is channel-symmetric grey (0 or 235):
                // comparing one channel against the wire body is
                // order-agnostic. PNG keeps it exact; any JPEG exposure of
                // a text band would show up here.
                let exact = rig
                    .replay
                    .pixel(0, tu.x as usize + x as usize, tu.y as usize + y)
                    .is_some_and(|p| p[0] == body[o]);
                mismatch += usize::from(!exact);
            }
        }
        mismatch
    });
    let wallpaper_mae = identity.then(|| {
        // Pure-wallpaper sample: the rows above both the text and the
        // scroll regions (both start at h/4), full width. Expected content
        // regenerates through the same generator/seed as the scenario's
        // bands (the formula is a function of the absolute row). The
        // static tick repaints (0,0) grey — one pixel, negligible.
        let ty = text_phase.y0 as usize;
        let owz = ow as usize;
        let expected = wallpaper_band(ow, ty as u32, 0, 0x5EED);
        let mut sum = 0u64;
        let mut n = 0u64;
        for y in 0..ty {
            for x in 0..owz {
                let o = (y * owz + x) * 4;
                // Expected body is wire order [B, G, R, X]; the replay is
                // [R, G, B, A] (to_rgba → RGBA fb → PNG).
                let (er, eg, eb) = (
                    expected[o + 2] as u32,
                    expected[o + 1] as u32,
                    expected[o] as u32,
                );
                if let Some(p) = rig.replay.pixel(0, x, y) {
                    sum += (u32::from(p[0]).abs_diff(er)
                        + u32::from(p[1]).abs_diff(eg)
                        + u32::from(p[2]).abs_diff(eb)) as u64;
                    n += 3;
                }
            }
        }
        if n == 0 {
            f64::INFINITY
        } else {
            sum as f64 / n as f64
        }
    });

    let report = Report {
        frames: rig.marks.clone(),
        syncs: rig.sync_count,
        write_sum_ms: writes.iter().sum(),
        write_max_ms: writes.iter().cloned().fold(0f64, f64::max),
        replay_size: rig.replay.size(0),
        corner_probe: rig.replay.pixel(0, 0, 0).map(|p| [p[0], p[1], p[2]]),
        text_bright,
        scroll_bright,
        first_sync_ms: rig.syncs_ms.first().copied(),
        last_frame_ms: rig.marks.last().map(|m| m.at_ms),
        text_mismatch,
        wallpaper_mae,
    };

    // Per-phase tables: each phase's send window comes from the server's
    // recording on the shared clock.
    for (i, class) in classes.iter().enumerate() {
        let window = windows.get(i).copied().unwrap_or((0.0, 0.0));
        let stats = rig.phase_stats(class, window);
        print_phase(&stats, label);
    }
    let total_wire: usize = report.frames.iter().map(|m| m.wire).sum();
    let png_total = report.frames.iter().filter(|m| !m.jpeg).count();
    let jpeg_total = report.frames.iter().filter(|m| m.jpeg).count();
    let fmt_opt_ms = |v: Option<f64>| v.map(|x| format!("{x:.0}ms")).unwrap_or_default();
    let fmt_opt = |v: Option<usize>| v.map(|x| x.to_string()).unwrap_or_else(|| "-".into());
    eprintln!(
        "[{label}] totals: frames={} wire={}B png={} jpeg={} max_frame={}B writes={:.1}ms(max {:.1}) syncs={} first_sync={} last_frame={} text_mismatch={} wallpaper_mae={} replay={}x{} elapsed={:.0}ms",
        report.frames.len(),
        total_wire,
        png_total,
        jpeg_total,
        report.frames.iter().map(|m| m.wire).max().unwrap_or(0),
        report.write_sum_ms,
        report.write_max_ms,
        report.syncs,
        fmt_opt_ms(report.first_sync_ms),
        fmt_opt_ms(report.last_frame_ms),
        fmt_opt(report.text_mismatch),
        report
            .wallpaper_mae
            .map(|v| format!("{v:.2}"))
            .unwrap_or_else(|| "-".into()),
        report.replay_size.0,
        report.replay_size.1,
        rig.elapsed_ms(),
    );

    rig.end().await;
    let _ = server.await;
    report
}

// ---------------------------------------------------------------------------------------------
// Fast deterministic regressions (always run; the heavy measurement runs
// below are opt-in via CRACAMOLE_JIMMA_FIXTURE=1)
// ---------------------------------------------------------------------------------------------

/// The heavy measurement runs (5K/1440p sessions, encode microbench) encode
/// megabytes per phase and take ~70 s in total — opt-in per the ruling's
/// "long fixture opt-in, add fast deterministic regression". The fast
/// toggles below and the guac-display unit tests always run.
fn heavy_opt_in() -> bool {
    std::env::var_os("CRACAMOLE_JIMMA_FIXTURE").is_some()
}

/// The off→on toggle at session level, small and deterministic: a
/// negotiated saver (binary + bwcap, runtime OFF) streams a large colourful
/// frame uncapped and goes quiet; `bwcap on` then engages the cap before a
/// second frame is released, so the phase split is exact (no stray batch
/// selected while off can arrive after the toggle). Pins the codec fix's
/// session-level contract across the toggle:
///
/// * every framed message stays within the burst in BOTH states — the
///   gateway rejects oversized negotiated images regardless of the runtime
///   mode (tunnel.rs `next_step`), so OFF must keep tiling too;
/// * the tiles follow the band-level JPEG decision (the fix) in both states;
/// * OFF leaves the bucket uncharged, so the ON state resumes from a full
///   bucket and its sliding window holds (burst + rate × elapsed).
///
/// The mid-drain toggle mechanics are additionally pinned by vnc_s_25 /
/// s_27 / s_28 / s_29 at 2560×1440; this test adds the codec dimension at
/// a size that keeps the suite fast.
#[tokio::test]
async fn jimma_fast_off_to_on_toggle_bounded_jpeg_and_rate() {
    let (go1_tx, mut go1_rx) = tokio::sync::oneshot::channel::<()>();
    let (go2_tx, mut go2_rx) = tokio::sync::oneshot::channel::<()>();
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, 1280, 720).await;
        read_setup(&mut s).await;
        // Two genuinely different colourful paints (the dedup lets both
        // through): the first drains uncapped (OFF), the second capped (ON).
        let up1 = update(&[rect(
            0,
            0,
            1280,
            720,
            0,
            &wallpaper_band(1280, 720, 0, 0xC0_11_11),
        )]);
        let up2 = update(&[rect(
            0,
            0,
            1280,
            720,
            0,
            &wallpaper_band(1280, 720, 0, 0x5E_ED),
        )]);
        let _ = (&mut go1_rx).await;
        s.write_all(&up1).await.unwrap();
        let _ = (&mut go2_rx).await;
        s.write_all(&up2).await.unwrap();
        // Then stay silent: the pull loop parks, the drain quiets.
        while read_client_message_opt(&mut s).await.is_some() {}
    })
    .await;

    let t0 = Arc::new(Instant::now());
    let mut rig = connect_full(port, false, true, t0).await;
    let _ = go1_tx.send(());
    // OFF phase: the uncapped drain streams the first frame; wait for quiet.
    rig.recv_until_quiet(Duration::from_millis(1500), Duration::from_secs(30))
        .await;
    let off_count = rig.marks.len();
    // Toggle ON, then release the second frame: the ON drain is quota-paced.
    rig.client
        .send(Instruction::new("bwcap", ["on".to_string()]))
        .await
        .unwrap();
    let toggle_ms = rig.elapsed_ms();
    let _ = go2_tx.send(());
    rig.recv_until_quiet(Duration::from_millis(1500), Duration::from_secs(60))
        .await;

    let off: Vec<&FrameMark> = rig.marks[..off_count].iter().collect();
    let on: Vec<&FrameMark> = rig.marks[off_count..].iter().collect();
    let off_total: usize = off.iter().map(|m| m.wire).sum();
    let on_total: usize = on.iter().map(|m| m.wire).sum();
    let on_count = on.len();
    let max_wire = rig.marks.iter().map(|m| m.wire).max().unwrap_or(0);
    let off_jpeg = off.iter().filter(|m| m.jpeg).count();
    let on_jpeg = on.iter().filter(|m| m.jpeg).count();

    // Per-message boundedness across the toggle (the gateway contract).
    assert!(
        off_count >= 2,
        "the first frame must tile even when the cap is off, got {off_count}"
    );
    assert!(
        off_total > BW_BURST_CAPACITY,
        "the OFF content must exceed the burst to prove tiling ({off_total} B)"
    );
    assert!(
        max_wire <= BW_BURST_CAPACITY,
        "a framed message exceeded the burst ({max_wire} B > {} B): bounded tiling must hold in BOTH states",
        BW_BURST_CAPACITY
    );
    // The codec fix at session level: band-level JPEG decision, both states.
    assert!(
        off_jpeg * 2 >= off_count,
        "OFF tiles must follow the band codec (majority JPEG), got {off_jpeg}/{off_count}"
    );
    assert!(
        on_count >= 1 && on_jpeg * 2 >= on_count,
        "ON tiles must follow the band codec, got {on_jpeg}/{on_count}"
    );
    // Sliding window: the ON phase resumes from the FULL bucket (OFF never
    // charged it) and its bytes stay within burst + rate × elapsed.
    if let Some(l) = on.last().cloned() {
        let window = Duration::from_secs_f64(((l.at_ms - toggle_ms) / 1000.0).max(0.001));
        assert!(
            on_total <= rate_ceiling(window),
            "ON sliding window violated: {on_total} B over {window:?} (ceiling {})",
            rate_ceiling(window)
        );
    }
    eprintln!(
        "[jimma-fast-toggle] OFF {off_count} frames/{off_total} B ({off_jpeg} jpeg) → ON {on_count} frames/{on_total} B ({on_jpeg} jpeg), max framed {max_wire} B (burst {BW_BURST_CAPACITY}), toggle at {toggle_ms:.0}ms"
    );
    rig.end().await;
    let _ = server.await;
}

// ---------------------------------------------------------------------------------------------
// The configuration runs (heavy; opt-in via CRACAMOLE_JIMMA_FIXTURE=1)
// ---------------------------------------------------------------------------------------------

// A — legacy proxy (no bwcap): the previous 1440p-candidate output path.
#[tokio::test]
async fn jimma_a_1440p_legacy_proxy_wallpaper_is_jpeg() {
    if !heavy_opt_in() {
        eprintln!("[A-1440p-legacy] skipped: heavy run (opt-in: CRACAMOLE_JIMMA_FIXTURE=1)");
        return;
    }
    let r = measure(
        "A-1440p-legacy",
        (2560, 1440),
        Some((2560, 1440)),
        false,
        false,
        None,
        Duration::from_secs(60),
    )
    .await;
    let wallpaper: Vec<&FrameMark> = r
        .frames
        .iter()
        .filter(|m| m.x == 0 && (m.y as u32) < 1440 && m.payload >= 256)
        .collect();
    let jpeg = wallpaper.iter().filter(|m| m.jpeg).count();
    // MEASUREMENT PIN: the legacy band-level path encodes the colourful
    // wallpaper as JPEG. This is the classic-default baseline a minimal fix
    // must keep true.
    assert!(
        jpeg > 0,
        "legacy path must JPEG the wallpaper, got {} frames",
        wallpaper.len()
    );
    // Pixel sanity: the corner was painted at all (not the untouched ground).
    assert_ne!(r.corner_probe, Some([0, 0, 0]), "replay must show content");
    // Content delivery: the text glyphs and document whites reached the
    // client framebuffer.
    assert!(r.text_bright > 0, "text content must reach the replay");
    assert!(r.scroll_bright > 0, "scroll content must reach the replay");
    // Coordinator criteria (identity scale — the output is not resampled):
    // pixel-exact text and a bounded wallpaper image error. The band-level
    // decision keeps text bands PNG (chroma 0), so the glyphs must survive
    // losslessly. If a drain ever merges the text rows into a colourful
    // band, this fires — that merged-band tradeoff is the finding to
    // report, not a silently weakened assert.
    assert_eq!(
        r.text_mismatch,
        Some(0),
        "text region must be pixel-exact, got {} mismatched pixels",
        r.text_mismatch.unwrap_or(usize::MAX)
    );
    let mae = r
        .wallpaper_mae
        .expect("identity scale measures the wallpaper MAE");
    // Bound rationale: the fixture's wallpaper is adversarial for JPEG
    // (sawtooth %128/%160/%224 wraps + 16px block noise); the measured
    // q80 error on it is genuine lossy error (16-23 MAE in the runs to
    // date), not corruption. 32.0 catches gross corruption (channel
    // swaps / wrong regions measure 40+) with headroom.
    assert!(
        mae <= 32.0,
        "wallpaper image error must stay bounded (JPEG q80), MAE {mae:.2}"
    );
    // Static-desktop dedup: at most the first tick frame.
    assert!(
        r.tick_frames() <= 1,
        "identical ticks must dedup to ≤1 frame, got {}",
        r.tick_frames()
    );
}

#[tokio::test]
async fn jimma_b_1440p_saver_off_band_codec_jpeg() {
    if !heavy_opt_in() {
        eprintln!("[B-1440p-off] skipped: heavy run (opt-in: CRACAMOLE_JIMMA_FIXTURE=1)");
        return;
    }
    let r = measure(
        "B-1440p-off",
        (2560, 1440),
        Some((2560, 1440)),
        true,
        false,
        None,
        Duration::from_secs(60),
    )
    .await;
    let wallpaper: Vec<&FrameMark> = r
        .frames
        .iter()
        .filter(|m| m.x == 0 && (m.y as u32) < 1440 && m.payload >= 256)
        .collect();
    let jpeg = wallpaper.iter().filter(|m| m.jpeg).count();
    // MEASUREMENT PIN (flipped by the band-codec fix, ruling 2026-12-22):
    // the negotiated saver's uncapped drain still tiles at 32 KiB, but the
    // codec is decided ONCE per dirty band — the colourful wallpaper band
    // passes the band-level gate, so its tiles are JPEG. Pre-fix, every
    // tile sat below the 16384px area gate and the band starved into PNG
    // (720 PNG frames / 10.7 MB for this phase, mode OFF).
    assert!(
        jpeg > 0,
        "saver-off drain must JPEG the colourful wallpaper via the band-level decision, got {jpeg} of {} tiles",
        wallpaper.len()
    );
    // Content delivery: the text glyphs and document whites reached the
    // client framebuffer.
    assert!(r.text_bright > 0, "text content must reach the replay");
    assert!(r.scroll_bright > 0, "scroll content must reach the replay");
    // Coordinator criteria (identity scale): pixel-exact text and bounded
    // wallpaper image error — the uncapped drain keeps up, so the text band
    // stays separate (chroma 0 → PNG → exact).
    assert_eq!(
        r.text_mismatch,
        Some(0),
        "text region must be pixel-exact, got {} mismatched pixels",
        r.text_mismatch.unwrap_or(usize::MAX)
    );
    let mae = r
        .wallpaper_mae
        .expect("identity scale measures the wallpaper MAE");
    // Bound rationale: the fixture's wallpaper is adversarial for JPEG
    // (sawtooth %128/%160/%224 wraps + 16px block noise); the measured
    // q80 error on it is genuine lossy error (16-23 MAE in the runs to
    // date), not corruption. 32.0 catches gross corruption (channel
    // swaps / wrong regions measure 40+) with headroom.
    assert!(
        mae <= 32.0,
        "wallpaper image error must stay bounded (JPEG q80), MAE {mae:.2}"
    );
    // Static-desktop dedup: at most the first tick frame.
    assert!(
        r.tick_frames() <= 1,
        "identical ticks must dedup to ≤1 frame, got {}",
        r.tick_frames()
    );
}

#[tokio::test]
async fn jimma_c_1440p_saver_on_capped_band_codec_jpeg() {
    if !heavy_opt_in() {
        eprintln!("[C-1440p-on] skipped: heavy run (opt-in: CRACAMOLE_JIMMA_FIXTURE=1)");
        return;
    }
    let r = measure(
        "C-1440p-on",
        (2560, 1440),
        Some((2560, 1440)),
        true,
        true,
        None,
        Duration::from_secs(200),
    )
    .await;
    let jpeg = r.frames.iter().filter(|m| m.jpeg).count();
    // MEASUREMENT PIN (flipped by the band-codec fix): under the cap the
    // tiles follow the band-level decision — the colourful wallpaper band
    // JPEGs, so the 3 Mbps budget carries far more pixels per byte.
    // Pre-fix: 720 PNG frames / 6.1 MB over 16.2 s for this phase.
    assert!(
        jpeg > 0,
        "capped saver must JPEG the colourful wallpaper via the band-level decision, got {jpeg}"
    );
    // Cap adherence over the observed window: burst + rate × elapsed (+ slack).
    if let (Some(first), Some(last)) = (r.frames.first(), r.frames.last()) {
        let window = Duration::from_secs_f64((last.at_ms - first.at_ms) / 1000.0);
        let total: usize = r.frames.iter().map(|m| m.wire).sum();
        assert!(
            total <= rate_ceiling(window),
            "cap violated: {total} B over {window:?} (ceiling {})",
            rate_ceiling(window)
        );
    }
    // Content delivery UNDER THE CAP: the drain lags, so the text/scroll
    // spans merge with the wallpaper rows into bounding-box bands and their
    // pixels ride inside wallpaper-classified tiles (the per-phase table
    // shows text/scroll = 0 there — a classification artifact, verified by
    // the invalidation design: deferred tiles are re-encoded from the
    // current truth). The probes prove the content reached the framebuffer.
    assert!(
        r.text_bright > 0,
        "capped text content must reach the replay"
    );
    assert!(
        r.scroll_bright > 0,
        "capped scroll content must reach the replay"
    );
    // Coordinator criteria (identity scale): pixel-exact text and bounded
    // wallpaper image error. RISK NOTE: the capped drain lags, so the text
    // rows may merge into a colourful full-width band whose band-level
    // decision is JPEG — that would expose the text to lossy and fire this
    // assert. If it fires, the merged-band tradeoff is the finding to
    // report (with the mismatch count), not a silently weakened assert.
    assert_eq!(
        r.text_mismatch,
        Some(0),
        "text region must be pixel-exact under the cap, got {} mismatched pixels (merged-band JPEG exposure?)",
        r.text_mismatch.unwrap_or(usize::MAX)
    );
    let mae = r
        .wallpaper_mae
        .expect("identity scale measures the wallpaper MAE");
    // Bound rationale: the fixture's wallpaper is adversarial for JPEG
    // (sawtooth %128/%160/%224 wraps + 16px block noise); the measured
    // q80 error on it is genuine lossy error (16-23 MAE in the runs to
    // date), not corruption. 32.0 catches gross corruption (channel
    // swaps / wrong regions measure 40+) with headroom.
    assert!(
        mae <= 32.0,
        "wallpaper image error must stay bounded (JPEG q80), MAE {mae:.2}"
    );
    // Static-desktop dedup: at most the first tick frame.
    assert!(
        r.tick_frames() <= 1,
        "identical ticks must dedup to ≤1 frame, got {}",
        r.tick_frames()
    );
}

#[tokio::test]
async fn jimma_a_5k_legacy_proxy_caps_to_1440p_and_jpegs() {
    if !heavy_opt_in() {
        eprintln!("[A-5k-legacy] skipped: heavy run (opt-in: CRACAMOLE_JIMMA_FIXTURE=1)");
        return;
    }
    let _guard = BIG_SCREEN.lock().await;
    let r = measure(
        "A-5k-legacy",
        (5120, 2880),
        Some((2560, 1440)),
        false,
        false,
        None,
        Duration::from_secs(120),
    )
    .await;
    let jpeg = r.frames.iter().filter(|m| m.jpeg).count();
    assert!(jpeg > 0, "legacy 5K path must JPEG the wallpaper");
    assert_eq!(
        r.replay_size,
        (2560, 1440),
        "vscale auto caps the 5K output"
    );
    assert!(r.text_bright > 0, "text content must reach the replay");
    assert!(r.scroll_bright > 0, "scroll content must reach the replay");
    assert!(
        r.tick_frames() <= 1,
        "identical ticks must dedup to ≤1 frame, got {}",
        r.tick_frames()
    );
}

#[tokio::test]
async fn jimma_b_5k_saver_off_band_codec_jpeg() {
    if !heavy_opt_in() {
        eprintln!("[B-5k-off] skipped: heavy run (opt-in: CRACAMOLE_JIMMA_FIXTURE=1)");
        return;
    }
    let _guard = BIG_SCREEN.lock().await;
    let r = measure(
        "B-5k-off",
        (5120, 2880),
        Some((2560, 1440)),
        true,
        false,
        None,
        Duration::from_secs(120),
    )
    .await;
    let jpeg = r.frames.iter().filter(|m| m.jpeg).count();
    // MEASUREMENT PIN (flipped by the band-codec fix): the saver-off drain
    // tiles at 32 KiB but the codec follows the band-level decision — the
    // colourful wallpaper (downscaled to the 1440p output) JPEGs. Pre-fix:
    // 720 PNG frames / 13.3 MB, mode OFF.
    assert!(
        jpeg > 0,
        "5K saver-off drain must JPEG the wallpaper via the band-level decision, got {jpeg}"
    );
    assert!(r.text_bright > 0, "text content must reach the replay");
    assert!(r.scroll_bright > 0, "scroll content must reach the replay");
    // Scaled output (5K→1440p): area-averaging is lossy by design, so the
    // pixel-exact text / wallpaper-MAE criteria apply to the identity-scale
    // configs only; the delivery probes cover this one.
    assert!(
        r.tick_frames() <= 1,
        "identical ticks must dedup to ≤1 frame, got {}",
        r.tick_frames()
    );
}

#[tokio::test]
async fn jimma_c_5k_saver_on_bounded_window_rate() {
    if !heavy_opt_in() {
        eprintln!("[C-5k-on-window] skipped: heavy run (opt-in: CRACAMOLE_JIMMA_FIXTURE=1)");
        return;
    }
    let _guard = BIG_SCREEN.lock().await;
    // Capped 5K: a bounded window (the full wallpaper drain at the cap would
    // take minutes); the sustained rate is the metric.
    let r = measure(
        "C-5k-on-window",
        (5120, 2880),
        Some((2560, 1440)),
        true,
        true,
        Some(Duration::from_secs(45)),
        Duration::from_secs(0),
    )
    .await;
    if let (Some(f), Some(l)) = (r.frames.first(), r.frames.last()) {
        let window = Duration::from_secs_f64((l.at_ms - f.at_ms) / 1000.0);
        let total: usize = r.frames.iter().map(|m| m.wire).sum();
        let rate = total as f64 / window.as_secs_f64().max(0.001);
        eprintln!(
            "[C-5k-on-window] sustained {total} B over {window:?} = {rate:.0} B/s (cap {BW_RATE_BPS} B/s, burst {BW_BURST_CAPACITY} B)"
        );
        assert!(
            total <= rate_ceiling(window),
            "cap violated: {total} B over {window:?}"
        );
    }
    // The bounded window measures rate/burst/PROGRESS (coordinator handoff
    // msg_734b73af584c): it must NOT rely on a JPEG tile appearing within
    // the window — drain progress is machine-speed dependent, and the 5K
    // resampled wallpaper's band-level candidacy itself varies with the
    // drain's state (the pre-fix run measured 0 JPEG in-window for that
    // reason, not because the codec fix regressed). JPEG at 5K is pinned
    // by the quiescence-wait configurations (A-5k / B-5k) and the fast
    // toggle + encode microbench, which wait for events/goal completion
    // instead of a time window.
    assert!(
        !r.frames.is_empty(),
        "the bounded window must observe drain progress (frames arriving)"
    );
    if let Some(max_wire) = r.frames.iter().map(|m| m.wire).max() {
        assert!(
            max_wire <= BW_BURST_CAPACITY,
            "a framed message exceeded the burst ({max_wire} B > {} B)",
            BW_BURST_CAPACITY
        );
    }
    // The bounded window stops mid-drain: content-delivery probes are not
    // meaningful here (the drain had not reached the later phases).
    assert!(
        r.tick_frames() <= 1,
        "identical ticks must dedup to ≤1 frame, got {}",
        r.tick_frames()
    );
}

// Native (no vscale) isolates the scale stage: same content, no resample.
#[tokio::test]
async fn jimma_native_5k_scale_isolate() {
    if !heavy_opt_in() {
        eprintln!("[N-5k-native] skipped: heavy run (opt-in: CRACAMOLE_JIMMA_FIXTURE=1)");
        return;
    }
    let _guard = BIG_SCREEN.lock().await;
    let r = measure(
        "N-5k-native",
        (5120, 2880),
        None,
        false,
        false,
        None,
        Duration::from_secs(120),
    )
    .await;
    assert_eq!(r.replay_size, (5120, 2880), "native stays 5K");
    let jpeg = r.frames.iter().filter(|m| m.jpeg).count();
    assert!(jpeg > 0, "native legacy path must JPEG the wallpaper");
    assert!(r.text_bright > 0, "text content must reach the replay");
    assert!(r.scroll_bright > 0, "scroll content must reach the replay");
    // Coordinator criteria (identity scale — native is the no-resample
    // isolate): pixel-exact text and bounded wallpaper image error.
    assert_eq!(
        r.text_mismatch,
        Some(0),
        "text region must be pixel-exact, got {} mismatched pixels",
        r.text_mismatch.unwrap_or(usize::MAX)
    );
    let mae = r
        .wallpaper_mae
        .expect("identity scale measures the wallpaper MAE");
    // Bound rationale: the fixture's wallpaper is adversarial for JPEG
    // (sawtooth %128/%160/%224 wraps + 16px block noise); the measured
    // q80 error on it is genuine lossy error (16-23 MAE in the runs to
    // date), not corruption. 32.0 catches gross corruption (channel
    // swaps / wrong regions measure 40+) with headroom.
    assert!(
        mae <= 32.0,
        "wallpaper image error must stay bounded (JPEG q80), MAE {mae:.2}"
    );
    // No tick-dedup assertion here: the native isolate runs without the
    // tick phase (no scale pipeline → no content dedup; identical updates
    // re-encode by design — the legacy behavior). The run's totals include
    // whatever the silent server phase produced (nothing).
}

// ---------------------------------------------------------------------------------------------
// The encode-stage isolate: direct Display, no session, identical content.
// ---------------------------------------------------------------------------------------------

/// Paint the wallpaper gradient into a fresh 5K display (row-wise, fast).
fn paint_wallpaper_5k() -> Display {
    let (w, h) = (5120u32, 2880u32);
    let mut d = Display::new_with_max_dimension(w, h, 5120);
    d.set_jpeg_enabled(true);
    let mut row = vec![0u8; w as usize * 4];
    for y in 0..h {
        for x in 0..w {
            let block = (x / 16 + y / 16) & 3;
            let n = [40u32, 90, 150, 210][block as usize];
            let r = ((x * 3 + y * 5) % 128 + n) as u8;
            let g = ((x * 7 + y * 11) % 160) as u8;
            let b = ((x * 13 + y * 17) % 224 + n / 2) as u8;
            let o = x as usize * 4;
            row[o] = r;
            row[o + 1] = g;
            row[o + 2] = b;
            row[o + 3] = 255;
        }
        d.put_row_raw(0, y, &row);
    }
    d.mark_dirty(Rect::new(0, 0, w, h));
    d
}

fn count_codecs(items: &[FlushItem]) -> (usize, usize, usize) {
    let mut png = 0usize;
    let mut jpeg = 0usize;
    let mut bytes = 0usize;
    for i in items {
        if let FlushItem::Frame(f) = i {
            if f.mime == Mime::Jpeg {
                jpeg += 1;
            } else {
                png += 1;
            }
            bytes += f.data.len();
        }
    }
    (png, jpeg, bytes)
}

#[tokio::test]
async fn jimma_encode_microbench_flush_binary_vs_limited() {
    if !heavy_opt_in() {
        eprintln!("[encode-5k-wallpaper] skipped: heavy run (opt-in: CRACAMOLE_JIMMA_FIXTURE=1)");
        return;
    }
    let _guard = BIG_SCREEN.lock().await;
    // Route 1: flush_binary — the legacy/original route (band-level codec).
    let mut d = paint_wallpaper_5k();
    let t = Instant::now();
    let items = d.flush_binary();
    let binary_time = t.elapsed();
    let (png1, jpeg1, bytes1) = count_codecs(&items);

    // Route 2: flush_binary_limited(usize::MAX) — the saver-off drain route.
    let mut d2 = paint_wallpaper_5k();
    let t = Instant::now();
    let items2 = d2.flush_binary_limited(usize::MAX);
    let limited_max_time = t.elapsed();
    let (png2, jpeg2, bytes2) = count_codecs(&items2);

    // Route 3: flush_binary_limited(one budgeted batch) — the saver-on route.
    let mut d3 = paint_wallpaper_5k();
    let t = Instant::now();
    let items3 = d3.flush_binary_limited(BW_TILE_TARGET + FRAME_HEADER_LEN);
    let limited_capped_time = t.elapsed();
    let (png3, jpeg3, bytes3) = count_codecs(&items3);

    eprintln!(
        "[encode-5k-wallpaper] flush_binary: {png1} png / {jpeg1} jpeg, {bytes1} B payload, {binary_time:?}"
    );
    eprintln!(
        "[encode-5k-wallpaper] limited(usize::MAX): {png2} png / {jpeg2} jpeg, {bytes2} B payload, {limited_max_time:?}"
    );
    eprintln!(
        "[encode-5k-wallpaper] limited({BW_TILE_TARGET}+{FRAME_HEADER_LEN}): {png3} png / {jpeg3} jpeg, {bytes3} B payload (first budgeted batch), {limited_capped_time:?}"
    );
    // Thin-slice measurement (the ruling's "先量再加"): route 2's tiles are
    // 5120×1 row slices — the thinnest JPEG case (per-tile header + one
    // 8×8-block row). The ratio of tiled-JPEG payload to the single
    // band-level JPEG is the data deciding whether a finite-height JPEG
    // adjustment is needed; no directional assert (that is the measurement).
    eprintln!(
        "[encode-5k-wallpaper] thin-slice ratio: limited(usize::MAX) {bytes2} B vs flush_binary {bytes1} B = {:.2}×",
        bytes2 as f64 / bytes1.max(1) as f64
    );

    // MEASUREMENT PINS (flipped by the band-codec fix): all three routes now
    // JPEG the colourful 5K wallpaper — the codec is decided once per dirty
    // band and every tile follows it. Pre-fix, both limited routes produced
    // zero JPEG (2880 / 2 tiles, all PNG) because every tile sat below the
    // 16384px area gate.
    assert!(
        jpeg1 > 0,
        "flush_binary must JPEG the 5K wallpaper (got {jpeg1})"
    );
    assert!(
        jpeg2 > 0,
        "limited(usize::MAX) must JPEG via the band decision (got {jpeg2})"
    );
    assert_eq!(
        png2, 0,
        "limited(usize::MAX) must have no PNG tiles left (got {png2})"
    );
    assert!(
        jpeg3 > 0,
        "limited(capped) must JPEG via the band decision (got {jpeg3})"
    );
    assert_eq!(
        png3, 0,
        "limited(capped) must have no PNG tiles left (got {png3})"
    );
}
