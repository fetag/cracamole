use bytes::Bytes;
use guac_session::*;
use guac_testkit::SimClient;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::duplex;
use tokio::sync::mpsc;

const ARGS: &[&str] = &["hostname", "port"];

/// Plugin whose behaviour is chosen by a closure-free enum, to keep tests readable.
#[derive(Clone, Copy)]
enum Mode {
    /// Echo mouse events as `nop` instructions with x,y; end on Key 0xFFFF.
    Echo,
    /// Send `count` large instructions as fast as allowed, then finish.
    Flood(usize),
    /// Return an error immediately.
    Fail,
    /// Panic immediately.
    Panic,
    /// Ignore cancellation forever.
    Stubborn,
    /// Send a sync and wait for client ack.
    SyncWait,
    /// Report received params and clipboard as `log` instructions.
    Report,
    /// Paint a known pattern and flush it through the session's channel
    /// picker: binary frames for a client that announced `binary`, text
    /// `size`/`img`/`blob`/`end` for everyone else.
    Frames,
    /// Paint a per-row pattern, flush, then scroll up two rows (a pure
    /// intra-framebuffer move) and flush again: the move must reach the
    /// client as a single `copy` instruction on either channel.
    Scroll,
    /// Report the negotiated capabilities and the media-channel state as a
    /// `caps` instruction, then deliver two media frames (a no-op when the
    /// session has no media channel) with a `sent` text marker for each.
    Caps,
}

struct TestPlugin {
    mode: Mode,
    started: Arc<AtomicUsize>,
    finished: Arc<AtomicUsize>,
}

impl ProtocolPlugin for TestPlugin {
    fn name(&self) -> &'static str {
        "test"
    }
    fn arg_names(&self) -> &'static [&'static str] {
        ARGS
    }
    fn run(&self, mut ctx: SessionCtx, params: Params) -> BoxFuture<Result<(), SessionError>> {
        let mode = self.mode;
        let started = self.started.clone();
        let finished = self.finished.clone();
        Box::pin(async move {
            started.fetch_add(1, Ordering::SeqCst);
            let r = match mode {
                Mode::Echo => {
                    while let Some(ev) = ctx.events.recv().await {
                        match ev {
                            InputEvent::Mouse { x, y, .. } => {
                                ctx.tx
                                    .send(Instruction::new("nop", [x.to_string(), y.to_string()]))
                                    .await?
                            }
                            InputEvent::Key { keysym: 0xFFFF, .. } => break,
                            InputEvent::Resize { width, height } => {
                                ctx.tx
                                    .send(Instruction::new(
                                        "size",
                                        ["0".to_string(), width.to_string(), height.to_string()],
                                    ))
                                    .await?
                            }
                            _ => {}
                        }
                    }
                    Ok(())
                }
                Mode::Flood(n) => {
                    let blob = "A".repeat(4000);
                    for _ in 0..n {
                        ctx.tx.send(Instruction::new("blob", ["1", &blob])).await?;
                    }
                    Ok(())
                }
                Mode::Fail => Err(SessionError::plugin(
                    Status::UpstreamUnavailable,
                    "backend down",
                )),
                Mode::Panic => panic!("boom"),
                Mode::Stubborn => {
                    std::future::pending::<()>().await;
                    Ok(())
                }
                Mode::SyncWait => {
                    ctx.tx.sync().await?;
                    ctx.tx.wait_lag(0).await?;
                    ctx.tx.send(Instruction::new("nop", ["acked"])).await?;
                    ctx.tx.cancelled().await;
                    Ok(())
                }
                Mode::Report => {
                    ctx.tx
                        .send(Instruction::new(
                            "log",
                            [format!(
                                "host={} port={} empty={:?} w={}",
                                params.get("hostname").unwrap_or("-"),
                                params.get("port").unwrap_or("-"),
                                params.get("nothing"),
                                ctx.tx.caps().optimal_width
                            )],
                        ))
                        .await?;
                    while let Some(ev) = ctx.events.recv().await {
                        if let InputEvent::Clipboard(s) = ev {
                            ctx.tx
                                .send(Instruction::new("log", [format!("clip={s}")]))
                                .await?;
                        }
                    }
                    Ok(())
                }
                Mode::Frames => {
                    let mut display = guac_display::Display::new(64, 32);
                    display.fill_rect(
                        guac_display::Rect::new(0, 0, 64, 32),
                        [0x10, 0x20, 0x30, 0xFF],
                    );
                    assert!(ctx.tx.flush_display(&mut display).await?);
                    ctx.tx.sync().await?;
                    // Stay alive until the client disconnects.
                    ctx.tx.cancelled().await;
                    Ok(())
                }
                Mode::Scroll => {
                    let mut display = guac_display::Display::new(64, 32);
                    for y in 0..32u32 {
                        display.fill_rect(
                            guac_display::Rect::new(0, y as i32, 64, 1),
                            [0x10, 0x20 + y as u8, 0x30, 0xFF],
                        );
                    }
                    assert!(ctx.tx.flush_display(&mut display).await?);
                    // Scroll up by two rows: source rows 2..31 land at rows
                    // 0..29; rows 30..31 keep their colours.
                    display.copy_rect(guac_display::Rect::new(0, 2, 64, 30), 0, 0);
                    assert!(ctx.tx.flush_display(&mut display).await?);
                    ctx.tx.sync().await?;
                    ctx.tx.cancelled().await;
                    Ok(())
                }
                Mode::Caps => {
                    let caps = ctx.tx.caps();
                    ctx.tx
                        .send(Instruction::new(
                            "caps",
                            [
                                format!("webrtc={}", caps.webrtc),
                                format!("binary={}", caps.binary_frames),
                                format!("media={}", ctx.tx.has_media()),
                            ],
                        ))
                        .await?;
                    // One media frame plus a text marker each: with a channel
                    // the bytes must arrive at the receiver in order; without
                    // one the calls are no-ops that must not fail the session.
                    for i in 0..2u8 {
                        ctx.tx.send_media(Bytes::from(vec![b'M', i])).await?;
                        ctx.tx
                            .send(Instruction::new("sent", [i.to_string()]))
                            .await?;
                    }
                    while ctx.events.recv().await.is_some() {}
                    Ok(())
                }
            };
            finished.fetch_add(1, Ordering::SeqCst);
            r
        })
    }
}

