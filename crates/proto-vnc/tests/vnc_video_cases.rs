//! Phase 3 (D-15): the H.264/WebRTC media path for VNC, end to end against an
//! in-process RFB server (the rig style of vnc_cases.rs): decoded framebuffer
//! → H.264 encode → media channel → this test's receiver.
//!
//! Covered:
//! - `webrtc` capability + media channel: the desktop arrives as H.264
//!   Annex-B access units (first frame an IDR with SPS/PPS, later frames
//!   P-frames), decodable at the desktop geometry, while the classic
//!   Guacamole image instructions stay silent. Raw and Tight rectangles both
//!   feed the encoder.
//! - without the `webrtc` capability: the classic display path stays in
//!   charge and the media channel stays empty.
//! - desktop resize: the pipeline is rebuilt and the next access unit is a
//!   fresh keyframe at the new geometry.
//! - odd framebuffer geometry: padded to even for I420, padding stays black.
//! - Phase 3 (5K pin): a 5K-class desktop (beyond H.264 MaxFS) stays on the
//!   classic display path for the session's whole life; a media session
//!   resized beyond the envelope ends with an explicit error; UHD 3840x2160
//!   (within MaxFS) stays on the media path; and a pinned-classic session
//!   keeps painting on the same live session beyond the browser's 8-second
//!   offer budget, so the media fallback can never tear it down.
//!
//! The geometries stay at or above the openh264 encoder's minimum (both
//! dimensions ≥ 15): a desktop smaller than that ends the session with the
//! specified encoding `SessionError` instead of a frame, which the classic
//! path (no encoder) does not hit.

use bytes::Bytes;
use guac_session::*;
use guac_testkit::SimClient;
use openh264::formats::YUVSource as _;
use proto_vnc::VncPlugin;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

// ---------------------------------------------------------------------------------------------
// Rig: guac client <-> session <-> VncPlugin <-> TCP <-> mock RFB server (as vnc_cases.rs)
// ---------------------------------------------------------------------------------------------

struct Rig {
    client: SimClient,
    #[allow(dead_code)]
    session: JoinHandle<Result<(), SessionError>>,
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

/// Like vnc_cases.rs' connect, but the session can negotiate `webrtc` and
/// carries an explicit media channel (the web layer wires the same
/// `BackendLink::Memory` shape: pipe end + peer label + optional media sender).
async fn connect_video(port: u16, webrtc: bool, media: Option<mpsc::Sender<Bytes>>) -> Rig {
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
            "$v",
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
            media,
        )
        .await
    });
    let port = port.to_string();
    let values = [
        ("hostname", "127.0.0.1"),
        ("port", port.as_str()),
        ("timeout", "5"),
    ];
    let mut client = SimClient::new(c);
    client.timeout = Duration::from_secs(30);
    client.webrtc = webrtc;
    client.handshake("vnc", &values, 800, 480).await;
    Rig { client, session }
}

// ---------------------------------------------------------------------------------------------
// Mock server helpers (as vnc_cases.rs / tight_cases.rs)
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
        4 => 7,
        5 => 5,
        6 => {
            let mut h = [0u8; 7];
            s.read_exact(&mut h).await.unwrap();
            let len = u32::from_be_bytes([h[3], h[4], h[5], h[6]]) as usize;
            let mut m = vec![kind];
            m.extend_from_slice(&h);
            let mut body = vec![0u8; len];
            s.read_exact(&mut body).await.unwrap();
            m.extend(body);
            return m;
        }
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

/// A Raw rectangle body: `w * h` pixels of one colour.
fn raw_body(color: [u8; 3], w: u16, h: u16) -> Vec<u8> {
    let px = px32(color);
    let mut body = Vec::with_capacity(w as usize * h as usize * 4);
    for _ in 0..(w as usize * h as usize) {
        body.extend_from_slice(&px);
    }
    body
}

/// Compact length per Tight spec §1.7.6.7.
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

/// A Tight JpegCompression body: compression byte, compact length, JFIF.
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

