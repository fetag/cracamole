//! The 3 Mbps data-saving mode: a byte-rate cap on the image payload a Web
//! VNC session streams toward the browser.
//!
//! # What is counted
//!
//! The cap counts the **image WebSocket bytes** — each binary image frame's
//! full wire length: the 17-byte [`guac_protocol::FRAME_HEADER_LEN`] frame
//! header plus the PNG/JPEG encoded payload
//! ([`guac_protocol::BinaryFrame::payload_len`]), which is exactly the one
//! WebSocket binary message the web bridge sends per frame
//! ([`guac_display::Display::flush_binary_limited`] tiles it; the session
//! charges `payload_len()` per emitted frame). Excluded from the count, by
//! design and documented in the README:
//!
//! * the reserved text channel (`img`/`blob`/`end` instructions and their
//!   base64): the 3 Mbps mode shapes the binary channel, and a text-channel
//!   session (no `binary` capability) stays on the explicitly reserved unshaped
//!   path — bounding it would need a budgeted text flush, a documented
//!   follow-up; every current web client announces `binary`,
//! * Guacamole instruction framing (opcodes, argument strings) of the control
//!   items,
//! * WebSocket frame headers, TCP and TLS overhead,
//! * control traffic in both directions (`sync`/`ack`, `size`, `copy`,
//!   `vscale`, `vsgeom`, `bwcap`, clipboard, input events).
//!
//! The shaping itself rides the binary frame channel (every current web
//! client announces `binary`); a text-channel session that somehow negotiated
//! the capability stays on the explicitly reserved unshaped path (logged).
//!
//! # Rate, burst and tiling
//!
//! A token bucket refills at [`BW_RATE_BPS`] (decimal 3 Mbps = 375,000 B/s)
//! and never holds more than [`BW_BURST_CAPACITY`] (one [`BW_BURST_WINDOW`]
//! of the rate) — the bounded burst. A flush attempt only runs with at least
//! [`BW_TILE_TARGET`] plus the 17-byte frame header available, above the
//! worst-case single-row tile (a 5120-wide noise PNG encodes to ~21 KB), so
//! every attempt emits at least one tile and a deferred band always makes
//! progress. The packer charges each tile's exact wire cost (header + payload)
//! against that same wire budget, so the emitted total never exceeds it and the
//! bucket is never clamped — a payload-only charge against a wire budget would
//! overspend, clamp the overshoot to zero (losing the debt), and let the real
//! wire rate drift above the cap. A large frame is
//! streamed in tiles instead of waiting unboundedly for one quota, and while
//! it streams, later updates merge into the framebuffer (the next tile
//! encodes the current truth) — nothing queues unboundedly and nothing
//! promised is dropped.
//!
//! This module is deliberately transport-agnostic: the bucket is a pure
//! structure over a caller-supplied monotonic millisecond clock, so the
//! byte-rate tests are deterministic; [`BandwidthState`] is the session's
//! production wrapper (an enabled flag plus the bucket behind a mutex).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The capped rate: decimal 3 Mbps = 3,000,000 bits / 8 = 375,000 bytes per
/// second of raw encoded image payload (see the module docs for exactly what
/// is and is not counted).
pub const BW_RATE_BPS: usize = 375_000;
/// The bounded burst window: 250 ms of the capped rate.
pub const BW_BURST_WINDOW: Duration = Duration::from_millis(250);
/// The token bucket's capacity: one burst window = 93,750 bytes. The bucket
/// never holds more, so after an idle period a session may release at most
/// one burst window at once; the steady-state ceiling is [`BW_RATE_BPS`].
pub const BW_BURST_CAPACITY: usize = BW_RATE_BPS / 4; // 93,750
/// The smallest available budget a flush attempt uses: 32 KiB, above the
/// worst-case single-row tile (~21 KB of 5120-wide noise PNG), so every
/// attempt emits at least one tile and progress is guaranteed.
pub const BW_TILE_TARGET: usize = 32 * 1024;

/// A token bucket over a caller-supplied monotonic millisecond clock. Pure
/// and deterministic: the same call sequence with the same timestamps always
/// produces the same accounting.
#[derive(Debug, Clone)]
pub struct TokenBucket {
    rate_per_sec: f64,
    capacity: f64,
    tokens: f64,
    last_ms: u64,
}