struct Harness {
    client: SimClient,
    started: Arc<AtomicUsize>,
    finished: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<Result<(), SessionError>>,
}

fn quick_cfg() -> SessionConfig {
    SessionConfig {
        shutdown_grace: Duration::from_millis(200),
        ..Default::default()
    }
}

/// Server side performs: read `select`, handshake, run_session.
fn start(mode: Mode, buf: usize, cfg: SessionConfig) -> Harness {
    start_media(mode, buf, cfg, None)
}

/// Same as [`start`] but with an explicit H.264 media channel (Phase 3
/// Stage 0c): `Some(sender)` hands the plugin a working channel, `None`
/// keeps the display-only path.
fn start_media(
    mode: Mode,
    buf: usize,
    cfg: SessionConfig,
    media: Option<mpsc::Sender<Bytes>>,
) -> Harness {
    let (c, s) = duplex(buf);
    let started = Arc::new(AtomicUsize::new(0));
    let finished = Arc::new(AtomicUsize::new(0));
    let plugin: Arc<dyn ProtocolPlugin> = Arc::new(TestPlugin {
        mode,
        started: started.clone(),
        finished: finished.clone(),
    });
    let server = tokio::spawn(async move {
        let (r, mut w) = tokio::io::split(s);
        let mut reader = InstructionReader::new(r);
        let sel = match reader.read().await?.ok_or(SessionError::Closed)? {
            guac_session::SessionInput::Instruction(i) => i,
            guac_session::SessionInput::Binary(_) => panic!("binary frame before select"),
        };
        assert_eq!(sel.opcode, "select");
        let hs = handshake(
            &mut reader,
            &mut w,
            plugin.arg_names(),
            "$test-id",
            HANDSHAKE_TIMEOUT,
        )
        .await?;
        run_session(reader, w, hs, plugin, cfg, media).await
    });
    Harness {
        client: SimClient::new(c),
        started,
        finished,
        server,
    }
}

// ---- HS: handshake ----

#[tokio::test]
async fn hs_01_normal_handshake() {
    let mut h = start(Mode::Echo, 65536, quick_cfg());
    let out = h
        .client
        .handshake("test", &[("hostname", "h")], 800, 600)
        .await;
    assert_eq!(out.args, vec!["VERSION_1_5_0", "hostname", "port"]);
    assert_eq!(out.connection_id, "$test-id");
}