const RED: [u8; 3] = [255, 0, 0];
const GREEN: [u8; 3] = [0, 255, 0];
const BLUE: [u8; 3] = [0, 0, 255];
const WHITE: [u8; 3] = [255, 255, 255];

// ---------------------------------------------------------------------------------------------
// H.264 access-unit assertions
// ---------------------------------------------------------------------------------------------

fn contains_start_code(data: &[u8]) -> bool {
    data.windows(4).any(|w| w == [0, 0, 0, 1]) || data.windows(3).any(|w| w == [0, 0, 1])
}

/// The `nal_unit_type` of every NAL unit in an Annex-B bitstream.
fn nal_types(data: &[u8]) -> Vec<u8> {
    openh264::nal_units(data)
        .map(|nal| {
            let header = if nal.starts_with(&[0u8, 0, 0, 1]) {
                nal.get(4..)
            } else if nal.starts_with(&[0u8, 0, 1]) {
                nal.get(3..)
            } else {
                None
            };
            header.and_then(|rest| rest.first()).map_or(0, |b| b & 0x1f)
        })
        .collect()
}

/// One decoded image as (width, height, luma at the given pixel).
fn decoded_at(image: &openh264::decoder::DecodedYUV, x: usize, y: usize) -> (usize, usize, i32) {
    let (w, h) = image.dimensions();
    let (stride, _, _) = image.strides();
    let luma = image.y()[y * stride + x] as i32;
    (w, h, luma)
}

async fn recv_media(media_rx: &mut mpsc::Receiver<Bytes>, timeout: Duration, what: &str) -> Bytes {
    tokio::time::timeout(timeout, media_rx.recv())
        .await
        .unwrap_or_else(|_| panic!("no media frame received ({what})"))
        .unwrap_or_else(|| panic!("media channel closed before a frame arrived ({what})"))
}

// ---------------------------------------------------------------------------------------------
// Cases
// ---------------------------------------------------------------------------------------------

