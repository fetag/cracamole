//! Phase 3 Stage 0c: the daemon→web H.264 media channel, threaded through
//! `serve_streams` exactly as the in-process `BackendLink::Memory` front end
//! wires it (a triple of pipe end + peer label + optional media sender).

use bytes::Bytes;
use guac_protocol::Instruction;
use guac_session::{BoxFuture, Params, ProtocolPlugin, SessionCtx, SessionError};
use guac_testkit::SimClient;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// A plugin that reports the negotiated capabilities, then delivers a fixed
/// list of "encoded access units" over the media channel with a text marker
/// after each — mirroring what a real protocol plugin (e.g. proto-rdp) does.
struct MediaPlugin {
    frames: Vec<Vec<u8>>,
}

impl ProtocolPlugin for MediaPlugin {
    fn name(&self) -> &'static str {
        "media-test"
    }
    fn arg_names(&self) -> &'static [&'static str] {
        &[]
    }
    fn run(&self, mut ctx: SessionCtx, _params: Params) -> BoxFuture<Result<(), SessionError>> {
        let frames = self.frames.clone();
        Box::pin(async move {
            let caps = ctx.tx.caps();
            ctx.tx
                .send(Instruction::new(
                    "caps",
                    [
                        format!("webrtc={}", caps.webrtc),
                        format!("media={}", ctx.tx.has_media()),
                    ],
                ))
                .await?;
            for (index, frame) in frames.iter().enumerate() {
                ctx.tx.send_media(Bytes::from(frame.clone())).await?;
                ctx.tx
                    .send(Instruction::new("sent", [index.to_string()]))
                    .await?;
            }
            while ctx.events.recv().await.is_some() {}
            Ok(())
        })
    }
}

/// The web side of a `BackendLink::Memory` session: hand `serve_streams` the
/// same triple shape the production `open_stream` sends, and script the
/// client over the pipe's other end.
struct WebSide {
    client: SimClient,
    streams_tx: tokio::sync::mpsc::Sender<(
        tokio::io::DuplexStream,
        String,
        Option<tokio::sync::mpsc::Sender<Bytes>>,
    )>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

async fn web_side(
    frames: Vec<Vec<u8>>,
    media: Option<tokio::sync::mpsc::Sender<Bytes>>,
    shutdown: CancellationToken,
) -> WebSide {
    let (streams_tx, streams_rx) = tokio::sync::mpsc::channel(1);
    let registry = Arc::new(guacd::Registry::new().with(MediaPlugin { frames }));
    let server = tokio::spawn(guacd::serve_streams(
        streams_rx,
        registry,
        guacd::ServerConfig::default(),
        shutdown,
    ));
    let (client_side, daemon_side) = tokio::io::duplex(64 * 1024);
    streams_tx
        .send((daemon_side, "web-test".to_string(), media))
        .await
        .unwrap();
    WebSide {
        client: SimClient::new(client_side),
        streams_tx,
        server,
    }
}

async fn receive_media(media_rx: &mut tokio::sync::mpsc::Receiver<Bytes>, expected: &[Vec<u8>]) {
    for (index, want) in expected.iter().enumerate() {
        let got = tokio::time::timeout(Duration::from_secs(5), media_rx.recv())
            .await
            .unwrap_or_else(|_| panic!("media frame {index} timed out"))
            .unwrap_or_else(|| panic!("media channel closed before frame {index}"));
        assert_eq!(&got[..], want.as_slice(), "media frame {index} differs");
    }
}

#[tokio::test]
async fn media_channel_delivers_h264_bytes_in_order_through_serve_streams() {
    let shutdown = CancellationToken::new();
    let (media_tx, mut media_rx) = tokio::sync::mpsc::channel(8);
    let frames: Vec<Vec<u8>> = vec![
        b"au-one-not-real-h264".to_vec(),
        b"au-two".to_vec(),
        b"au-three-with-different-length".to_vec(),
    ];
    let mut side = web_side(frames.clone(), Some(media_tx), shutdown.clone()).await;
    side.client.webrtc = true;
    side.client.handshake("media-test", &[], 800, 600).await;

    // The plugin saw the negotiated capability and a live media channel.
    let caps = side.client.expect("caps").await;
    assert_eq!(caps.args, ["webrtc=true", "media=true"]);
    // Every frame produced its text marker ...
    for index in 0..frames.len() {
        assert_eq!(
            side.client.expect("sent").await.args,
            [index.to_string()],
            "text markers must keep plugin order"
        );
    }
    // ... and the web-side receiver got the exact bytes, in order.
    receive_media(&mut media_rx, &frames).await;

    side.client
        .send(Instruction::new("disconnect", Vec::<String>::new()))
        .await
        .unwrap();
    drop(side.streams_tx);
    shutdown.cancel();
    side.server.await.unwrap().unwrap();
}

#[tokio::test]
async fn media_channel_absent_keeps_session_healthy() {
    // The standalone/TCP shape: no media channel in the triple. The plugin's
    // send_media calls are no-ops that must not fail the session; the plugin
    // still completes and reports the (absent) channel.
    let shutdown = CancellationToken::new();
    let frames: Vec<Vec<u8>> = vec![b"never-delivered".to_vec()];
    let mut side = web_side(frames, None, shutdown.clone()).await;
    side.client.webrtc = true;
    side.client.handshake("media-test", &[], 800, 600).await;

    let caps = side.client.expect("caps").await;
    assert_eq!(caps.args, ["webrtc=true", "media=false"]);
    assert_eq!(side.client.expect("sent").await.args, ["0"]);

    side.client
        .send(Instruction::new("disconnect", Vec::<String>::new()))
        .await
        .unwrap();
    drop(side.streams_tx);
    shutdown.cancel();
    side.server.await.unwrap().unwrap();
}
