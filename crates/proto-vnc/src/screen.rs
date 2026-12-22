//! The remote framebuffer: validate untrusted desktop sizes before allocation and share a
//! process-wide render budget between sessions.
//!
//! Geometry policy is VNC-specific (Phase 3, 5K support): macOS Screen Sharing on a Retina
//! display reports the physical framebuffer — 5120x2880 for a 5K panel — which the previous
//! 4096-per-side cap rejected. The caps below keep every proven bound intact: the per-session
//! render allocation stays at or under the historical 4096x4096 worst case (128 MiB at
//! 8 bytes/pixel), the shared 256 MiB budget and its concurrency semantics are unchanged, and
//! a full-desktop dirty band at the pixel cap keeps its worst-case PNG inside the 68 MiB
//! single-binary-frame wire limit (guac-protocol's `MAX_BINARY_FRAME_BYTES` was sized for
//! exactly 4096x4096 = 2^24 pixels). RDP, the terminals and the global wire limits are
//! untouched: this file is the only place VNC geometry is capped.

use guac_display::Display;
use guac_session::{SessionError, Status};
use std::sync::{Arc, OnceLock};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// VNC-specific per-side cap: 5120 px covers 5K-class Retina framebuffers
/// (5120x2880 and the rotated 2880x5120). RDP and the terminals keep
/// [`guac_display::MAX_DIMENSION`] (4096) — this cap is deliberately not
/// shared with them.
pub const MAX_DIMENSION: u32 = 5120;

/// VNC-specific total-pixel cap. 2^24 is exactly the pixel count of the old
/// 4096x4096 maximum, so every allowed size keeps the historical worst-case
/// bounds: a 128 MiB per-session render allocation (8 bytes/pixel), at most
/// two concurrent 5120x2880 sessions inside the 256 MiB budget, and a
/// full-desktop dirty band whose PNG stays under the 68 MiB wire limit.
/// Sizes like 5120x4792 (24.5M pixels) are deliberately outside the cap: a
/// non-standard oversized desktop is rejected explicitly, never accommodated
/// by loosening the limit.
pub const MAX_PIXELS: u64 = 1 << 24;

const RENDER_BUDGET_KIB: usize = 256 * 1024;
// Guacamole framebuffer (RGBA) plus PNG staging and transient encode buffers.
const BYTES_PER_PIXEL: u64 = 8;

fn allocation_kib(width: u32, height: u32) -> Result<u32, SessionError> {
    if width == 0
        || height == 0
        || width > MAX_DIMENSION
        || height > MAX_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_PIXELS
    {
        return Err(SessionError::plugin(
            Status::UpstreamError,
            format!(
                "The remote desktop is {width}x{height}, which exceeds the supported \
                 {MAX_DIMENSION}-pixel side / {MAX_PIXELS}-pixel total budget. \
                 Lower the display resolution on the remote computer."
            ),
        ));
    }
    // Validated above: at most 2^24 pixels, so the byte count is at most
    // 2^27 (exact in u64) and the KiB figure at most 131072 (exact in u32).
    // No overflow path exists between validation and conversion.
    let bytes = u64::from(width) * u64::from(height) * BYTES_PER_PIXEL;
    Ok(bytes.div_ceil(1024) as u32)
}

/// The shared per-process render budget (see [`Screen`]). Exposed to the
/// scaled-output pipeline in [`crate::scale`], which reserves the second
/// framebuffer from the *same* semaphore so the native and scaled framebuffers
/// of one session — and the resize peaks of both — stay inside the unchanged
/// 256 MiB bound.
pub(crate) fn budget() -> &'static Arc<Semaphore> {
    static BUDGET: OnceLock<Arc<Semaphore>> = OnceLock::new();
    BUDGET.get_or_init(|| Arc::new(Semaphore::new(RENDER_BUDGET_KIB)))
}