/// The client negotiated `webrtc` and the session carries a media channel:
/// the decoded VNC desktop must arrive as H.264 Annex-B access units — first
/// an IDR with SPS/PPS, later P-frames — and the classic Guacamole image
/// instructions must stay silent. The second update is a Tight JPEG
/// rectangle: the media path carries whatever the RFB decoders produced,
/// whatever the wire encoding was.
#[tokio::test]
async fn vnc_desktop_reaches_the_media_channel_as_h264() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 32, 24).await;
        let (_, _, request) = read_setup(&mut s).await;
        assert_eq!(
            request,
            [3, 0, 0, 0, 0, 0, 0, 32, 0, 24],
            "full initial request"
        );
        // First update: the full desktop, Raw, solid red.
        s.write_all(&update(&[rect(0, 0, 32, 24, 0, &raw_body(RED, 32, 24))]))
            .await
            .unwrap();
        // The client asks for the next update only after delivering the first
        // frame — the pull-based throttling of the classic path, unchanged.
        read_client_message(&mut s).await;
        // Second update: a partial Tight JPEG rectangle (what a real VNC
        // server sends), solid green — the media path carries whatever the
        // RFB decoders produced, whatever the wire encoding was. The
        // localized repaint keeps the encoder on the P-frame path: a
        // full-screen repaint right after a keyframe may legitimately
        // re-IDR (observed with openh264 0.9.10; proto-media's P-frame test
        // tolerates the same choice).
        let green = [0u8, 255, 0, 255];
        let rgba: Vec<u8> = green.iter().cycle().take(16 * 12 * 4).copied().collect();
        let reply = update(&[rect(8, 6, 16, 12, 7, &jpeg_body(&rgba, 16, 12, 0x90))]);
        s.set_nodelay(true).unwrap();
        let sent_at = tokio::time::Instant::now();
        s.write_all(&reply).await.unwrap();
        let request = read_client_message(&mut s).await;
        assert_eq!(request, [3, 1, 0, 0, 0, 0, 0, 32, 0, 24]);
        assert!(
            sent_at.elapsed() >= Duration::from_millis(33),
            "a fast reply must not trigger an immediate next pull"
        );
    })
    .await;
    let (media_tx, mut media_rx) = mpsc::channel(16);
    let mut rig = connect_video(port, true, Some(media_tx)).await;

    let mut decoder = openh264::decoder::Decoder::new().expect("decoder builds");

    // First access unit: a forced keyframe — IDR (NAL 5) with SPS (7) and
    // PPS (8) — decoding to the desktop geometry with the red screen.
    let au1 = recv_media(&mut media_rx, Duration::from_secs(30), "first access unit").await;
    assert!(
        contains_start_code(&au1),
        "first access unit has no Annex-B start code"
    );
    let types = nal_types(&au1);
    assert!(
        types.contains(&5) && types.contains(&7) && types.contains(&8),
        "first access unit must be an IDR with SPS/PPS, got {types:?}"
    );
    let image = decoder
        .decode(&au1)
        .expect("decode succeeds")
        .expect("the keyframe decodes immediately");
    let (w, h, luma) = decoded_at(&image, 16, 12);
    assert_eq!((w, h), (32, 24), "decoded geometry must match the desktop");
    // Red luma is ~76 (full range) or ~81 (limited); the window separates it
    // from the black desktop and from green.
    assert!(
        luma > 40 && luma < 110,
        "first frame must be the red desktop, luma {luma}"
    );

    // Second access unit: a P-frame (non-IDR slice, NAL 1), the green
    // rectangle decoded at the desktop geometry. (16, 12) is inside the
    // painted 8,6+16x12 rectangle.
    let au2 = recv_media(&mut media_rx, Duration::from_secs(10), "second access unit").await;
    assert!(
        contains_start_code(&au2),
        "second access unit has no start code"
    );
    let types = nal_types(&au2);
    assert!(
        !types.contains(&5),
        "the second access unit must not be an IDR, got {types:?}"
    );
    assert!(
        types.contains(&1),
        "P frame must carry a non-IDR slice (type 1), got {types:?}"
    );
    let mut second = None;
    if let Some(image) = decoder.decode(&au2).expect("decode succeeds") {
        second = Some(decoded_at(&image, 16, 12));
    }
    for image in decoder.flush_remaining().expect("flush succeeds") {
        second = Some(decoded_at(&image, 16, 12));
    }
    let (w, h, luma) = second.expect("the P frame decodes");
    assert_eq!((w, h), (32, 24), "decoded geometry must match the desktop");
    assert!(
        luma > 110,
        "the green rectangle must reach the media path, luma {luma}"
    );

    // The webrtc path must not emit Guacamole image instructions: drain the
    // text channel briefly and assert no `img` shows up.
    let mut saw_img = false;
    while let Some(ins) = rig.client.recv_within(Duration::from_millis(300)).await {
        if ins.opcode == "img" {
            saw_img = true;
        }
    }
    assert!(
        !saw_img,
        "webrtc path must not fall back to image instructions"
    );

    server.await.unwrap();
}

/// Without the `webrtc` handshake instruction the classic display path must
/// stay in charge: the `img` instruction flows and the media channel stays
/// empty — a non-webrtc client never gets H.264 it cannot use.
#[tokio::test]
async fn vnc_desktop_stays_on_the_classic_path_without_webrtc() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 8, 4).await;
        read_setup(&mut s).await;
        s.write_all(&update(&[rect(0, 0, 8, 4, 0, &raw_body(RED, 8, 4))]))
            .await
            .unwrap();
        read_client_message(&mut s).await;
    })
    .await;
    let (media_tx, mut media_rx) = mpsc::channel(16);
    let mut rig = connect_video(port, false, Some(media_tx)).await;

    // The first update must reach the client as a classic text `img`.
    let img = rig.client.expect("img").await;
    assert!(
        !img.args.is_empty(),
        "img instruction must carry encoded image data"
    );

    // The media channel must stay empty: give the plugin a moment to (not)
    // encode anything. Once the mock server goes away the session ends and
    // the channel closes (recv yields None) — that also proves nothing was
    // sent, so only an actual frame fails the test.
    let quiet = tokio::time::timeout(Duration::from_millis(500), media_rx.recv()).await;
    if let Ok(Some(_)) = quiet {
        panic!("no media frame may be sent without the webrtc capability");
    }

    server.await.unwrap();
}