#[tokio::test]
async fn hs_03_optional_instructions_omitted() {
    let mut h = start(Mode::Report, 65536, quick_cfg());
    h.client
        .send(Instruction::new("select", ["test"]))
        .await
        .unwrap();
    let args = h.client.expect("args").await.args;
    assert_eq!(args.len(), 3);
    // straight to connect with no size/audio/...
    h.client
        .send(Instruction::new(
            "connect",
            ["VERSION_1_5_0", "host1", "22"],
        ))
        .await
        .unwrap();
    h.client.expect("ready").await;
    let log = h.client.expect("log").await;
    // defaults: 1024x768
    assert_eq!(log.args[0], "host=host1 port=22 empty=None w=1024");
}

#[tokio::test]
async fn hs_04_empty_value_is_unset() {
    let mut h = start(Mode::Report, 65536, quick_cfg());
    h.client
        .handshake("test", &[("hostname", "h"), ("port", "")], 640, 480)
        .await;
    let log = h.client.expect("log").await;
    assert_eq!(log.args[0], "host=h port=- empty=None w=640");
}

#[tokio::test]
async fn hs_05_wrong_connect_value_count_closes() {
    let mut h = start(Mode::Echo, 65536, quick_cfg());
    h.client
        .send(Instruction::new("select", ["test"]))
        .await
        .unwrap();
    h.client.expect("args").await;
    h.client
        .send(Instruction::new("connect", ["VERSION_1_5_0", "only-one"]))
        .await
        .unwrap();
    let r = h.server.await.unwrap();
    assert!(matches!(r, Err(SessionError::Handshake(_))));
    assert_eq!(h.started.load(Ordering::SeqCst), 0, "plugin must not start");
}

#[tokio::test(start_paused = true)]
async fn hs_08_handshake_timeout() {
    let mut h = start(Mode::Echo, 65536, quick_cfg());
    h.client
        .send(Instruction::new("select", ["test"]))
        .await
        .unwrap();
    h.client.expect("args").await;
    // never send connect; paused time auto-advances past 15 s
    let r = h.server.await.unwrap();
    assert!(matches!(r, Err(SessionError::Timeout)));
}

#[tokio::test]
async fn hs_09_garbage_during_handshake() {
    let mut h = start(Mode::Echo, 65536, quick_cfg());
    h.client
        .send(Instruction::new("select", ["test"]))
        .await
        .unwrap();
    h.client.expect("args").await;
    h.client.send_raw(b"x.garbage").await.unwrap();
    let r = h.server.await.unwrap();
    assert!(matches!(r, Err(SessionError::Protocol(_))));
}

#[tokio::test]
async fn hs_07_disconnect_after_select() {
    let mut h = start(Mode::Echo, 65536, quick_cfg());
    h.client
        .send(Instruction::new("select", ["test"]))
        .await
        .unwrap();
    h.client.expect("args").await;
    drop(h.client);
    let r = h.server.await.unwrap();
    assert!(matches!(r, Err(SessionError::Closed)));
}

#[tokio::test]
async fn hs_11_version_negotiated_to_min() {
    let (c, s) = duplex(4096);
    let server = tokio::spawn(async move {
        let (r, mut w) = tokio::io::split(s);
        let mut reader = InstructionReader::new(r);
        reader.read().await.unwrap();
        handshake(&mut reader, &mut w, ARGS, "$x", HANDSHAKE_TIMEOUT).await
    });
    let mut cl = SimClient::new(c);
    cl.send(Instruction::new("select", ["test"])).await.unwrap();
    cl.expect("args").await;
    cl.send(Instruction::new("connect", ["VERSION_1_1_0", "a", "b"]))
        .await
        .unwrap();
    cl.expect("ready").await;
    let hs = server.await.unwrap().unwrap();
    assert_eq!(hs.version, guac_protocol::ProtocolVersion::V1_1_0);
}

// ---- IN: input ----

#[tokio::test]
async fn in_mouse_key_resize_dispatch() {
    let mut h = start(Mode::Echo, 65536, quick_cfg());
    h.client.handshake("test", &[], 800, 600).await;
    h.client
        .send(Instruction::new("mouse", ["10", "20", "1"]))
        .await
        .unwrap();
    assert_eq!(h.client.expect("nop").await.args, vec!["10", "20"]);
    h.client
        .send(Instruction::new("size", ["1280", "720"]))
        .await
        .unwrap();
    assert_eq!(h.client.expect("size").await.args, vec!["0", "1280", "720"]);
}