/// The validated render reservation size (KiB) for a geometry, or an error
/// when the geometry is outside the VNC policy. Shared by the native screen
/// and the scaled-output pipeline so both draw from one budget accounting.
pub(crate) fn allocation_kib_for(width: u32, height: u32) -> Result<u32, SessionError> {
    allocation_kib(width, height)
}

/// Serialises every test in this crate that touches the process-wide render
/// budget — the native [`Screen`] tests and the [`crate::scale`] pipeline
/// tests alike. The budget is one static shared by every session in the test
/// binary, and the budget-pressure tests deliberately fill it, so without a
/// single common lock the two test modules would race for the same permits.
/// Poison recovery keeps a panicking test from cascading into the others.
#[cfg(test)]
pub(crate) static GLOBAL_BUDGET: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Acquire the shared test-budget lock (see [`GLOBAL_BUDGET`]).
#[cfg(test)]
pub(crate) fn guard_global_budget() -> std::sync::MutexGuard<'static, ()> {
    GLOBAL_BUDGET.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Screen {
    pub display: Display,
    /// The steady-state render reservation: one permit covering
    /// `allocation_kib` of the current desktop size. A resize holds this
    /// permit and the new size's permit simultaneously across the copy, so
    /// the old framebuffer — freed only by the copy — never loses its
    /// budget; the swap to the single new permit happens afterwards.
    permit: OwnedSemaphorePermit,
}

fn acquire(width: u32, height: u32) -> Result<OwnedSemaphorePermit, SessionError> {
    let kib = allocation_kib(width, height)?;
    budget().clone().try_acquire_many_owned(kib).map_err(|_| {
        SessionError::plugin(Status::ServerBusy, "VNC render memory budget exhausted.")
    })
}

impl Screen {
    pub fn new(width: u32, height: u32) -> Result<Self, SessionError> {
        let permit = acquire(width, height)?;
        Ok(Self {
            // The VNC per-side cap is this instance's clamp bound; sizes at
            // or under it (everything `acquire` accepted) pass through
            // unclipped.
            display: Display::new_with_max_dimension(width, height, MAX_DIMENSION),
            permit,
        })
    }

    /// Allow (or forbid) the lossy JPEG path on the framebuffer display; the
    /// plugin calls this with whether the client's handshake announced
    /// `image/jpeg`. Until then every band stays lossless PNG.
    pub fn set_jpeg_enabled(&mut self, enabled: bool) {
        self.display.set_jpeg_enabled(enabled);
    }

    pub fn size(&self) -> (u32, u32) {
        self.display.size()
    }

    /// Change the desktop size, peak-safe against the shared budget.
    ///
    /// The old permit stays held through the whole operation: [`Display::resize`]
    /// allocates the new framebuffer and copies the overlap before the old one
    /// is freed, so for a moment *both* RGBA buffers are alive (4 bytes/pixel
    /// each). Releasing the old permit first — the obvious reading of "resize"
    /// — would leave a large→small transient uncovered (a 5120x2880→64x48 copy
    /// peaks at ~56 MiB while the new size budgets 24 KiB) and would leave the
    /// still-displayed old image unbudgeted whenever validation or the new
    /// acquisition failed. Instead:
    ///
    /// 1. the new size is validated and its steady-state permit acquired
    ///    *before* the copy, on top of the still-held old permit;
    /// 2. the copy runs — the pair (8·old + 8·new KiB) is a provable
    ///    conservative upper bound on everything alive (old + new framebuffer
    ///    at 4 B/px each, plus each reservation's work headroom);
    /// 3. only after the copy completes — old framebuffer freed — is the old
    ///    permit released, leaving exactly the new steady state.
    ///
    /// A validation failure (out-of-policy geometry) or a budget failure leaves
    /// the original permit and the last usable screen untouched; the caller
    /// ends the session explicitly. A same-size resize is a no-op.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), SessionError> {
        if (width, height) == self.display.size() {
            return Ok(());
        }
        let extra = acquire(width, height)?;
        self.display.resize(width, height);
        // The copy is done and the old framebuffer is freed: release the old
        // reservation now (after the new one is safely held), never before.
        self.permit = extra;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malicious_desktop_sizes_are_rejected_before_allocation() {
        for size in [
            (0, 768),
            (1024, 0),
            (5121, 1), // over the VNC per-side cap
            (1, 5121),
            (5120, 3277), // 16,778,240 px — over the 2^24 pixel cap
            (u32::MAX, u32::MAX),
        ] {
            assert!(allocation_kib(size.0, size.1).is_err());
        }
        assert!(Screen::new(u32::MAX, u32::MAX).is_err());
        assert!(Screen::new(5120, 3277).is_err());
    }

