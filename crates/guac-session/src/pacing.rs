//! Shared frame-pacing policy for the protocol plugins (RDP, VNC, terminal).
//!
//! Two cooperating pieces:
//!
//! * the **sync cadence** ([`SYNC_INTERVAL`]): a flushed frame only carries a
//!   `sync` boundary every `SYNC_INTERVAL` while frames flow, so ordinary
//!   frames stay in flight and do not pay the ack round trip; the lag valve
//!   ([`SessionTx::wait_lag`][crate::SessionTx::wait_lag]) is checked on that
//!   same cadence, bounded by [`SYNC_INFLIGHT_LIMIT`] unacked syncs with a
//!   [`LAG_GIVE_UP`] escape hatch for a client that stops acknowledging.
//! * the **frame pacer** ([`FramePacer`]): the minimum spacing between two
//!   flushes. It starts at roughly 60fps and adapts from the lag valve's
//!   outcome — the self-contained signal that the client is (or is not)
//!   keeping up — instead of an external measurement.

use std::time::Duration;
use tokio::time::Instant;

/// How often a flushed frame carries a `sync` boundary while frames flow. The
/// frames in between stay in flight, so an ordinary frame does not pay the ack
/// round trip; the lag valve is checked on the sync cadence instead of per frame.
pub const SYNC_INTERVAL: Duration = Duration::from_millis(100);
/// Maximum number of `sync` frames the client may leave unacknowledged before
/// the next sync waits for it. With `SYNC_INTERVAL` this bounds how far the
/// client can fall behind (about three intervals plus one round trip); the
/// outgoing instruction queue is a second, harder bound on buffered data.
pub const SYNC_INFLIGHT_LIMIT: u64 = 3;
/// If the client stops echoing syncs, keep painting anyway after this long
/// (the give-up guard the per-frame loop originally had, now per sync cadence).
pub const LAG_GIVE_UP: Duration = Duration::from_secs(10);

/// Tracks the tail of flushed-but-uncommitted frames.
///
/// The sync cadence only carries a `sync` every [`SYNC_INTERVAL`] *while frames
/// keep flowing*: a flush whose cadence slot is not yet due stays in flight
/// without a committed boundary. When the remote then goes silent, no further
/// flush — and with it no further cadence sync — will ever come, so the tail
/// frame would sit uncommitted until the idle heartbeat (5 s).
///
/// The display loops pair [`Self::due_sync`] (the per-flush cadence decision)
/// with [`Self::note_unsynced_flush`], which arms a deadline at the next
/// cadence slot. The deadline is armed once per window — later flushes inside
/// the same window do not push it back — and the loops select on
/// [`Self::deadline`], sending a `sync` of their own when it fires and
/// recording it with [`Self::note_sync`]. Nothing is pending afterwards, so
/// the tail branch stays dormant instead of spinning syncs.
#[derive(Debug, Clone, Default)]
pub struct SyncTail {
    last_sync: Option<Instant>,
    deadline: Option<Instant>,
}

impl SyncTail {
    /// A tail tracker with no sync sent yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a flush at `now` should carry a `sync`: the cadence slot is due,
    /// or no sync has been sent yet.
    pub fn due_sync(&self, now: Instant) -> bool {
        self.last_sync
            .is_none_or(|t| now.duration_since(t) >= SYNC_INTERVAL)
    }

    /// Record a `sync` sent at `now` (cadence or tail): everything in flight is
    /// committed, the tail is clear and the cadence clock restarts here.
    pub fn note_sync(&mut self, now: Instant) {
        self.last_sync = Some(now);
        self.deadline = None;
    }

    /// Record a flush at `now` that did not carry a `sync`: the frame stays
    /// uncommitted until the next cadence slot. The deadline is armed once per
    /// window — later flushes inside the same window (and a deferred retry
    /// deadline) do not push it back or overwrite it.
    pub fn note_unsynced_flush(&mut self, now: Instant) {
        if self.deadline.is_none() {
            self.deadline = Some(self.last_sync.map_or(now, |t| t + SYNC_INTERVAL));
        }
    }

    /// The instant a `sync` must be sent to commit pending frames, or `None`
    /// when nothing is pending.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Defer the tail when the client sits at the inflight limit: retry at the
    /// cadence rate instead of spinning, so the bounded ACK backpressure still
    /// owns the stall while no extra sync leaks past the cap. The tail commits
    /// as soon as the client acknowledges again.
    pub fn defer_tail(&mut self, now: Instant) {
        self.deadline = Some(now + SYNC_INTERVAL);
    }
}