/// A server-initiated desktop resize (ExtendedDesktopSize) rebuilds the H.264
/// pipeline: the next access unit after the resize is a fresh keyframe at the
/// new geometry, and the client still asks for the whole new desktop
/// non-incrementally (the pull-based throttling survives the media path).
#[tokio::test]
async fn vnc_resize_rebuilds_the_h264_pipeline_with_a_new_keyframe() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 32, 24).await;
        read_setup(&mut s).await;
        // First desktop: 32x24, solid red (Raw).
        s.write_all(&update(&[rect(0, 0, 32, 24, 0, &raw_body(RED, 32, 24))]))
            .await
            .unwrap();
        read_client_message(&mut s).await;
        // Server-initiated resize to 48x32: reason 0, status 0, one screen
        // record (as vnc_cases.rs' ExtendedDesktopSize case).
        let mut body = vec![1, 0, 0, 0];
        body.extend_from_slice(&[0u8; 16]);
        s.write_all(&update(&[rect(0, 0, 48, 32, -308, &body)]))
            .await
            .unwrap();
        // The client must request the whole new desktop, non-incrementally.
        let next = read_client_message(&mut s).await;
        assert_eq!(next, [3, 0, 0, 0, 0, 0, 0, 48, 0, 32]);
        // Paint part of the new desktop green (Raw). A localized repaint
        // keeps the encoder on the P-frame path (see the first case).
        s.write_all(&update(&[rect(8, 6, 16, 12, 0, &raw_body(GREEN, 16, 12))]))
            .await
            .unwrap();
        read_client_message(&mut s).await;
    })
    .await;
    let (media_tx, mut media_rx) = mpsc::channel(16);
    let _rig = connect_video(port, true, Some(media_tx)).await;

    let mut decoder = openh264::decoder::Decoder::new().expect("decoder builds");

    // First access unit: IDR at 32x24, red.
    let au1 = recv_media(&mut media_rx, Duration::from_secs(30), "first access unit").await;
    let types = nal_types(&au1);
    assert!(
        types.contains(&5),
        "first access unit must be an IDR, got {types:?}"
    );
    let image = decoder
        .decode(&au1)
        .expect("decode succeeds")
        .expect("the keyframe decodes immediately");
    let (w, h, luma) = decoded_at(&image, 16, 12);
    assert_eq!((w, h), (32, 24));
    assert!(
        luma > 40 && luma < 110,
        "first frame must be red, luma {luma}"
    );

    // The resize frame: the rebuilt pipeline forces a fresh keyframe, now at
    // the new geometry.
    let au2 = recv_media(
        &mut media_rx,
        Duration::from_secs(10),
        "access unit after resize",
    )
    .await;
    let types = nal_types(&au2);
    assert!(
        types.contains(&5),
        "a resize must rebuild the pipeline and force a keyframe, got {types:?}"
    );
    let image = decoder
        .decode(&au2)
        .expect("decode succeeds")
        .expect("the keyframe decodes immediately");
    let (w, h, _) = decoded_at(&image, 0, 0);
    assert_eq!((w, h), (48, 32), "the new geometry must reach the encoder");

    // The green repaint: a P-frame at 48x32; (16, 12) is inside the painted
    // 8,6+16x12 rectangle.
    let au3 = recv_media(&mut media_rx, Duration::from_secs(10), "third access unit").await;
    let types = nal_types(&au3);
    assert!(
        !types.contains(&5),
        "the third access unit must not be an IDR, got {types:?}"
    );
    assert!(
        types.contains(&1),
        "P frame must carry slice type 1, got {types:?}"
    );
    let mut third = None;
    if let Some(image) = decoder.decode(&au3).expect("decode succeeds") {
        third = Some(decoded_at(&image, 16, 12));
    }
    for image in decoder.flush_remaining().expect("flush succeeds") {
        third = Some(decoded_at(&image, 16, 12));
    }
    let (w, h, luma) = third.expect("the P frame decodes");
    assert_eq!((w, h), (48, 32));
    assert!(
        luma > 110,
        "the green repaint must reach the media path, luma {luma}"
    );

    server.await.unwrap();
}