#[tokio::test]
async fn in_malformed_input_ignored_not_fatal() {
    let mut h = start(Mode::Echo, 65536, quick_cfg());
    h.client.handshake("test", &[], 800, 600).await;
    h.client
        .send(Instruction::new("mouse", ["only-one"]))
        .await
        .unwrap();
    h.client
        .send(Instruction::new("mouse", ["abc", "def", "ghi"]))
        .await
        .unwrap();
    h.client
        .send(Instruction::new("totally-unknown", ["x"]))
        .await
        .unwrap();
    h.client
        .send(Instruction::new("mouse", ["1", "2", "0"]))
        .await
        .unwrap();
    assert_eq!(h.client.expect("nop").await.args, vec!["1", "2"]);
}

#[tokio::test]
async fn in_clipboard_stream_assembled_and_acked() {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD;
    let mut h = start(Mode::Report, 65536, quick_cfg());
    h.client.handshake("test", &[], 800, 600).await;
    h.client.expect("log").await;
    h.client
        .send(Instruction::new("clipboard", ["3", "text/plain"]))
        .await
        .unwrap();
    h.client
        .send(Instruction::new(
            "blob",
            ["3".to_string(), b64.encode("hello ")],
        ))
        .await
        .unwrap();
    h.client
        .send(Instruction::new(
            "blob",
            ["3".to_string(), b64.encode("世界")],
        ))
        .await
        .unwrap();
    h.client.send(Instruction::new("end", ["3"])).await.unwrap();
    assert_eq!(h.client.expect("log").await.args[0], "clip=hello 世界");
    let acks: Vec<_> = h.client.log.iter().filter(|i| i.opcode == "ack").collect();
    assert!(acks.len() >= 3);
    assert_eq!(acks[0].args, vec!["3", "OK", "0"]);
}

#[tokio::test]
async fn in_clipboard_over_limit_is_rejected_without_pasting_a_prefix() {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD;
    let cfg = SessionConfig {
        max_clipboard: 8,
        ..quick_cfg()
    };
    let mut h = start(Mode::Report, 65536, cfg);
    h.client.handshake("test", &[], 800, 600).await;
    h.client.expect("log").await;
    h.client
        .send(Instruction::new("clipboard", ["1", "text/plain"]))
        .await
        .unwrap();
    h.client
        .send(Instruction::new(
            "blob",
            ["1".to_string(), b64.encode("12345")],
        ))
        .await
        .unwrap();
    h.client
        .send(Instruction::new(
            "blob",
            ["1".to_string(), b64.encode("67890")],
        ))
        .await
        .unwrap();
    h.client.send(Instruction::new("end", ["1"])).await.unwrap();
    assert_eq!(
        h.client.expect("error").await.args[1],
        Status::ClientOverrun.code().to_string()
    );
    h.client.expect("disconnect").await;
    assert!(!h
        .client
        .log
        .iter()
        .any(|i| i.opcode == "log" && i.args[0].starts_with("clip=")));
}

#[tokio::test]
async fn in_clipboard_aggregate_and_stream_count_limits_are_enforced() {
    use base64::Engine;
    for aggregate in [true, false] {
        let mut h = start(
            Mode::Report,
            65536,
            SessionConfig {
                max_clipboard: 8,
                ..quick_cfg()
            },
        );
        h.client.handshake("test", &[], 800, 600).await;
        h.client.expect("log").await;
        for n in 0..if aggregate { 2 } else { 5 } {
            let id = n.to_string();
            h.client
                .send(Instruction::new("clipboard", [&id, "text/plain"]))
                .await
                .unwrap();
            if aggregate {
                h.client
                    .send(Instruction::new(
                        "blob",
                        [
                            id,
                            base64::engine::general_purpose::STANDARD.encode("12345"),
                        ],
                    ))
                    .await
                    .unwrap();
            }
        }
        assert_eq!(
            h.client.expect("error").await.args[1],
            Status::ClientOverrun.code().to_string()
        );
        h.client.expect("disconnect").await;
    }
}