    #[test]
    fn allowed_sizes_keep_the_historical_worst_case_bounds() {
        // The historical maximum keeps its exact allocation.
        assert_eq!(allocation_kib(4096, 4096).unwrap(), 128 * 1024);
        // 5K landscape and rotation: 14,745,600 px * 8 B / 1024 = 115,200 KiB.
        assert_eq!(allocation_kib(5120, 2880).unwrap(), 115_200);
        assert_eq!(allocation_kib(2880, 5120).unwrap(), 115_200);
        // The largest pixel-legal 5120-wide geometry: 16,773,120 px -> 131,040 KiB.
        assert_eq!(allocation_kib(5120, 3276).unwrap(), 131_040);
    }

    #[test]
    fn budget_is_shared_and_released_on_drop() {
        let budget = Arc::new(Semaphore::new(RENDER_BUDGET_KIB));
        let amount = allocation_kib(4096, 4096).unwrap();
        let a = budget.clone().try_acquire_many_owned(amount).unwrap();
        let b = budget.clone().try_acquire_many_owned(amount).unwrap();
        assert!(budget.clone().try_acquire_many_owned(1).is_err());
        drop(a);
        assert!(budget.clone().try_acquire_many_owned(amount).is_ok());
        drop(b);
    }

    #[test]
    fn budget_holds_two_5k_sessions_and_rejects_the_third() {
        let budget = Arc::new(Semaphore::new(RENDER_BUDGET_KIB));
        let amount = allocation_kib(5120, 2880).unwrap();
        let a = budget.clone().try_acquire_many_owned(amount).unwrap();
        // 2 x 115,200 = 230,400 KiB <= the 262,144 KiB budget.
        let _b = budget.clone().try_acquire_many_owned(amount).unwrap();
        // A third would need 345,600 KiB > the budget.
        assert!(budget.clone().try_acquire_many_owned(amount).is_err());
        drop(a);
        assert!(budget.clone().try_acquire_many_owned(amount).is_ok());
    }

    #[test]
    fn five_k_screen_is_built_at_full_size_without_clipping() {
        let _guard = guard_global_budget();
        let screen = Screen::new(5120, 2880).unwrap();
        assert_eq!(screen.size(), (5120, 2880));
    }

    #[test]
    fn rejection_explains_the_budget_and_geometry() {
        // The client-facing instruction is the standard plugin-error abort;
        // the reason and geometry live here, in the server log.
        let err = allocation_kib(5120, 4792).unwrap_err();
        match err {
            SessionError::Plugin { status, message } => {
                assert_eq!(status, Status::UpstreamError);
                assert!(message.contains("5120x4792"), "{message}");
                assert!(message.contains("exceeds"), "{message}");
            }
            other => panic!("expected a plugin error, got {other:?}"),
        }
    }