impl TokenBucket {
    /// A bucket refilling at `rate_bps` bytes/second, starting full with a
    /// capacity of `capacity_bytes`. `now_ms` starts at 0 (the first call
    /// refills from there, capped at the capacity).
    pub fn new(rate_bps: usize, capacity_bytes: usize) -> Self {
        Self {
            rate_per_sec: rate_bps as f64,
            capacity: capacity_bytes as f64,
            tokens: capacity_bytes as f64,
            last_ms: 0,
        }
    }

    /// The tokens available at `now_ms` (refilling lazily, capped).
    pub fn available(&mut self, now_ms: u64) -> usize {
        self.refill(now_ms);
        self.tokens.floor().max(0.0) as usize
    }

    /// Spend `n` tokens (never below zero).
    pub fn consume(&mut self, n: usize, now_ms: u64) {
        self.refill(now_ms);
        self.tokens = (self.tokens - n as f64).max(0.0);
    }

    /// How many milliseconds until the bucket reaches `target` tokens at
    /// `now_ms` — `0` when it already has. `target` must not exceed the
    /// capacity (the flush loop's targets never do).
    pub fn wait_ms_for(&self, target: usize, now_ms: u64) -> u64 {
        let elapsed = now_ms.saturating_sub(self.last_ms) as f64 / 1000.0;
        let have = (self.tokens + elapsed * self.rate_per_sec).min(self.capacity);
        if have >= target as f64 {
            0
        } else {
            (((target as f64 - have) / self.rate_per_sec) * 1000.0).ceil() as u64
        }
    }

    fn refill(&mut self, now_ms: u64) {
        let elapsed = now_ms.saturating_sub(self.last_ms) as f64 / 1000.0;
        self.tokens = (self.tokens + elapsed * self.rate_per_sec).min(self.capacity);
        self.last_ms = now_ms;
    }
}

/// The session's bandwidth-cap state: the runtime on/off flag (the `bwcap
/// on|off` control) plus the shared token bucket. One instance per session,
/// shared by the message loop's flush site and the local scale-apply flush
/// site, so a single rate bounds all image output of the session.
pub struct BandwidthState {
    enabled: AtomicBool,
    bucket: Mutex<TokenBucket>,
}

impl BandwidthState {
    pub fn new() -> Self {
        Self {
            enabled: AtomicBool::new(false),
            bucket: Mutex::new(TokenBucket::new(BW_RATE_BPS, BW_BURST_CAPACITY)),
        }
    }

    /// Whether the 3 Mbps mode is currently enabled for this session.
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Set the mode (the `bwcap on|off` control). Toggling on after an idle
    /// period starts from a full bucket: the lazy refill counts the elapsed
    /// time, capped at the burst capacity.
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    /// The bytes available right now (refills lazily from a monotonic
    /// clock).
    pub fn available(&self) -> usize {
        let mut bucket = self.bucket.lock().unwrap();
        bucket.available(now_ms())
    }

    /// Spend `n` bytes of budget.
    pub fn consume(&self, n: usize) {
        let mut bucket = self.bucket.lock().unwrap();
        bucket.consume(n, now_ms());
    }

    /// Milliseconds until `available()` would reach `target`.
    pub fn wait_ms(&self, target: usize) -> u64 {
        let bucket = self.bucket.lock().unwrap();
        bucket.wait_ms_for(target, now_ms())
    }
}

impl Default for BandwidthState {
    fn default() -> Self {
        Self::new()
    }
}

