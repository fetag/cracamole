//! Phase 3 Stage 0c: a real RDP session against the standalone rdp-fixture
//! server (tests/rdp-fixture), end to end: decoded desktop → H.264 encode →
//! media channel → this test's receiver.
//!
//! The fixture binary lives in its own workspace (its own Cargo.lock); build
//! it once with:
//!
//! ```sh
//! cargo build --manifest-path tests/rdp-fixture/Cargo.toml
//! ```
//!
//! or point `CRACAMOLE_RDP_FIXTURE` at an existing binary. When neither is
//! available the tests skip with a note instead of failing, so `cargo test
//! --workspace` stays green on machines without the fixture.

use bytes::Bytes;
use guac_session::{
    handshake, run_session, InstructionReader, ProtocolPlugin, SessionConfig, SessionError,
    SessionInput, HANDSHAKE_TIMEOUT,
};
use guac_testkit::SimClient;
use openh264::formats::YUVSource as _;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::duplex;
use tokio::sync::mpsc;

/// The fixture process and its temp directory (ready/auth/frames files).
struct Fixture {
    child: std::process::Child,
    directory: tempfile::TempDir,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn fixture_binary() -> Option<std::path::PathBuf> {
    if let Some(path) = std::env::var_os("CRACAMOLE_RDP_FIXTURE") {
        return Some(std::path::PathBuf::from(path));
    }
    let default = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/rdp-fixture/target/debug/cracamole-rdp-fixture");
    default.exists().then_some(default)
}

/// Spawns the fixture in `nla-frames` mode (NLA auth + a bitmap every 50ms)
/// and waits for its `ready` file (`port\nfingerprint\n`).
async fn start_fixture(binary: std::path::PathBuf) -> Fixture {
    let directory = tempfile::tempdir().unwrap();
    let child = std::process::Command::new(binary)
        .arg(directory.path())
        .arg("nla-frames")
        .spawn()
        .expect("fixture spawns");
    let fixture = Fixture { child, directory };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(text) = std::fs::read_to_string(fixture.directory.path().join("ready")) {
            assert!(text.lines().count() >= 2, "ready file malformed: {text:?}");
            return fixture;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "fixture did not become ready"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn ready_parts(fixture: &Fixture) -> (String, String) {
    let text = std::fs::read_to_string(fixture.directory.path().join("ready")).unwrap();
    let mut lines = text.lines();
    (
        lines.next().unwrap().to_string(),
        lines.next().unwrap().to_string(),
    )
}

/// Runs a real RDP session over an in-memory pipe with an explicit media
/// channel, mirroring how the web layer's `BackendLink::Memory` wires
/// `serve_streams`: pipe end + peer label + optional media sender.
///
/// The returned [`Fixture`] must be kept alive by the caller until the
/// session is done; dropping it kills the server process.
async fn rdp_session(
    binary: std::path::PathBuf,
    webrtc: bool,
    media: Option<mpsc::Sender<Bytes>>,
) -> (
    SimClient,
    tokio::task::JoinHandle<Result<(), SessionError>>,
    Fixture,
) {
    let fixture = start_fixture(binary).await;
    let (port, pin) = ready_parts(&fixture);

    let (c, s) = duplex(512 * 1024);
    let plugin = Arc::new(proto_rdp::RdpPlugin);
    let server = tokio::spawn(async move {
        let (r, mut w) = tokio::io::split(s);
        let mut reader = InstructionReader::new(r);
        let sel = match reader.read().await?.ok_or(SessionError::Closed)? {
            SessionInput::Instruction(i) => i,
            SessionInput::Binary(_) => panic!("binary frame before select"),
        };
        assert_eq!(sel.opcode, "select");
        let hs = handshake(
            &mut reader,
            &mut w,
            plugin.arg_names(),
            "$rdp-video",
            HANDSHAKE_TIMEOUT,
        )
        .await?;
        run_session(reader, w, hs, plugin, SessionConfig::default(), media).await
    });

    let mut client = SimClient::new(c);
    client.timeout = Duration::from_secs(30);
    client.webrtc = webrtc;
    let values = [
        ("hostname", "127.0.0.1"),
        ("port", port.as_str()),
        ("security", "nla"),
        ("server-cert-sha256", pin.as_str()),
        ("username", "fixture"),
        ("password", "fixture-secret"),
    ];
    client.handshake("rdp", &values, 320, 240).await;
    (client, server, fixture)
}

fn contains_start_code(data: &[u8]) -> bool {
    data.windows(4).any(|w| w == [0, 0, 0, 1]) || data.windows(3).any(|w| w == [0, 0, 1])
}

async fn recv_media(media_rx: &mut mpsc::Receiver<Bytes>, timeout: Duration, what: &str) -> Bytes {
    tokio::time::timeout(timeout, media_rx.recv())
        .await
        .unwrap_or_else(|_| panic!("no media frame received ({what})"))
        .unwrap_or_else(|| panic!("media channel closed before a frame arrived ({what})"))
}

/// The client negotiated `webrtc` and the session carries a media channel:
/// the decoded RDP desktop must arrive as H.264 Annex-B access units, and
/// the classic Guacamole image instructions must stay silent.
#[tokio::test]
async fn rdp_desktop_reaches_the_media_channel_as_h264() {
    let Some(binary) = fixture_binary() else {
        eprintln!("skip: rdp-fixture binary not found (build tests/rdp-fixture or set CRACAMOLE_RDP_FIXTURE)");
        return;
    };
    let (media_tx, mut media_rx) = mpsc::channel(16);
    let (mut client, server, _fixture) = rdp_session(binary, true, Some(media_tx)).await;

    // The fixture pushes a bitmap every 50ms. The first access unit may be
    // the initial blank desktop (the loop starts dirty before any bitmap is
    // decoded), so sample several units and require that at least one
    // decodes to the fixture's screen — that proves the encoder is running
    // continuously (keyframe then P-frames), not a one-shot.
    let mut decoder = openh264::decoder::Decoder::new().expect("decoder builds");
    let mut decoded = 0usize;
    let mut saw_screen = false;
    for index in 0..6 {
        let au = recv_media(
            &mut media_rx,
            if index == 0 {
                Duration::from_secs(30)
            } else {
                Duration::from_secs(10)
            },
            &format!("access unit {index}"),
        )
        .await;
        assert!(
            contains_start_code(&au),
            "access unit {index} has no Annex-B start code"
        );
        if let Some(image) = decoder.decode(&au).expect("decode succeeds") {
            decoded += 1;
            assert_eq!(image.dimensions(), (320, 240));
            let (stride, _, _) = image.strides();
            let y = image.y();
            // The fixture's bitmap is a solid reddish screen (BGR
            // 0x19/0x71/0xd2), so the decoded luma is clearly non-black;
            // the initial blank desktop is not.
            let center = y[120 * stride + 160] as i32;
            if center > 60 {
                saw_screen = true;
            }
        }
    }
    assert!(decoded > 0, "decoder produced no frames");
    assert!(
        saw_screen,
        "no access unit decoded to the fixture's screen (all blank?)"
    );

    // The webrtc path must not emit Guacamole image instructions: drain the
    // text channel briefly and assert no `img` shows up.
    let mut saw_img = false;
    while let Some(ins) = client.recv_within(Duration::from_millis(300)).await {
        if ins.opcode == "img" {
            saw_img = true;
        }
    }
    assert!(
        !saw_img,
        "webrtc path must not fall back to image instructions"
    );

    client
        .send(guac_protocol::Instruction::new(
            "disconnect",
            Vec::<String>::new(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), server)
        .await
        .expect("session task did not finish")
        .expect("session task panicked")
        .expect("session ended with an error");
}

/// The WebRTC media path never flushes the classic display, so `sync`
/// instructions come only from the initial sync right after establishment
/// and the 5 s heartbeat. The Guacamole client stays in WAITING until the
/// first `sync`, and the browser only starts its WebRTC attempt from
/// CONNECTED — a late first sync delays the first screen by seconds (a real
/// deployment measured ~5.2 s before the fix). The first instruction after
/// the handshake must therefore be `sync` well within the heartbeat interval.
#[tokio::test]
async fn webrtc_path_sends_an_initial_sync_before_the_heartbeat() {
    let Some(binary) = fixture_binary() else {
        eprintln!("skip: rdp-fixture binary not found (build tests/rdp-fixture or set CRACAMOLE_RDP_FIXTURE)");
        return;
    };
    let (media_tx, _media_rx) = mpsc::channel(16);
    let (mut client, server, _fixture) = rdp_session(binary, true, Some(media_tx)).await;

    let first = tokio::time::timeout(Duration::from_secs(2), client.recv())
        .await
        .unwrap_or_else(|_| {
            panic!("no instruction within 2 s — the initial sync never arrived (heartbeat is 5 s)")
        })
        .expect("session closed before the initial sync");
    assert_eq!(
        first.opcode, "sync",
        "the first instruction was not the initial sync"
    );

    client
        .send(guac_protocol::Instruction::new(
            "disconnect",
            Vec::<String>::new(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), server)
        .await
        .expect("session task did not finish")
        .expect("session task panicked")
        .expect("session ended with an error");
}

/// Without the `webrtc` handshake instruction the classic display path must
/// stay in charge: image instructions flow and the media channel stays
/// empty — a `?webrtc=1` client never gets a black screen, and a non-webrtc
/// client never gets H.264 it cannot use.
#[tokio::test]
async fn rdp_desktop_stays_on_the_classic_path_without_webrtc() {
    let Some(binary) = fixture_binary() else {
        eprintln!("skip: rdp-fixture binary not found (build tests/rdp-fixture or set CRACAMOLE_RDP_FIXTURE)");
        return;
    };
    let (media_tx, mut media_rx) = mpsc::channel(16);
    let (mut client, server, _fixture) = rdp_session(binary, false, Some(media_tx)).await;

    // The fixture's first bitmap must reach the client as a text `img`.
    let first = client.expect("img").await;
    assert!(
        !first.args.is_empty(),
        "img instruction must carry encoded image data"
    );

    // The media channel must stay empty: give the plugin a moment to (not)
    // encode anything.
    let quiet = tokio::time::timeout(Duration::from_millis(500), media_rx.recv()).await;
    assert!(
        quiet.is_err(),
        "no media frame may be sent without the webrtc capability"
    );

    client
        .send(guac_protocol::Instruction::new(
            "disconnect",
            Vec::<String>::new(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), server)
        .await
        .expect("session task did not finish")
        .expect("session task panicked")
        .expect("session ended with an error");
}