    #[test]
    fn resize_validates_and_keeps_the_screen_usable_size() {
        let _guard = guard_global_budget();
        let mut screen = Screen::new(64, 48).unwrap();
        screen.resize(128, 96).unwrap();
        assert_eq!(screen.size(), (128, 96));
        // The old 4096 side cap no longer applies to VNC: 5000x100 is legal.
        screen.resize(5000, 100).unwrap();
        assert_eq!(screen.size(), (5000, 100));
        // Rotating a 5K desktop is a legal resize (same pixel count).
        screen.resize(2880, 5120).unwrap();
        assert_eq!(screen.size(), (2880, 5120));
        // A same-size resize is a no-op (no budget churn).
        screen.resize(2880, 5120).unwrap();
        assert_eq!(screen.size(), (2880, 5120));
        // Out-of-policy resizes are rejected and the screen stays usable.
        assert!(screen.resize(5121, 100).is_err());
        assert!(screen.resize(5120, 3277).is_err());
        assert_eq!(screen.size(), (2880, 5120));
    }

    /// Large→small: the transient old+new framebuffer peak stays inside the
    /// budget (the old permit is held through the copy), and after the copy
    /// the excess is returned — the small screen's reservation is the only
    /// one left.
    #[test]
    fn resize_large_to_small_keeps_the_peak_budgeted_and_returns_the_excess() {
        let _guard = guard_global_budget();
        let mut screen = Screen::new(5120, 2880).unwrap();
        screen.resize(64, 48).unwrap();
        assert_eq!(screen.size(), (64, 48));
        // The 5K reservation is back: everything but the new 24 KiB is free.
        let free = budget().available_permits();
        assert_eq!(
            free as u32,
            (RENDER_BUDGET_KIB as u32) - allocation_kib(64, 48).unwrap()
        );
        // Dropping the screen returns its reservation in full.
        drop(screen);
        assert_eq!(budget().available_permits(), RENDER_BUDGET_KIB);
    }

    /// Budget failure during a resize: the original permit and the last
    /// usable screen stay untouched (the old image never loses its budget),
    /// and the resize succeeds once the budget frees up.
    #[test]
    fn resize_that_cannot_afford_the_new_size_keeps_the_original_permit() {
        let _guard = guard_global_budget();
        let mut screen = Screen::new(64, 48).unwrap();
        let held = allocation_kib(64, 48).unwrap();
        // Fill the budget down to a 1 KiB sliver.
        let blocker = budget()
            .clone()
            .try_acquire_many_owned((RENDER_BUDGET_KIB as u32) - held - 1)
            .unwrap();
        let err = screen.resize(1024, 768).unwrap_err();
        match err {
            SessionError::Plugin { status, .. } => {
                assert_eq!(status, Status::ServerBusy, "budget refusal");
            }
            other => panic!("expected a plugin error, got {other:?}"),
        }
        // The screen keeps its last usable size, and the original permit is
        // still held: only the 1 KiB sliver remains available.
        assert_eq!(screen.size(), (64, 48));
        assert_eq!(budget().available_permits(), 1);
        drop(blocker);
        screen.resize(1024, 768).unwrap();
        assert_eq!(screen.size(), (1024, 768));
    }

    /// Concurrency: two 5K sessions fit the shared budget and the third is
    /// refused; under a full budget a 5K→5K rotation resize is refused (the
    /// peak-safe order reserves the new size before the copy) with both
    /// screens intact, and dropping both returns the budget.
    #[test]
    fn concurrent_5k_sessions_and_a_rotation_under_a_full_budget() {
        let _guard = guard_global_budget();
        let mut a = Screen::new(5120, 2880).unwrap();
        let b = Screen::new(5120, 2880).unwrap();
        // 2 x 115,200 = 230,400 <= 262,144; the third would not fit.
        assert!(Screen::new(5120, 2880).is_err());
        // Rotating `a` needs the new 115,200 KiB reservation before the copy;
        // only 31,744 KiB are free, so it is refused — safely.
        assert!(a.resize(2880, 5120).is_err());
        assert_eq!(a.size(), (5120, 2880));
        assert_eq!(b.size(), (5120, 2880));
        drop(a);
        drop(b);
        assert_eq!(budget().available_permits(), RENDER_BUDGET_KIB);
        let c = Screen::new(2880, 5120).unwrap();
        assert_eq!(c.size(), (2880, 5120));
    }
}
