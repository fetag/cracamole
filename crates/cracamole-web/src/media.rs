//! Phase 3 Stage 0d: the daemon→browser H.264 media path inside one process.
//!
//! Stage 0c threaded an optional `mpsc::Sender<Bytes>` (one Annex-B access
//! unit per message) from the daemon's [`guac_session::SessionTx`] out through
//! the `BackendLink::Memory` triple. This module owns the *web* half of that
//! channel and the session that consumes it:
//!
//! * [`MediaRegistry`] maps a tunnel scoped to its saved connection and authenticated owner
//!   to a separate [`MediaEntry`].
//! * [`MediaEntry`] holds the channel receiver and the [`RtcSession`] that the
//!   signaling endpoint builds once the peer's offer arrives.
//! * [`spawn_media_pump`] moves access units from the receiver into the
//!   [`RtcSession`] as they arrive.
//!
//! Lifecycle (AGENTS.md hard requirement — logout / session expiry / shutdown
//! must close the tunnel and its UDP resources): when the tunnel's bridge ends,
//! the tunnel removes the entry, calls [`RtcSession::close`] (releasing the
//! ICE/DTLS/UDP resources) and drops the receiver, so the daemon's next
//! `send_media` reports `SessionError::Closed` and H.264 encoding stops.
//!
//! The pump deliberately does **not** consume frames until the `RtcSession`
//! is connected: the first access unit is the keyframe the receiver needs to decode
//! anything, so dropping pre-signaling frames would corrupt the whole stream.
//! Until then frames accumulate in the bounded channel, which applies natural
//! backpressure to the daemon instead of losing data.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use bytes::Bytes;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::rtc::RtcSession;

/// Bound of the daemon→web media channel, in access units. Enough to cover
/// the signaling round-trip (the browser still has to gather ICE candidates
/// before it can offer) without buffering seconds of latency-ready video.
pub const MEDIA_CHANNEL_CAPACITY: usize = 32;

/// One connection's media path: the channel receiver plus the WebRTC session
/// that consumes it.
///
/// Created by the tunnel when a session opens with `?webrtc=1`; the signaling
/// endpoint stores the [`RtcSession`] here when the peer's offer arrives. All
/// lock guards are held only for the duration of a field access — never across
/// an `await` — so a plain `std::sync::Mutex` is safe here.
pub struct MediaEntry {
    /// The daemon→web receiver. The tunnel attaches it; the pump takes it when
    /// it starts. `None` once taken or after [`MediaEntry::shutdown`].
    rx: Mutex<Option<mpsc::Receiver<Bytes>>>,
    /// The WebRTC session, stored by the signaling endpoint. Compare-and-set:
    /// the pilot has no renegotiation, so a second offer is rejected rather
    /// than leaking the first session.
    rtc: Mutex<Option<Arc<RtcSession>>>,
    /// Flipped to `true` when the `RtcSession` is stored, so the pump (which
    /// waits before consuming) wakes up. A `watch` is used rather than a
    /// `Notify` so a session stored *before* the pump subscribes is still
    /// observed (`wait_for` checks the current value first).
    rtc_ready: watch::Sender<bool>,
    /// Cancelled by [`MediaEntry::shutdown`] when the tunnel closes; the pump
    /// exits and drops the receiver.
    closed: CancellationToken,
}

impl MediaEntry {
    fn new() -> Self {
        let (rtc_ready, _) = watch::channel(false);
        Self {
            rx: Mutex::new(None),
            rtc: Mutex::new(None),
            rtc_ready,
            closed: CancellationToken::new(),
        }
    }

    /// Attach the media receiver (tunnel open, before the pump starts).
    pub fn attach_rx(&self, rx: mpsc::Receiver<Bytes>) {
        *self.rx.lock().unwrap_or_else(|p| p.into_inner()) = Some(rx);
    }

    /// Take the receiver for the pump task. `None` if none was attached or it
    /// was already taken / shut down.
    pub fn take_rx(&self) -> Option<mpsc::Receiver<Bytes>> {
        self.rx.lock().unwrap_or_else(|p| p.into_inner()).take()
    }

    /// The stored WebRTC session, if signaling has produced one.
    pub fn rtc(&self) -> Option<Arc<RtcSession>> {
        self.rtc.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Store the WebRTC session and wake the pump.
    ///
    /// `Err` if a session is already stored (the pilot rejects a second offer
    /// instead of renegotiating); the caller must then close the session it
    /// built.
    pub fn store_rtc(&self, rtc: Arc<RtcSession>) -> Result<(), &'static str> {
        let mut slot = self.rtc.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_some() || self.closed.is_cancelled() {
            return Err("a WebRTC session is already active for this entry");
        }
        *slot = Some(rtc);
        drop(slot);
        // watch::send_replace stores unconditionally; the pump's wait_for observes it
        // whether it is waiting now or subscribes later.
        self.rtc_ready.send_replace(true);
        Ok(())
    }