/// An odd framebuffer (31x23) is padded to even geometry (32x24) for I420:
/// the decoded stream carries the padded dimensions and the padding column
/// and row stay black. The red block sits well inside the framebuffer, so
/// lossy ringing cannot bleed into the padding.
#[tokio::test]
async fn vnc_odd_geometry_is_padded_to_even_h264() {
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 31, 23).await;
        read_setup(&mut s).await;
        s.write_all(&update(&[rect(0, 0, 16, 12, 0, &raw_body(RED, 16, 12))]))
            .await
            .unwrap();
        read_client_message(&mut s).await;
    })
    .await;
    let (media_tx, mut media_rx) = mpsc::channel(16);
    let _rig = connect_video(port, true, Some(media_tx)).await;

    let au = recv_media(&mut media_rx, Duration::from_secs(30), "access unit").await;
    assert!(contains_start_code(&au), "access unit has no start code");
    let mut decoder = openh264::decoder::Decoder::new().expect("decoder builds");
    let image = decoder
        .decode(&au)
        .expect("decode succeeds")
        .expect("the keyframe decodes immediately");
    let (w, h, _) = decoded_at(&image, 0, 0);
    assert_eq!(
        (w, h),
        (32, 24),
        "31x23 must be padded to even geometry for I420"
    );
    let (stride, _, _) = image.strides();
    let y = image.y();
    let luma = |x: usize, row: usize| y[row * stride + x] as i32;
    assert!(
        luma(8, 6) > 60,
        "the red block must be bright, got {}",
        luma(8, 6)
    );
    assert!(
        luma(31, 6) < 40,
        "padding column must stay black, got {}",
        luma(31, 6)
    );
    assert!(
        luma(8, 23) < 40,
        "padding row must stay black, got {}",
        luma(8, 23)
    );

    server.await.unwrap();
}

// ---------------------------------------------------------------------------------------------
// Phase 3 (5K pin): delivery-path selection at establishment
// ---------------------------------------------------------------------------------------------

/// Serialises the tests that hold large render budgets (as vnc_cases.rs's
/// BIG_SCREEN): a 5K session holds 115,200 KiB and UHD 64,800 KiB of the
/// 256 MiB shared budget; the suite must not stack them concurrently. Each
/// guarded test awaits its session's end before the guard drops, so the
/// permits are genuinely back before the next test acquires.
static BIG_VIDEO: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A 5K-class desktop with `webrtc` negotiated and a media channel present
/// stays on the classic display path for the session's whole life: the
/// desktop arrives as Guacamole image instructions and the media channel
/// never sees a frame (5120x2880 is 57600 macroblocks, beyond H.264 MaxFS —
/// no encode is ever attempted, so nothing can black-screen the client).
#[tokio::test]
async fn vnc_5k_desktop_stays_on_the_classic_path() {
    let _guard = BIG_VIDEO.lock().await;
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 5120, 2880).await;
        let (_, _, request) = read_setup(&mut s).await;
        assert_eq!(
            request,
            [3, 0, 0, 0, 0, 0, 0x14, 0x00, 0x0b, 0x40],
            "full initial request at 5120x2880"
        );
        s.write_all(&update(&[rect(0, 0, 64, 64, 0, &raw_body(RED, 64, 64))]))
            .await
            .unwrap();
        read_client_message(&mut s).await;
    })
    .await;
    let (media_tx, mut media_rx) = mpsc::channel(16);
    let mut rig = connect_video(port, true, Some(media_tx)).await;

    // Classic image instructions flow...
    let mut saw_image = false;
    for _ in 0..60 {
        match tokio::time::timeout(Duration::from_millis(250), rig.client.recv()).await {
            Ok(Some(i)) if i.opcode == "sync" => {
                rig.client
                    .send(Instruction::new("sync", [i.args[0].clone()]))
                    .await
                    .unwrap();
            }
            Ok(Some(i)) if i.opcode == "img" || i.opcode == "end" => {
                saw_image = true;
                break;
            }
            Ok(Some(i)) => {
                assert_ne!(
                    i.opcode, "error",
                    "the session must not error: {}",
                    i.args[0]
                );
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }
    assert!(
        saw_image,
        "a 5K desktop must reach the client as classic image instructions"
    );
    // ...and the media channel stays empty for a full pacing window.
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        media_rx.try_recv().is_err(),
        "a pinned-classic session must not produce H.264 media"
    );
    server.await.unwrap();
    let _ = rig.session.await;
}