#[tokio::test(start_paused = true)]
async fn in_clipboard_idle_stream_expires_without_more_input() {
    let mut h = start(Mode::Report, 65536, quick_cfg());
    h.client.handshake("test", &[], 800, 600).await;
    h.client.expect("log").await;
    h.client
        .send(Instruction::new("clipboard", ["1", "text/plain"]))
        .await
        .unwrap();
    h.client.expect("ack").await;
    tokio::time::advance(Duration::from_secs(16)).await;
    assert_eq!(
        h.client.expect("error").await.args[1],
        Status::ClientTimeout.code().to_string()
    );
    h.client.expect("disconnect").await;
}

// ---- end-of-session semantics ----

#[tokio::test]
async fn disconnect_from_client_ends_cleanly_and_cancels_plugin() {
    let mut h = start(Mode::SyncWait, 65536, quick_cfg());
    h.client.handshake("test", &[], 800, 600).await;
    h.client
        .send(Instruction::new("disconnect", Vec::<String>::new()))
        .await
        .unwrap();
    let r = h.server.await.unwrap();
    assert!(r.is_ok());
    assert_eq!(
        h.finished.load(Ordering::SeqCst),
        0,
        "SyncWait never finishes normally; it was cancelled"
    );
}

#[tokio::test]
async fn plugin_clean_exit_sends_disconnect() {
    let mut h = start(Mode::Flood(0), 65536, quick_cfg());
    h.client.handshake("test", &[], 800, 600).await;
    let d = h.client.expect("disconnect").await;
    assert!(d.args.is_empty());
    assert!(h.server.await.unwrap().is_ok());
}

// ---- FT: fault injection ----

#[tokio::test]
async fn ft_03_plugin_error_reaches_client_with_status() {
    let mut h = start(Mode::Fail, 65536, quick_cfg());
    h.client.handshake("test", &[], 800, 600).await;
    let e = h.client.expect("error").await;
    assert_eq!(e.args, vec!["Aborted. See logs.", "520"]); // 0x0208; details only in the server log
    h.client.expect("disconnect").await;
    assert!(matches!(
        h.server.await.unwrap(),
        Err(SessionError::Plugin { .. })
    ));
}

#[tokio::test]
async fn ft_05_plugin_panic_is_contained() {
    let mut h = start(Mode::Panic, 65536, quick_cfg());
    h.client.handshake("test", &[], 800, 600).await;
    let e = h.client.expect("error").await;
    assert_eq!(e.args[1], "512"); // SERVER_ERROR 0x0200
    assert!(
        !e.args[0].contains("boom"),
        "internal panic text must not leak to client"
    );

    // A second, independent session still works.
    let mut h2 = start(Mode::Echo, 65536, quick_cfg());
    h2.client.handshake("test", &[], 800, 600).await;
    h2.client
        .send(Instruction::new("mouse", ["5", "6", "0"]))
        .await
        .unwrap();
    assert_eq!(h2.client.expect("nop").await.args, vec!["5", "6"]);
}

#[tokio::test]
async fn ft_07_stubborn_plugin_is_aborted_after_grace() {
    let mut h = start(Mode::Stubborn, 65536, quick_cfg());
    h.client.handshake("test", &[], 800, 600).await;
    drop(h.client); // client vanishes
    let r = tokio::time::timeout(Duration::from_secs(3), h.server).await;
    assert!(
        r.is_ok(),
        "session must end despite a plugin ignoring cancellation"
    );
}

#[tokio::test]
async fn ft_08_client_disconnect_does_not_retry() {
    let mut h = start(Mode::Echo, 65536, quick_cfg());
    h.client.handshake("test", &[], 800, 600).await;
    h.client
        .send(Instruction::new("disconnect", Vec::<String>::new()))
        .await
        .unwrap();
    h.server.await.unwrap().unwrap();
    assert_eq!(
        h.started.load(Ordering::SeqCst),
        1,
        "plugin started exactly once"
    );
}

#[tokio::test]
async fn ft_protocol_violation_after_ready_reports_error() {
    let mut h = start(Mode::Echo, 65536, quick_cfg());
    h.client.handshake("test", &[], 800, 600).await;
    h.client.send_raw(b"zzz").await.unwrap();
    let e = h.client.expect("error").await;
    assert_eq!(e.args[1], "768"); // CLIENT_BAD_REQUEST 0x0300
    assert!(matches!(
        h.server.await.unwrap(),
        Err(SessionError::Protocol(_))
    ));
}