    /// Subscribe to the "RtcSession stored" signal (for the pump).
    pub fn subscribe_rtc_ready(&self) -> watch::Receiver<bool> {
        self.rtc_ready.subscribe()
    }

    /// A handle to the close signal; the pump selects on it to exit.
    pub fn closed_token(&self) -> CancellationToken {
        self.closed.clone()
    }

    /// Tear down this entry when the tunnel closes: close the peer connection
    /// (releasing ICE/DTLS/UDP), drop the receiver (so the daemon's
    /// `send_media` reports `Closed`) and cancel the pump.
    ///
    pub async fn shutdown(&self) {
        // Take the session out from under the lock first: the guard must not
        // be held across the `close().await` (a `std::sync::MutexGuard` is not
        // `Send`, which would make the tunnel teardown future non-Send).
        let rtc = {
            let mut slot = self.rtc.lock().unwrap_or_else(|p| p.into_inner());
            self.closed.cancel();
            slot.take()
        };
        if let Some(rtc) = rtc {
            match rtc.close().await {
                Ok(()) => tracing::debug!("media entry: peer connection closed"),
                Err(e) => tracing::warn!("media entry: peer connection close failed: {e}"),
            }
        }
        // Drop the receiver if the pump has not taken it yet; if it has, the
        // pump drops it when it exits on the cancel signal below.
        self.rx.lock().unwrap_or_else(|p| p.into_inner()).take();
    }
}

/// Tunnel-scoped media entries shared by the bridge and signaling endpoint.
#[derive(Default)]
pub struct MediaRegistry {
    entries: Mutex<HashMap<String, Arc<MediaEntry>>>,
}

impl MediaRegistry {
    /// The entry for `id`, creating it on first use.
    pub fn get_or_create(&self, id: &str) -> Arc<MediaEntry> {
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        entries
            .entry(id.to_string())
            .or_insert_with(|| Arc::new(MediaEntry::new()))
            .clone()
    }

    /// The entry for `id`, if the tunnel created one.
    pub fn get(&self, id: &str) -> Option<Arc<MediaEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(id)
            .cloned()
    }

    /// Remove the entry for `id` (tunnel close). The caller then runs
    /// [`MediaEntry::shutdown`] on the returned entry.
    pub fn remove(&self, id: &str) -> Option<Arc<MediaEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id)
    }
}

/// Spawn the media pump for `entry`: move access units from the channel
/// receiver into the WebRTC session as they arrive.
///
/// The pump waits until signaling has stored the `RtcSession` before consuming
/// anything (see the module docs — the first frame is the keyframe). It exits
/// when the daemon drops its sender (session over), the peer connection dies
/// (`send_frame` fails), or the tunnel closes (the cancel signal fires and the
/// receiver is dropped, which makes the daemon's `send_media` report `Closed`).
pub fn spawn_media_pump(entry: Arc<MediaEntry>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let Some(mut rx) = entry.take_rx() else {
            // No receiver attached: nothing to pump. In production the tunnel
            // always attaches one before spawning; this only guards a misuse.
            return;
        };
        let mut rtc_ready = entry.subscribe_rtc_ready();
        let closed = entry.closed_token();
        // Wait for signaling to store the RtcSession (or the tunnel to close).
        // The session is stored once and never replaced, so it is fetched once
        // and held for the whole forwarding phase.
        let rtc = loop {
            if let Some(rtc) = entry.rtc() {
                break rtc;
            }
            tokio::select! {
                _ = rtc_ready.wait_for(|ready| *ready) => continue,
                _ = closed.cancelled() => return,
            }
        };
        // The answer is not proof that the peer can receive RTP. Keep the
        // initial IDR queued until the transport can actually carry it.
        tokio::select! {
            _ = closed.cancelled() => return,
            ready = tokio::time::timeout(std::time::Duration::from_secs(8), rtc.wait_connected()) => {
                if !matches!(ready, Ok(Ok(()))) {
                    return;
                }
            }
        }
        // Forward access units until the daemon stops sending, the tunnel
        // closes, or the peer connection dies.
        loop {
            tokio::select! {
                frame = rx.recv() => {
                    match frame {
                        Some(h264) => {
                            if let Err(e) = rtc.send_frame(h264).await {
                                tracing::warn!(
                                    "media pump: send_frame failed, stopping: {e}"
                                );
                                return;
                            }
                        }
                        None => return, // daemon dropped its sender: session over
                    }
                }
                _ = closed.cancelled() => return,
            }
        }
    })
}