/// Adaptive minimum spacing between two flushes, shared by all protocol plugins.
///
/// State machine, fed once per sync-cadence lag check with whether
/// `wait_lag` actually had to wait:
///
/// * **waited** (client is falling behind): the interval doubles — a
///   multiplicative decrease of the frame rate — up to [`MAX_INTERVAL`], and
///   the clear streak resets. Congestion is backed off quickly (16→32→66ms in
///   three checks ≈ 300ms).
/// * **clear** (client keeps up): after [`CLEAR_STREAK`] consecutive clear
///   checks the interval shrinks by [`SHRINK_STEP`] — an additive increase of
///   the frame rate — down to [`MIN_INTERVAL`], then the streak resets.
///   Recovery is deliberately slow (≈4.5s from the ceiling), so a transient
///   hiccup does not oscillate the frame rate.
///
/// The pacer only adjusts the flush spacing; the lag valve and the give-up
/// guard still bound how far the session may run ahead of the client.
#[derive(Debug, Clone)]
pub struct FramePacer {
    interval: Duration,
    clear_streak: u32,
}

impl FramePacer {
    /// Starting frame interval: roughly 60fps, the fixed spacing the three
    /// plugins used before pacing existed.
    pub const START_INTERVAL: Duration = Duration::from_millis(16);
    /// Fastest allowed spacing (roughly 125fps). Only reachable while the
    /// client acks every sync without waiting; frames still only flush when
    /// something is dirty.
    pub const MIN_INTERVAL: Duration = Duration::from_millis(8);
    /// Slowest allowed spacing (roughly 15fps): still watchable for a static
    /// desktop, while cutting the frame production a struggling client must
    /// cope with by a quarter.
    pub const MAX_INTERVAL: Duration = Duration::from_millis(66);
    /// Consecutive clear lag checks before the interval shrinks again. At the
    /// 100ms sync cadence this is ≈300ms of clear air.
    const CLEAR_STREAK: u32 = 3;
    /// Additive shrink step applied once per clear streak.
    const SHRINK_STEP: Duration = Duration::from_millis(4);

    /// A pacer starting at [`START_INTERVAL`](Self::START_INTERVAL).
    pub fn new() -> Self {
        Self::with_start(Self::START_INTERVAL)
    }

    /// A pacer starting at `interval`, clamped into `[MIN_INTERVAL, MAX_INTERVAL]`.
    pub fn with_start(interval: Duration) -> Self {
        Self {
            interval: interval.clamp(Self::MIN_INTERVAL, Self::MAX_INTERVAL),
            clear_streak: 0,
        }
    }

    /// Current minimum spacing between two flushes.
    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// Feed the outcome of one sync-cadence lag check: `waited` is `true` when
    /// `wait_lag` actually had to wait (or the give-up timer fired, which means
    /// the client stopped acknowledging entirely).
    pub fn note_lag_check(&mut self, waited: bool) {
        if waited {
            self.interval = (self.interval * 2).min(Self::MAX_INTERVAL);
            self.clear_streak = 0;
        } else {
            self.clear_streak += 1;
            if self.clear_streak >= Self::CLEAR_STREAK {
                self.interval = self
                    .interval
                    .saturating_sub(Self::SHRINK_STEP)
                    .max(Self::MIN_INTERVAL);
                self.clear_streak = 0;
            }
        }
    }
}