/// A process-lifetime monotonic reference for the bucket's clock.
fn now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_match_the_documented_3_mbps_mode() {
        // Decimal 3 Mbps = 375,000 B/s.
        assert_eq!(BW_RATE_BPS, 375_000);
        // The burst is one 250 ms window of the rate.
        assert_eq!(BW_BURST_CAPACITY, BW_RATE_BPS / 4);
        assert_eq!(BW_BURST_CAPACITY, 93_750);
        // The tile target stays above the worst-case single-row tile (~21 KB)
        // so every flush attempt emits at least one tile, and fits within the
        // burst capacity. Both are compile-time constant relationships.
        const {
            assert!(BW_TILE_TARGET > 21 * 1024);
            assert!(BW_TILE_TARGET <= BW_BURST_CAPACITY);
        };
    }

    #[test]
    fn bucket_refills_at_the_rate_and_never_exceeds_the_capacity() {
        let mut b = TokenBucket::new(1_000, 2_500);
        // Starts full.
        assert_eq!(b.available(0), 2_500);
        // Spend 2,000; after 1 s at 1,000 B/s the bucket holds 1,000 again.
        b.consume(2_000, 0);
        assert_eq!(b.available(0), 500);
        assert_eq!(b.available(1_000), 1_500);
        // Long idle: capped at the capacity, never more.
        assert_eq!(b.available(1_000_000), 2_500);
        // Partial refill truncates to whole bytes.
        let mut c = TokenBucket::new(1_000, 10_000);
        c.consume(10_000, 0);
        assert_eq!(c.available(0), 0);
        assert_eq!(c.available(500), 500);
        assert_eq!(c.available(999), 999);
    }

    #[test]
    fn consume_never_goes_negative_and_overspend_is_clamped() {
        let mut b = TokenBucket::new(1_000, 1_000);
        b.consume(1_500, 0); // more than available: clamped to zero
        assert_eq!(b.available(0), 0);
    }

    #[test]
    fn wait_ms_for_is_the_exact_refill_time() {
        let b = TokenBucket::new(1_000, 10_000);
        // Full bucket: no wait for any target within the capacity.
        assert_eq!(b.wait_ms_for(10_000, 0), 0);
        // 500 tokens short of 3,000 at 1,000 B/s: 2,500 ms... computed from
        // a fresh full bucket spending nothing: waiting for 3,000 is 0.
        let mut c = TokenBucket::new(1_000, 10_000);
        c.consume(9_000, 0); // 1,000 left
        assert_eq!(c.wait_ms_for(3_000, 0), 2_000);
        assert_eq!(c.wait_ms_for(1_000, 0), 0);
        // After 500 ms the wait halves.
        assert_eq!(c.wait_ms_for(3_000, 500), 1_500);
        // The ceiling: a target above the capacity is unreachable — the
        // flush loop never asks (targets ≤ TILE_TARGET ≤ capacity), but the
        // arithmetic stays finite.
        assert!(c.wait_ms_for(20_000, 0) > 10_000);
    }

    #[test]
    fn bandwidth_state_toggles_and_holds_a_full_bucket_after_idle() {
        let bw = BandwidthState::new();
        assert!(!bw.is_enabled());
        bw.set_enabled(true);
        assert!(bw.is_enabled());
        // A fresh state holds (at most) one burst window.
        assert!(bw.available() <= BW_BURST_CAPACITY);
        bw.set_enabled(false);
        assert!(!bw.is_enabled());
    }

    #[test]
    fn the_capped_rate_matches_a_sustained_window() {
        // Deterministic sustained-rate check: drain the bucket (the burst is
        // spent up front, not counted), then measure what a 2-second window
        // releases at the documented rate — exactly rate × window, no more.
        let mut b = TokenBucket::new(BW_RATE_BPS, BW_BURST_CAPACITY);
        b.consume(BW_BURST_CAPACITY, 0); // start empty
        let window_ms = 2_000u64;
        let mut released = 0usize;
        let mut now = 0u64;
        // Release in 10 ms steps: each step refills rate×10 ms = 3,750 B.
        while now < window_ms {
            now += 10;
            let avail = b.available(now);
            let take = avail.min(BW_TILE_TARGET);
            if take == 0 {
                continue;
            }
            b.consume(take, now);
            released += take;
        }
        assert_eq!(
            released,
            (BW_RATE_BPS * 2),
            "a sustained 2 s window releases exactly rate × window"
        );
        // And with the burst still in hand, the first window may release at
        // most burst + rate × window — the documented hard ceiling.
        let mut c = TokenBucket::new(BW_RATE_BPS, BW_BURST_CAPACITY);
        let mut released2 = 0usize;
        let mut now = 0u64;
        while now < window_ms {
            now += 10;
            let avail = c.available(now);
            let take = avail.min(BW_TILE_TARGET);
            if take == 0 {
                continue;
            }
            c.consume(take, now);
            released2 += take;
        }
        assert!(
            released2 <= BW_BURST_CAPACITY + BW_RATE_BPS * 2,
            "the burst-plus-window ceiling holds (released {released2})"
        );
    }
}