#[tokio::test]
async fn ft_09_many_concurrent_sessions_leave_no_tasks() {
    let mut hs = vec![];
    for _ in 0..50 {
        let mut h = start(Mode::Echo, 65536, quick_cfg());
        h.client.handshake("test", &[], 800, 600).await;
        hs.push(h);
    }
    for h in &mut hs {
        h.client
            .send(Instruction::new("mouse", ["1", "1", "0"]))
            .await
            .unwrap();
        h.client.expect("nop").await;
        h.client
            .send(Instruction::new("disconnect", Vec::<String>::new()))
            .await
            .unwrap();
    }
    for h in hs {
        assert!(h.server.await.unwrap().is_ok());
    }
}

// ---- BP: backpressure ----

#[tokio::test]
async fn bp_01_slow_client_bounds_server_queue() {
    // Tiny pipe + client that never reads: the plugin must block, not buffer unboundedly.
    let cfg = SessionConfig {
        out_queue: 8,
        ..quick_cfg()
    };
    let mut h = start(Mode::Flood(1_000_000), 1024, cfg);
    h.client.handshake("test", &[], 800, 600).await;
    // do not read; give the server time to run into the bounds
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        h.finished.load(Ordering::SeqCst),
        0,
        "plugin must still be blocked by backpressure"
    );
    // client disconnects: everything unwinds
    h.client
        .send(Instruction::new("disconnect", Vec::<String>::new()))
        .await
        .ok();
    drop(h.client);
    let r = tokio::time::timeout(Duration::from_secs(3), h.server).await;
    assert!(
        r.is_ok(),
        "blocked session must unwind on client disconnect"
    );
}

#[tokio::test]
async fn bp_02_client_resumes() {
    let cfg = SessionConfig {
        out_queue: 8,
        ..quick_cfg()
    };
    let mut h = start(Mode::Flood(200), 1024, cfg);
    h.client.handshake("test", &[], 800, 600).await;
    let mut n = 0;
    while let Some(i) = h.client.recv().await {
        if i.opcode == "blob" {
            n += 1;
        }
        if i.opcode == "disconnect" {
            break;
        }
    }
    assert_eq!(n, 200);
}

#[tokio::test]
async fn bp_04_sync_lag_waits_for_client_reply() {
    let mut h = start(Mode::SyncWait, 65536, quick_cfg());
    h.client.handshake("test", &[], 800, 600).await;
    let sync = h.client.expect("sync").await;
    // Not acknowledged yet: plugin must not have proceeded.
    assert!(h
        .client
        .recv_within(Duration::from_millis(200))
        .await
        .is_none());
    h.client
        .send(Instruction::new("sync", [sync.args[0].clone()]))
        .await
        .unwrap();
    assert_eq!(h.client.expect("nop").await.args, vec!["acked"]);
}

// ---- BIN: binary frame channel ----

#[tokio::test]
async fn bin_01_binary_client_receives_frames_not_text_blobs() {
    let mut h = start(Mode::Frames, 65536, quick_cfg());
    h.client.binary = true;
    h.client.handshake("test", &[], 64, 32).await;
    // The size instruction stays textual even for a binary client.
    let size = h.client.expect("size").await;
    assert_eq!(size.args, vec!["0", "64", "32"]);
    // Waiting for sync pops the frame off the wire and records it.
    let sync = h.client.expect("sync").await;
    // The band arrived as one binary frame, not img/blob/end.
    let frames = h.client.drain_frames();
    assert_eq!(frames.len(), 1);
    let frame = &frames[0];
    assert_eq!(frame.x, 0);
    assert_eq!(frame.y, 0);
    assert_eq!(frame.mime, guac_protocol::Mime::Png);
    // A PNG signature: raw encoded bytes, no base64 anywhere.
    assert_eq!(&frame.data[..4], &[0x89, b'P', b'N', b'G']);
    // No img/blob/end on the text channel for a binary client.
    assert!(h.client.log.iter().all(|i| i.opcode != "img"));
    assert!(h.client.log.iter().all(|i| i.opcode != "blob"));
    // The sync is acknowledged like any other.
    h.client
        .send(Instruction::new("sync", [sync.args[0].clone()]))
        .await
        .unwrap();
}

#[tokio::test]
async fn bin_02_text_client_keeps_the_classic_channel() {
    let mut h = start(Mode::Frames, 65536, quick_cfg());
    // client.binary defaults to false: no `binary` handshake instruction.
    h.client.handshake("test", &[], 64, 32).await;
    let ops: Vec<String> = h
        .client
        .frame()
        .await
        .iter()
        .map(|i| i.opcode.clone())
        .collect();
    assert_eq!(ops, vec!["size", "img", "blob", "end", "sync"]);
    assert!(h.client.drain_frames().is_empty());
}