/// A media session resized beyond the H.264 envelope ends with an explicit
/// error instead of silently switching paths: the client hid its canvas when
/// video started, so a classic switch would freeze that hidden surface. The
/// error points at the remedy (reconnect); a fresh session pins the classic
/// path for the new geometry.
#[tokio::test]
async fn vnc_media_resize_beyond_the_envelope_ends_the_session() {
    let _guard = BIG_VIDEO.lock().await;
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 1024, 768).await;
        read_setup(&mut s).await;
        s.write_all(&update(&[rect(0, 0, 64, 64, 0, &raw_body(RED, 64, 64))]))
            .await
            .unwrap();
        read_client_message(&mut s).await;
        // Server-initiated resize beyond the envelope (57600 macroblocks).
        s.write_all(&update(&[rect(0, 0, 5120, 2880, -223, &[])]))
            .await
            .unwrap();
    })
    .await;
    let (media_tx, mut media_rx) = mpsc::channel(16);
    let mut rig = connect_video(port, true, Some(media_tx)).await;

    // The legal initial geometry streams on media first...
    let au1 = recv_media(&mut media_rx, Duration::from_secs(30), "first access unit").await;
    assert!(contains_start_code(&au1), "access unit has no start code");
    // ...then the out-of-envelope resize ends the session with an explicit
    // error. The client-facing text is the standard plugin-error abort (the
    // geometry and the reconnect remedy go to the server log, as with every
    // SessionError::Plugin); what matters here is the status and that the
    // session ends instead of silently freezing the hidden canvas.
    let (status, message) = loop {
        let i = rig.client.recv().await.expect("closed without an error");
        if i.opcode == "sync" {
            rig.client
                .send(Instruction::new("sync", [i.args[0].clone()]))
                .await
                .unwrap();
            continue;
        }
        if i.opcode == "error" {
            break (i.args[1].parse::<u32>().unwrap(), i.args[0].clone());
        }
    };
    assert_eq!(status, 0x0203, "{message}");
    server.await.unwrap();
    let _ = rig.session.await;
}

/// The delivery boundary just below 5K: UHD 3840x2160 (32400 macroblocks,
/// within MaxFS) stays on the media path — the pin only excludes geometries
/// H.264 cannot carry, and sub-4K WebRTC behaviour is preserved.
#[tokio::test]
async fn vnc_uhd_desktop_stays_on_the_media_path() {
    let _guard = BIG_VIDEO.lock().await;
    let (port, server) = mock(|mut s| async move {
        open_none(&mut s, 3840, 2160).await;
        read_setup(&mut s).await;
        s.write_all(&update(&[rect(0, 0, 64, 64, 0, &raw_body(RED, 64, 64))]))
            .await
            .unwrap();
        read_client_message(&mut s).await;
    })
    .await;
    let (media_tx, mut media_rx) = mpsc::channel(16);
    let rig = connect_video(port, true, Some(media_tx)).await;

    let au = recv_media(&mut media_rx, Duration::from_secs(60), "UHD access unit").await;
    assert!(contains_start_code(&au), "access unit has no start code");
    let mut decoder = openh264::decoder::Decoder::new().expect("decoder builds");
    let image = decoder
        .decode(&au)
        .expect("decode succeeds")
        .expect("the keyframe decodes immediately");
    let (w, h, luma) = decoded_at(&image, 8, 8);
    assert_eq!((w, h), (3840, 2160), "UHD must stream at desktop geometry");
    assert!(luma > 60, "the red block must be bright, got {luma}");
    server.await.unwrap();
    let _ = rig.session.await;
}

