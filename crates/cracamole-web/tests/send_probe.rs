//! Send-ness probes for the pieces the Stage 0d signaling endpoint awaits
//! inside an axum handler. axum's `Handler` blanket impl requires the handler
//! future to be `Send`; these probes pin down the exact requirement so a
//! future refactor of `RtcSession::answer` (or the gathered-wait it performs)
//! cannot silently regress it.
//!
//! Background: `tokio::sync::watch::Receiver::wait_for` returns a `Ref`
//! holding a `std::sync::RwLockReadGuard`, which is not `Send`. `answer`
//! originally bound that `Ref` into a local and then hit another `.await`,
//! which made the whole future non-`Send`. The gathered-wait now uses
//! `changed()` + `borrow_and_update()` so no non-`Send` type is ever bound.

#![allow(dead_code, unused_imports)]

use cracamole_web::rtc::RtcSession;
use rtc::peer_connection::sdp::RTCSessionDescription;
use std::time::Duration;
use tokio::sync::watch;

fn assert_future_send<F: std::future::Future + Send>(_f: F) {}

/// A minimal valid video offer, enough for `RTCSessionDescription::offer` to
/// parse (the probe never polls the future, so no ICE actually runs).
fn probe_offer() -> RTCSessionDescription {
    RTCSessionDescription::offer(
        "v=0\r\no=- 1 1 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\n\
         m=video 9 UDP/TLS/RTP/SAVPF 96\r\nc=IN IP4 0.0.0.0\r\na=sendrecv\r\n"
            .to_string(),
    )
    .unwrap()
}

/// The real requirement: the `answer` future (as the signaling handler awaits
/// it) must be `Send`. Constructed, never polled.
#[test]
fn probe_answer_future_is_send() {
    assert_future_send(async {
        let session = RtcSession::new(None).await.unwrap();
        let _ = session.answer(probe_offer()).await;
    });
}

/// The gathered-wait building blocks, in isolation (no `RtcSession`):
/// `wait_for`'s future is `Send` even though its *output* type mentions the
/// non-`Send` `Ref`; the `changed()` loop used by `answer` binds no `Ref` at
/// all, so it is `Send` by construction. (`#[tokio::test]` because
/// `tokio::time::timeout` needs a reactor to be constructed, even though the
/// futures are never polled — the `Send` assertion is compile-time.)
#[tokio::test]
async fn probe_watch_patterns_are_send() {
    let (tx, mut rx) = watch::channel(false);
    let _ = tx;
    // wait_for future: Send (pending state holds no guard).
    assert_future_send(rx.wait_for(|done| *done));
    // timeout(wait_for): Send.
    assert_future_send(tokio::time::timeout(
        Duration::from_secs(5),
        rx.wait_for(|d| *d),
    ));

    let (tx2, mut rx2) = watch::channel(false);
    let _ = tx2;
    // The changed()+borrow_and_update() loop that `answer` now uses.
    assert_future_send(async move {
        loop {
            if *rx2.borrow_and_update() {
                return Ok::<(), String>(());
            }
            rx2.changed().await.map_err(|e| e.to_string())?;
        }
    });
}