impl Default for FramePacer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(d: Duration) -> u64 {
        d.as_millis() as u64
    }

    #[test]
    fn starts_at_sixty_fps() {
        let p = FramePacer::new();
        assert_eq!(ms(p.interval()), 16);
        assert_eq!(ms(FramePacer::default().interval()), 16);
        // with_start clamps hostile values into the band.
        assert_eq!(ms(FramePacer::with_start(Duration::ZERO).interval()), 8);
        assert_eq!(
            ms(FramePacer::with_start(Duration::from_secs(9)).interval()),
            66
        );
        assert_eq!(
            ms(FramePacer::with_start(Duration::from_millis(30)).interval()),
            30
        );
    }

    #[test]
    fn waiting_doubles_the_interval_up_to_the_ceiling() {
        let mut p = FramePacer::new();
        for (n, expected) in [(1, 32), (2, 64), (3, 66), (4, 66), (10, 66)] {
            p.note_lag_check(true);
            assert_eq!(ms(p.interval()), expected, "after {n} waited checks");
        }
    }

    #[test]
    fn clear_checks_shrink_the_interval_additively_down_to_the_floor() {
        let mut p = FramePacer::new();
        // Drive to the ceiling first.
        for _ in 0..3 {
            p.note_lag_check(true);
        }
        assert_eq!(ms(p.interval()), 66);
        // Each CLEAR_STREAK consecutive clears shrinks by one step; the floor
        // holds. 66→8 is 15 steps of 4ms (66-15*4=6, clamped to 8).
        for _ in 0..15 * 3 {
            let before = ms(p.interval());
            p.note_lag_check(false);
            let after = ms(p.interval());
            assert!(after <= before, "interval must not grow on clear checks");
        }
        assert_eq!(ms(p.interval()), 8, "must settle at the floor");
    }

    #[test]
    fn a_waited_check_resets_the_clear_streak() {
        let mut p = FramePacer::new();
        // Two clear checks: streak is 2, no shrink yet (needs 3).
        p.note_lag_check(false);
        p.note_lag_check(false);
        let before = ms(p.interval());
        assert_eq!(before, 16);
        // A waited check resets the streak and doubles instead.
        p.note_lag_check(true);
        assert_eq!(ms(p.interval()), 32);
        // Two more clears after the reset must not shrink (streak restarted).
        p.note_lag_check(false);
        p.note_lag_check(false);
        assert_eq!(ms(p.interval()), 32);
    }

    #[test]
    fn shrink_needs_a_full_streak_and_never_goes_below_the_floor() {
        let mut p = FramePacer::new();
        // Two clears: streak incomplete (needs 3), interval untouched.
        p.note_lag_check(false);
        p.note_lag_check(false);
        assert_eq!(ms(p.interval()), 16);
        // Third clear: one shrink step.
        p.note_lag_check(false);
        assert_eq!(ms(p.interval()), 12);
        // Ten more clears = three more streaks (shrinks at streaks 2, 3, 4):
        // 12 → 8 → 8 → 8 (the 4ms step from 8 would land on 4, clamped up).
        for _ in 0..10 {
            p.note_lag_check(false);
        }
        assert_eq!(ms(p.interval()), 8, "must settle at the floor");
    }

    #[test]
    fn due_sync_follows_the_cadence() {
        let t0 = Instant::now();
        let mut tail = SyncTail::new();
        // Before the first sync every flush carries one.
        assert!(tail.due_sync(t0));
        tail.note_sync(t0);
        assert!(!tail.due_sync(t0 + Duration::from_millis(99)));
        assert!(tail.due_sync(t0 + Duration::from_millis(100)));
    }

    #[test]
    fn tail_deadline_is_the_next_cadence_slot_and_is_not_reset_by_later_flushes() {
        let t0 = Instant::now();
        let mut tail = SyncTail::new();
        tail.note_sync(t0);
        // A flush 30 ms into the window stays in flight: the deadline is the
        // next cadence slot (t0 + 100 ms), and a second flush 30 ms later does
        // not push it back.
        tail.note_unsynced_flush(t0 + Duration::from_millis(30));
        assert_eq!(tail.deadline(), Some(t0 + Duration::from_millis(100)));
        tail.note_unsynced_flush(t0 + Duration::from_millis(60));
        assert_eq!(tail.deadline(), Some(t0 + Duration::from_millis(100)));
        // The deadline is always in the future when armed.
        assert!(tail
            .deadline()
            .is_some_and(|d| d > t0 + Duration::from_millis(60)));
    }

    #[test]
    fn a_cadence_sync_clears_the_tail() {
        let t0 = Instant::now();
        let mut tail = SyncTail::new();
        tail.note_sync(t0);
        tail.note_unsynced_flush(t0 + Duration::from_millis(50));
        assert!(tail.deadline().is_some());
        tail.note_sync(t0 + Duration::from_millis(100));
        assert_eq!(
            tail.deadline(),
            None,
            "nothing pending: the tail branch must stay dormant"
        );
        assert!(
            !tail.due_sync(t0 + Duration::from_millis(199)),
            "the cadence clock restarted at the sync: 99 ms is not due yet"
        );
        assert!(tail.due_sync(t0 + Duration::from_millis(200)));
    }

    #[test]
    fn a_deferred_tail_retries_at_the_cadence_rate() {
        let t0 = Instant::now();
        let mut tail = SyncTail::new();
        tail.note_sync(t0);
        tail.note_unsynced_flush(t0 + Duration::from_millis(50));
        // The client sits at the inflight limit: the tail defers to the next
        // cadence slot instead of spinning or leaking a sync past the cap.
        tail.defer_tail(t0 + Duration::from_millis(100));
        assert_eq!(tail.deadline(), Some(t0 + Duration::from_millis(200)));
        // A further unsynced flush inside the window does not push it back.
        tail.note_unsynced_flush(t0 + Duration::from_millis(150));
        assert_eq!(tail.deadline(), Some(t0 + Duration::from_millis(200)));
        // Once the client acknowledges, the next deadline fires and commits.
        tail.note_sync(t0 + Duration::from_millis(200));
        assert_eq!(tail.deadline(), None);
    }
}