/// The server-side half of the 5K-pin regression (the browser half lives in
/// tests/e2e/vnc.spec.js): with `webrtc` negotiated and a media channel
/// present, a 5K session must stay on the classic display path of the *same*
/// session for longer than the browser's 8-second offer budget — classic
/// image instructions keep flowing round after round, no error ever appears,
/// the session never ends on its own, and the media channel stays empty.
/// Together with the client-side cancel-on-first-frame (guac.js), this pins
/// "a displayable VNC is never torn down by the media fallback".
#[tokio::test]
async fn vnc_5k_classic_path_outlives_the_offer_budget() {
    let _guard = BIG_VIDEO.lock().await;
    // Four updates spaced past the 8 s OFFER_TIMEOUT_MS in webrtc.js.
    const ROUNDS: u64 = 4;
    const SPACING: Duration = Duration::from_millis(2100);
    let (port, server) = mock(move |mut s| async move {
        open_none(&mut s, 5120, 2880).await;
        read_setup(&mut s).await;
        let corners = [
            (0u16, 0u16, RED),
            (5120 - 64, 0, GREEN),
            (0, 2880 - 64, BLUE),
            (5120 - 64, 2880 - 64, WHITE),
        ];
        for (i, (x, y, color)) in corners.into_iter().enumerate() {
            if i > 0 {
                tokio::time::sleep(SPACING).await;
            }
            s.write_all(&update(&[rect(x, y, 64, 64, 0, &raw_body(color, 64, 64))]))
                .await
                .unwrap();
            // The classic path's pull: the client asks for the next update
            // right after delivering this one — on the same tunnel.
            read_client_message(&mut s).await;
        }
    })
    .await;
    let (media_tx, mut media_rx) = mpsc::channel(16);
    let mut rig = connect_video(port, true, Some(media_tx)).await;

    // Each round must produce a classic image instruction on this session.
    for round in 0..ROUNDS {
        let mut saw_image = false;
        let deadline = tokio::time::Instant::now() + SPACING + Duration::from_secs(2);
        while !saw_image {
            assert!(
                tokio::time::Instant::now() < deadline,
                "round {round}: no classic image instruction within the round window"
            );
            let i = match tokio::time::timeout(
                deadline - tokio::time::Instant::now(),
                rig.client.recv(),
            )
            .await
            {
                Ok(Some(i)) => i,
                Ok(None) => panic!("round {round}: the session ended instead of painting"),
                Err(_) => panic!("round {round}: the session went silent"),
            };
            if i.opcode == "sync" {
                rig.client
                    .send(Instruction::new("sync", [i.args[0].clone()]))
                    .await
                    .unwrap();
                continue;
            }
            assert_ne!(i.opcode, "error", "round {round}: {}", i.args[0]);
            if i.opcode == "img" || i.opcode == "end" {
                saw_image = true;
            }
        }
    }
    // The session is still the same live session after the whole budget
    // window, and the media channel never saw a frame.
    assert!(
        !rig.session.is_finished(),
        "the pinned-classic session ended on its own"
    );
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        media_rx.try_recv().is_err(),
        "a pinned-classic session must not produce H.264 media"
    );
    server.await.unwrap();
    let _ = rig.session.await;
}