#[tokio::test]
async fn bin_03_binary_frame_during_handshake_is_a_protocol_violation() {
    let (c, s) = duplex(65536);
    let server = tokio::spawn(async move {
        let (r, mut w) = tokio::io::split(s);
        let mut reader = InstructionReader::new(r);
        reader.read().await.unwrap(); // select
        handshake(&mut reader, &mut w, ARGS, "$x", HANDSHAKE_TIMEOUT).await
    });
    let mut cl = SimClient::new(c);
    cl.send(Instruction::new("select", ["test"])).await.unwrap();
    cl.expect("args").await;
    // A wire-framed binary frame in the middle of the handshake.
    let frame = guac_protocol::BinaryFrame {
        stream: 0,
        x: 0,
        y: 0,
        mime: guac_protocol::Mime::Png,
        data: vec![0x89, b'P', b'N', b'G'],
    };
    let mut wire = Vec::new();
    frame.encode_wire_into(&mut wire);
    cl.send_raw(&wire).await.unwrap();
    let r = server.await.unwrap();
    assert!(matches!(r, Err(SessionError::Handshake(_))));
}

#[tokio::test]
async fn bin_04_truncated_frame_at_eof_is_a_protocol_error() {
    let (c, s) = duplex(65536);
    let server = tokio::spawn(async move {
        let (r, _w) = tokio::io::split(s);
        let mut reader = InstructionReader::new(r);
        reader.read().await
    });
    // The client writes only the marker + length (never the payload), then
    // closes its half: the server's reader hits EOF mid-frame.
    let frame = guac_protocol::BinaryFrame {
        stream: 0,
        x: 0,
        y: 0,
        mime: guac_protocol::Mime::Png,
        data: vec![1, 2, 3, 4],
    };
    let mut wire = Vec::new();
    frame.encode_wire_into(&mut wire);
    let mut cw = c;
    tokio::io::AsyncWriteExt::write_all(&mut cw, &wire[..5])
        .await
        .unwrap();
    drop(cw);
    let r = server.await.unwrap();
    assert!(matches!(r, Err(SessionError::Protocol(_))));
}

#[tokio::test]
async fn bin_05_binary_frames_replay_through_the_testkit() {
    use guac_testkit::DisplayReplay;
    let mut h = start(Mode::Frames, 65536, quick_cfg());
    h.client.binary = true;
    h.client.handshake("test", &[], 64, 32).await;
    // The size instruction is still textual; replay it so the layer exists.
    let mut replay = DisplayReplay::new();
    let size = h.client.expect("size").await;
    replay.apply(&size);
    // Waiting for the sync pops the binary frame off the wire.
    let sync = h.client.expect("sync").await;
    let frames = h.client.drain_frames();
    assert_eq!(frames.len(), 1);
    replay.apply_frame(&frames[0]);
    // The band was a solid [0x10, 0x20, 0x30, 0xFF] fill of the whole surface.
    assert_eq!(replay.size(0), (64, 32));
    for (x, y) in [(0, 0), (32, 16), (63, 31)] {
        assert_eq!(replay.pixel(0, x, y), Some([0x10, 0x20, 0x30, 0xFF]));
    }
    assert!(
        replay.unsupported.is_empty(),
        "replay hit: {:?}",
        replay.unsupported
    );
    h.client
        .send(Instruction::new("sync", [sync.args[0].clone()]))
        .await
        .unwrap();
}

/// Assert the post-scroll framebuffer of `Mode::Scroll`: rows 0..29 hold the
/// colours of source rows 2..31, rows 30..31 were never touched.
fn assert_scrolled_pixels(replay: &guac_testkit::DisplayReplay) {
    for y in 0..30usize {
        let expected = [0x10u8, 0x22 + y as u8, 0x30, 0xFF];
        for x in [0usize, 32, 63] {
            assert_eq!(
                replay.pixel(0, x, y),
                Some(expected),
                "scrolled pixel ({x},{y})"
            );
        }
    }
    for y in [30usize, 31] {
        let expected = [0x10u8, 0x20 + y as u8, 0x30, 0xFF];
        assert_eq!(replay.pixel(0, 7, y), Some(expected), "untouched row {y}");
    }
    assert!(
        replay.unsupported.is_empty(),
        "replay hit: {:?}",
        replay.unsupported
    );
}

