//! Cancellation regression for the RDP media path (feature `test-util`).
//!
//! The session's video branch used to await the encode + media handoff
//! inside the outer `tokio::select!` handler: once the branch's future
//! completed, the outer select stopped polling its other branches —
//! including `cancelled` — so an encoder whose response is delayed (the
//! hardware path's bounded budgets: 3 s startup, 2 s per frame) held the
//! session past a cancel, and the loop could queue another frame on the
//! same (wedged) encoder.
//!
//! This test wires a deliberately delayed encoder through the
//! `video_factory_test` seam and proves the two properties the review
//! asked for:
//!
//! 1. when the worker response is delayed, session cancellation ends the
//!    session promptly (the wait is interrupted, not ridden out);
//! 2. after cancellation no second frame is queued on the same encoder.
//!
//! The fixture binary lives in its own workspace (its own Cargo.lock);
//! build it once with:
//!
//! ```sh
//! cargo build --manifest-path tests/rdp-fixture/Cargo.toml
//! ```
//!
//! or point `CRACAMOLE_RDP_FIXTURE` at an existing binary. When neither
//! is available the test skips with a note, mirroring
//! `rdp_video_cases.rs`. Run with:
//!
//! ```sh
//! cargo test -p proto-rdp --features test-util
//! ```

#![cfg(feature = "test-util")]

use bytes::Bytes;
use guac_session::{
    handshake, run_session, InstructionReader, ProtocolPlugin, SessionConfig, SessionError,
    SessionInput, HANDSHAKE_TIMEOUT,
};
use guac_testkit::SimClient;
use proto_media::{EncodedFrame, MediaError, VideoEncoder};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::duplex;
use tokio::sync::mpsc;

/// How many times the session queued a frame at the encoder.
static ENCODE_CALLS: AtomicUsize = AtomicUsize::new(0);

/// An encoder whose response never arrives within any budget: it counts
/// the call, then sleeps far past every hardware timeout. The session
/// must cancel this wait — not ride it out — and must not queue another
/// frame on it.
struct DelayedEncoder {
    dimensions: (u32, u32),
}

impl VideoEncoder for DelayedEncoder {
    fn encode_async<'a>(
        &'a mut self,
        _rgba: &'a [u8],
        _force_keyframe: bool,
    ) -> Pin<Box<dyn Future<Output = Result<EncodedFrame, MediaError>> + Send + 'a>> {
        ENCODE_CALLS.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            unreachable!("the delayed response completes only if cancellation is broken")
        })
    }

    fn dimensions(&self) -> (u32, u32) {
        self.dimensions
    }
}

fn delayed_factory(width: u32, height: u32) -> Option<Box<dyn VideoEncoder>> {
    Some(Box::new(DelayedEncoder {
        dimensions: (width, height),
    }))
}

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
/// channel (same harness shape as `rdp_video_cases.rs`).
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
            "$rdp-cancel",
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

/// Session cancellation must interrupt a delayed encoder response: the
/// session exits promptly after the disconnect, and the delayed encoder
/// is never handed a second frame.
#[tokio::test]
async fn session_exits_when_the_encoder_response_is_delayed() {
    let Some(binary) = fixture_binary() else {
        eprintln!("skip: rdp-fixture binary not found (build tests/rdp-fixture or set CRACAMOLE_RDP_FIXTURE)");
        return;
    };
    proto_rdp::video_factory_test::set(delayed_factory);
    let (media_tx, _media_rx) = mpsc::channel(16);
    let (mut client, server, _fixture) = rdp_session(binary, true, Some(media_tx)).await;

    // The loop starts dirty: the first due frame builds the pipeline and
    // queues it at the delayed encoder, which then sleeps 60 s — past
    // every hardware budget. Wait for the call to be counted.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if ENCODE_CALLS.load(Ordering::SeqCst) >= 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the session never queued a frame at the encoder"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Cancellation must interrupt the media wait: disconnect, then the
    // session task must finish promptly — far inside the 60 s delay.
    client
        .send(guac_protocol::Instruction::new(
            "disconnect",
            Vec::<String>::new(),
        ))
        .await
        .unwrap();
    let started = tokio::time::Instant::now();
    let outcome = tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("session did not exit after cancellation (media wait not cancellable?)");
    outcome
        .expect("session task panicked")
        .expect("session ended with an error");
    let elapsed = started.elapsed();

    // No second frame may be queued on the same encoder: the session
    // exited instead of re-entering the video branch.
    assert_eq!(
        ENCODE_CALLS.load(Ordering::SeqCst),
        1,
        "a second frame was queued on the delayed encoder"
    );
    // Sanity: the exit was prompt (the delay alone is 60 s).
    assert!(
        elapsed < Duration::from_secs(10),
        "session exit took {elapsed:?} — the delayed wait was not interrupted"
    );
}