#[tokio::test]
async fn scroll_copy_roundtrips_through_the_text_channel() {
    use guac_testkit::DisplayReplay;
    let mut h = start(Mode::Scroll, 65536, quick_cfg());
    h.client.handshake("test", &[], 64, 32).await;
    let mut replay = DisplayReplay::new();
    let mut saw_copy = false;
    loop {
        let ins = h.client.recv().await.expect("EOF before sync");
        if ins.opcode == "sync" {
            break;
        }
        if ins.opcode == "copy" {
            saw_copy = true;
        }
        replay.apply(&ins);
    }
    assert!(
        saw_copy,
        "the scroll must be replayed as a copy instruction, got {:?}",
        h.client.log
    );
    assert_scrolled_pixels(&replay);
    h.client
        .send(Instruction::new("sync", ["0"]))
        .await
        .unwrap();
}

#[tokio::test]
async fn scroll_copy_roundtrips_through_the_binary_channel() {
    use guac_testkit::DisplayReplay;
    let mut h = start(Mode::Scroll, 65536, quick_cfg());
    h.client.binary = true;
    h.client.handshake("test", &[], 64, 32).await;
    let mut replay = DisplayReplay::new();
    let mut saw_copy = false;
    loop {
        let unit = h.client.recv_unit().await.expect("EOF before sync");
        match unit {
            guac_testkit::SessionInput::Instruction(ins) if ins.opcode == "sync" => break,
            guac_testkit::SessionInput::Instruction(ins) => {
                if ins.opcode == "copy" {
                    saw_copy = true;
                }
                replay.apply(&ins);
            }
            guac_testkit::SessionInput::Binary(frame) => replay.apply_frame(&frame),
        }
    }
    assert!(
        saw_copy,
        "a safe scroll must stay a textual copy instruction even for binary clients"
    );
    assert_scrolled_pixels(&replay);
    h.client
        .send(Instruction::new("sync", ["0"]))
        .await
        .unwrap();
}

// ---- Phase 3 Stage 0c: webrtc capability + H.264 media channel ----

#[tokio::test]
async fn caps_webrtc_negotiated_and_media_frames_delivered_in_order() {
    let (media_tx, mut media_rx) = mpsc::channel(4);
    let h = start_media(Mode::Caps, 65536, quick_cfg(), Some(media_tx));
    let mut client = h.client;
    // The `webrtc` handshake instruction opts this client into the media path.
    client.webrtc = true;
    client
        .handshake("test", &[("hostname", "h")], 800, 600)
        .await;
    let caps = client.expect("caps").await;
    assert_eq!(caps.args, ["webrtc=true", "binary=false", "media=true"]);
    // The plugin processed both media sends (text markers prove the calls
    // completed without error) ...
    assert_eq!(client.expect("sent").await.args, ["0"]);
    assert_eq!(client.expect("sent").await.args, ["1"]);
    // ... and the web-side receiver got the exact bytes, in order.
    for expected in [vec![b'M', 0u8], vec![b'M', 1u8]] {
        let got = tokio::time::timeout(Duration::from_secs(5), media_rx.recv())
            .await
            .expect("media frame timed out")
            .expect("media channel closed early");
        assert_eq!(got, expected);
    }
    client
        .send(Instruction::new("disconnect", Vec::<String>::new()))
        .await
        .unwrap();
    assert!(h.server.await.unwrap().is_ok());
}

#[tokio::test]
async fn caps_webrtc_absent_by_default_and_media_send_is_a_noop() {
    // No `webrtc` instruction and no media channel: the capability stays
    // off, and send_media must be a silent no-op that keeps the session
    // healthy (standalone guacd over TCP never has a channel).
    let h = start_media(Mode::Caps, 65536, quick_cfg(), None);
    let mut client = h.client;
    client
        .handshake("test", &[("hostname", "h")], 800, 600)
        .await;
    let caps = client.expect("caps").await;
    assert_eq!(caps.args, ["webrtc=false", "binary=false", "media=false"]);
    assert_eq!(client.expect("sent").await.args, ["0"]);
    assert_eq!(client.expect("sent").await.args, ["1"]);
    client
        .send(Instruction::new("disconnect", Vec::<String>::new()))
        .await
        .unwrap();
    assert!(h.server.await.unwrap().is_ok());
}
