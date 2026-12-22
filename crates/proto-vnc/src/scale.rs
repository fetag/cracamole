//! VNC transport resolution scaling: a second, capped framebuffer that the
//! browser actually sees, resampled from the native RFB framebuffer.
//!
//! The native framebuffer ([`crate::screen::Screen`]) stays the RFB source of
//! truth — every update, `CopyRect` and `DesktopSize` is applied to it exactly
//! as before. This module adds an *output* framebuffer at a capped resolution
//! that the client receives: before a flush, the changed region of the native
//! framebuffer is **projected** (area-averaged) onto the output framebuffer,
//! and the output framebuffer is what gets flushed to the browser.
//!
//! Properties this design preserves (the review contract):
//!
//! * **Native framebuffer is RFB truth.** `CopyRect` / `DesktopSize` / every
//!   encoding is applied to the native layer unchanged; the output layer is a
//!   derived view. The output layer never receives the native layer's `copy`
//!   instructions — a source-copy region is resampled as ordinary pixels, so a
//!   scaled client can never misapply a source copy to output coordinates.
//! * **Incremental.** Only the native layer's changed region is resampled and
//!   re-encoded, with a filter-footprint margin, so small updates stay small
//!   (the bandwidth win is not cancelled by re-encoding the whole frame).
//! * **Exact-pixel dedup.** The incremental projection ([`ScalePipeline::project`])
//!   compares each resampled (or identity-copied, when the output equals the
//!   native size) row against the maintained output — the pixels the client
//!   last received — and marks dirty only the pixels that actually differ. A
//!   repeated identical frame, or a native change the resample washes out,
//!   produces no dirty pixels: nothing is encoded and nothing is sent. The
//!   full-resample paths (first frame, size / quality switch, necessary full
//!   repaint) never dedup — they re-emit the whole frame, because the client's
//!   canvas was just resized or reset.
//! * **Native fast path.** When scaling is off (or the output equals the
//!   native size) the native framebuffer is flushed directly — byte-for-byte
//!   the pre-scaling behaviour. (With a configured pipeline the output layer
//!   owns the flush even at native-equivalent size — see
//!   [`ScalePipeline::project`] — so a size change still reaches the client.)
//! * **Pointer mapping happens once, output→native.** The client sends
//!   coordinates in the *declared* (output) space; the single conversion here
//!   maps them onto native pixels (centre-of-pixel, integer arithmetic), and
//!   the result is clamped so stale or edge input can never leave the desktop.
//! * **Budget.** The second framebuffer is reserved from the *same* shared
//!   render semaphore as the native layer ([`crate::screen`]), so the native +
//!   scaled framebuffers of one session — and the resize peaks of both — stay
//!   inside the unchanged 256 MiB bound. The transient resample scratch (one
//!   output row) is far below the per-pixel encode headroom the reservation
//!   already carries.

use guac_display::{Display, Rect};
use guac_session::{SessionError, Status};
use tokio::sync::OwnedSemaphorePermit;

/// Transport quality mode, negotiated per session by an opt-in client.
///
/// This is *transport* quality — the resolution of the frames the browser
/// receives. It is orthogonal to the browser's CSS display mode (適合視窗 /
/// 原始大小), which only scales the received canvas on screen. In 原始大小
/// mode the browser shows the received frame pixels 1:1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScaleMode {
    /// Browser default: fit the display area (the client computes the target
    /// from the mount size × device pixel ratio), hard-capped at 2560×1440,
    /// never enlarging the source.
    Auto,
    /// Cap at the 2560×1440 class (orientation-matched).
    Qhd,
    /// Cap at the 1920×1080 class (orientation-matched).
    Fhd,
}

impl ScaleMode {
    /// Parse the wire token carried by the `vscale` control instruction.
    pub fn parse(token: &str) -> Option<Self> {
        match token {
            "auto" => Some(Self::Auto),
            "1440p" => Some(Self::Qhd),
            "1080p" => Some(Self::Fhd),
            _ => None,
        }
    }

    /// The wire token (for logs and tests).
    pub fn token(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Qhd => "1440p",
            Self::Fhd => "1080p",
        }
    }
}

/// Fixed caps for the named modes (landscape orientation; rotated to the
/// desktop's orientation by [`orientation_match`]).
const QHD_CAP: (u32, u32) = (2560, 1440);
const FHD_CAP: (u32, u32) = (1920, 1080);
/// The hard ceiling for `auto`: the output never exceeds the 2560×1440 class.
/// The user's cap ("最高 2K 就可以了"): a Web VNC session never receives a
/// 4K or native 5K frame, however large the mount or the device pixel ratio.
const AUTO_CAP: (u32, u32) = (2560, 1440);

/// Rotate a landscape cap `(cw, ch)` into the native desktop's orientation: a
/// portrait desktop gets the cap's short and long edges swapped, so a 1440p
/// cap on a rotated 5K panel yields 1440×2560 (long edge ↔ long edge) rather
/// than a letterboxed sliver.
fn orientation_match(cw: u32, ch: u32, native: (u32, u32)) -> (u32, u32) {
    if native.1 > native.0 {
        (ch, cw)
    } else {
        (cw, ch)
    }
}

/// The largest aspect-preserving rectangle that fits inside `cap` and never
/// enlarges `native`. Integer-ish via f64 (exact for these magnitudes), then
/// clamped so the result is within both the cap and the native size and at
/// least 1×1.
fn fit_within(native: (u32, u32), cap: (u32, u32)) -> (u32, u32) {
    let (nw, nh) = (native.0.max(1), native.1.max(1));
    let (cw, ch) = (cap.0.max(1), cap.1.max(1));
    let s = (1.0f64)
        .min(cw as f64 / nw as f64)
        .min(ch as f64 / nh as f64);
    let ow = ((nw as f64 * s).round() as u32).min(cw).min(nw).max(1);
    let oh = ((nh as f64 * s).round() as u32).min(ch).min(nh).max(1);
    (ow, oh)
}

/// Clamp an explicit output size into the native desktop (never larger) and to
/// at least 1×1 — the [`ScalePipeline::new_at`]/[`configure_at`] bound, used by
/// the budget ladder's degradation targets.
fn clamp_to_native(native: (u32, u32), ow: u32, oh: u32) -> (u32, u32) {
    (ow.clamp(1, native.0.max(1)), oh.clamp(1, native.1.max(1)))
}

/// The output resolution for a mode at a given native desktop size.
///
/// `auto_target` is the client-supplied bounding box for [`ScaleMode::Auto`]
/// (the mount area × device pixel ratio); it is clamped to the 2560×1440 hard
/// ceiling, so an arbitrarily large mount or device pixel ratio still receives
/// at most the cap. Every mode never enlarges the source.
pub fn output_size(native: (u32, u32), mode: ScaleMode, auto_target: (u32, u32)) -> (u32, u32) {
    match mode {
        ScaleMode::Qhd => fit_within(native, orientation_match(QHD_CAP.0, QHD_CAP.1, native)),
        ScaleMode::Fhd => fit_within(native, orientation_match(FHD_CAP.0, FHD_CAP.1, native)),
        ScaleMode::Auto => {
            let ceiling = orientation_match(AUTO_CAP.0, AUTO_CAP.1, native);
            let target = (
                auto_target.0.min(ceiling.0).max(1),
                auto_target.1.min(ceiling.1).max(1),
            );
            fit_within(native, target)
        }
    }
}

/// Expand `r` by `(mx, my)` pixels and clip to the `nw`×`nh` framebuffer.
fn expand_clip(r: &Rect, mx: u32, my: u32, nw: u32, nh: u32) -> Rect {
    let x0 = (r.x as i64 - i64::from(mx)).max(0);
    let y0 = (r.y as i64 - i64::from(my)).max(0);
    let x1 = (r.right() + i64::from(mx)).min(i64::from(nw));
    let y1 = (r.bottom() + i64::from(my)).min(i64::from(nh));
    if x1 <= x0 || y1 <= y0 {
        Rect::new(0, 0, 0, 0)
    } else {
        Rect::new(x0 as i32, y0 as i32, (x1 - x0) as u32, (y1 - y0) as u32)
    }
}

/// Map a native-space rectangle onto the output rectangle that covers it
/// (floor on the origin, ceil on the far edge, clamped to the output).
fn project_rect(n: &Rect, nw: u32, nh: u32, ow: u32, oh: u32) -> Rect {
    let a = n.x.max(0) as i64;
    let b = n.right().min(i64::from(nw));
    let c = n.y.max(0) as i64;
    let d = n.bottom().min(i64::from(nh));
    if b <= a || d <= c {
        return Rect::new(0, 0, 0, 0);
    }
    let ox0 = (a * i64::from(ow) / i64::from(nw)).max(0) as u32;
    let ox1 = (((b * i64::from(ow)) + i64::from(nw) - 1) / i64::from(nw)).min(i64::from(ow)) as u32;
    let oy0 = (c * i64::from(oh) / i64::from(nh)).max(0) as u32;
    let oy1 = (((d * i64::from(oh)) + i64::from(nh) - 1) / i64::from(nh)).min(i64::from(oh)) as u32;
    Rect::new(ox0 as i32, oy0 as i32, ox1 - ox0, oy1 - oy0)
}

/// The maximal runs of differing 4-byte pixels between two equal-length RGBA
/// row buffers: `(start, end)` pixel-index halves, `end` exclusive. The
/// comparison is exact (no sampling): a pixel belongs to a run when any of
/// its channels differs. Identical buffers yield no runs — the caller skips
/// the write and marks nothing dirty, which is the zero-traffic case of the
/// pipeline's exact-pixel dedup.
fn changed_runs(new: &[u8], old: &[u8]) -> Vec<(u32, u32)> {
    debug_assert_eq!(new.len(), old.len());
    debug_assert!(new.len().is_multiple_of(4));
    if new == old {
        return Vec::new();
    }
    let pixels = new.len() / 4;
    let mut runs = Vec::new();
    let mut start: Option<u32> = None;
    for i in 0..pixels {
        if new[i * 4..i * 4 + 4] != old[i * 4..i * 4 + 4] {
            if start.is_none() {
                start = Some(i as u32);
            }
        } else if let Some(s) = start.take() {
            runs.push((s, i as u32));
        }
    }
    if let Some(s) = start {
        runs.push((s, pixels as u32));
    }
    runs
}

/// The scaled output pipeline. Owns the second framebuffer and its reservation
/// on the shared render budget. See the module docs for the contract.
pub struct ScalePipeline {
    output: Display,
    permit: OwnedSemaphorePermit,
    mode: ScaleMode,
    auto_target: (u32, u32),
}

impl ScalePipeline {
    /// Create the pipeline at `mode`/`auto_target` for a `native`-sized
    /// desktop, reserving the output framebuffer from the shared budget.
    ///
    /// Fails (leaving nothing allocated) when the geometry is outside the VNC
    /// policy or the shared budget cannot hold the second framebuffer — the
    /// caller then keeps the session on the native path rather than failing it.
    pub fn new(
        native: (u32, u32),
        mode: ScaleMode,
        auto_target: (u32, u32),
        jpeg: bool,
    ) -> Result<Self, SessionError> {
        let (ow, oh) = output_size(native, mode, auto_target);
        let kib = crate::screen::allocation_kib_for(ow, oh)?;
        let permit = crate::screen::budget()
            .clone()
            .try_acquire_many_owned(kib)
            .map_err(|_| {
                SessionError::plugin(
                    Status::ServerBusy,
                    "VNC scaled-output render budget exhausted.",
                )
            })?;
        let mut output = Display::new_with_max_dimension(ow, oh, crate::screen::MAX_DIMENSION);
        output.set_jpeg_enabled(jpeg);
        Ok(Self {
            output,
            permit,
            mode,
            auto_target,
        })
    }

    /// Re-configure for a new mode/target/native size. Peak-safe: the new
    /// output reservation is acquired on top of the held one across the copy,
    /// and only swapped in afterwards; a validation or budget failure leaves
    /// the previous output framebuffer, mode and permit untouched.
    pub fn configure(
        &mut self,
        native: (u32, u32),
        mode: ScaleMode,
        auto_target: (u32, u32),
    ) -> Result<(), SessionError> {
        let (ow, oh) = output_size(native, mode, auto_target);
        if (ow, oh) == self.output.size() {
            // Same output geometry: just remember the new mode/target.
            self.mode = mode;
            self.auto_target = auto_target;
            return Ok(());
        }
        let kib = crate::screen::allocation_kib_for(ow, oh)?;
        let new_permit = crate::screen::budget()
            .clone()
            .try_acquire_many_owned(kib)
            .map_err(|_| {
                SessionError::plugin(
                    Status::ServerBusy,
                    "VNC scaled-output render budget exhausted.",
                )
            })?;
        // New reservation held on top of the old: resize (which copies the
        // overlap) and only then swap permits, so the transient old+new
        // framebuffer is covered.
        self.output.resize(ow, oh);
        self.mode = mode;
        self.auto_target = auto_target;
        self.permit = new_permit;
        Ok(())
    }

    /// The current output resolution.
    pub fn output_size(&self) -> (u32, u32) {
        self.output.size()
    }

    /// Create the pipeline at an explicit output size, clamped to the native
    /// desktop and to at least 1×1. This is the transport-scale budget ladder's
    /// degradation target: when the shared render budget cannot hold the
    /// requested output, the session shrinks to the next bounded size rather
    /// than leaking an over-cap (or native) frame. The recorded config is
    /// `Auto/(ow, oh)` so a later desktop resize reconfigures proportionally.
    pub fn new_at(native: (u32, u32), ow: u32, oh: u32, jpeg: bool) -> Result<Self, SessionError> {
        let (ow, oh) = clamp_to_native(native, ow, oh);
        let kib = crate::screen::allocation_kib_for(ow, oh)?;
        let permit = crate::screen::budget()
            .clone()
            .try_acquire_many_owned(kib)
            .map_err(|_| {
                SessionError::plugin(
                    Status::ServerBusy,
                    "VNC scaled-output render budget exhausted.",
                )
            })?;
        let mut output = Display::new_with_max_dimension(ow, oh, crate::screen::MAX_DIMENSION);
        output.set_jpeg_enabled(jpeg);
        Ok(Self {
            output,
            permit,
            mode: ScaleMode::Auto,
            auto_target: (ow, oh),
        })
    }

    /// Re-configure to an explicit output size (the ladder's degradation step
    /// on an existing pipeline). Peak-safe like [`ScalePipeline::configure`]:
    /// the new reservation is held on top of the old across the resize, and a
    /// budget or validation failure leaves the previous output untouched.
    pub fn configure_at(
        &mut self,
        native: (u32, u32),
        ow: u32,
        oh: u32,
    ) -> Result<(), SessionError> {
        let (ow, oh) = clamp_to_native(native, ow, oh);
        if (ow, oh) == self.output.size() {
            return Ok(());
        }
        let kib = crate::screen::allocation_kib_for(ow, oh)?;
        let new_permit = crate::screen::budget()
            .clone()
            .try_acquire_many_owned(kib)
            .map_err(|_| {
                SessionError::plugin(
                    Status::ServerBusy,
                    "VNC scaled-output render budget exhausted.",
                )
            })?;
        self.output.resize(ow, oh);
        self.mode = ScaleMode::Auto;
        self.auto_target = (ow, oh);
        self.permit = new_permit;
        Ok(())
    }

    /// The active mode and auto target (for the session's pointer mapping and
    /// change detection).
    pub fn config(&self) -> (ScaleMode, (u32, u32)) {
        (self.mode, self.auto_target)
    }

    pub fn output(&self) -> &Display {
        &self.output
    }

    pub fn output_mut(&mut self) -> &mut Display {
        &mut self.output
    }

    pub fn set_jpeg_enabled(&mut self, enabled: bool) {
        self.output.set_jpeg_enabled(enabled);
    }

    /// Incremental projection with exact-pixel dedup: take the native layer's
    /// changed region, expand it by the resampling filter's footprint, and
    /// area-average just that region onto the output layer — marking dirty
    /// only the output pixels that **actually differ** from the maintained
    /// output (what the client last received). A repeated identical frame, or
    /// a native change that the resample washes out (e.g. a sub-box pixel
    /// shift that does not move an area average), therefore produces no dirty
    /// pixels at all: nothing is encoded and nothing is sent. Nothing else
    /// changes: partial updates stay incremental (only the projected region is
    /// resampled), and the first frame / size / quality switches go through
    /// [`resample_full`], which always marks the whole output dirty.
    pub fn project(&mut self, native: &mut Display) {
        let Some(bounds) = native.take_dirty_bounds() else {
            return;
        };
        let (nw, nh) = native.size();
        let (ow, oh) = self.output.size();
        if (ow, oh) == (nw, nh) {
            // Output equals native: the projection is the identity, but the
            // pipeline still owns the flush (round 7: a configured pipeline
            // carries a size change to the client), so the pixels must be
            // copied onto the maintained output here — marking the whole dirty
            // box without copying (the old behaviour) would flush stale
            // pixels. Copy row by row and mark only the pixels that actually
            // differ, exactly like the resampled path.
            self.identity_project(native, bounds);
            return;
        }
        // Footprint margin: one output box plus slack, in native pixels. Any
        // output pixel whose source box intersects the dirty region lies
        // within the expanded region's projection.
        let mx = nw.div_ceil(ow) + 2;
        let my = nh.div_ceil(oh) + 2;
        let expanded = expand_clip(&bounds, mx, my, nw, nh);
        let out_rect = project_rect(&expanded, nw, nh, ow, oh);
        self.resample_region(native, out_rect, true);
    }

    /// Full resample of the whole output layer from the native layer, and a
    /// clear of the native dirty state. Used after a desktop resize or a mode
    /// change, where every output pixel must reflect the new geometry: the
    /// flush that follows re-emits the `size` and a full frame, so this path
    /// never dedups (the client's canvas was just resized/reset and must be
    /// redrawn pixel by pixel).
    pub fn resample_full(&mut self, native: &mut Display) {
        native.take_dirty_bounds();
        let (ow, oh) = self.output.size();
        let full = Rect::new(0, 0, ow, oh);
        self.resample_region(native, full, false);
    }

    /// Identity projection for an output that equals the native size: copy
    /// the dirty region's rows onto the maintained output, writing and marking
    /// only the pixels that actually differ (the dedup contract of
    /// [`project`]). The copy is the resample's identity — each output pixel
    /// IS the native pixel it covers — so no area averaging happens here.
    fn identity_project(&mut self, native: &mut Display, bounds: Rect) {
        let (ow, oh) = self.output.size();
        let (nw, nh) = native.size();
        let bounds = bounds.clip_to(ow.min(nw), oh.min(nh));
        if bounds.is_empty() {
            return;
        }
        let x0 = bounds.x.max(0) as u32;
        let x1 = bounds.right().min(i64::from(nw)) as u32;
        let y0 = bounds.y.max(0) as u32;
        let y1 = bounds.bottom().min(i64::from(nh)) as u32;
        let width = (x1 - x0) as usize;
        if width == 0 || y1 <= y0 {
            return;
        }
        let nf = native.framebuffer();
        let mut row = vec![0u8; width * 4];
        for oy in y0..y1 {
            let src = (oy as usize * nw as usize + x0 as usize) * 4;
            row.copy_from_slice(&nf[src..src + width * 4]);
            // The framebuffer is opaque; force alpha exactly like
            // `put_row_raw` so the comparison sees the written bytes. The
            // alpha byte of each RGBA pixel is at index 3, 7, 11, …
            row.iter_mut().skip(3).step_by(4).for_each(|b| *b = 255);
            let runs = {
                let ofb = self.output.framebuffer();
                let base = (oy as usize * ow as usize + x0 as usize) * 4;
                changed_runs(&row, &ofb[base..base + width * 4])
            };
            if runs.is_empty() {
                // Identical row: the maintained output already matches — skip
                // the write and mark nothing (this is the zero-traffic case
                // for a repeated identical frame).
                continue;
            }
            self.output.put_row_raw(x0, oy, &row);
            for (s, e) in runs {
                self.output
                    .mark_dirty(Rect::new(x0 as i32 + s as i32, oy as i32, e - s, 1));
            }
        }
    }

    /// Area-average `native` onto the output layer for the output region
    /// `out`. Each output pixel averages exactly the native box it covers
    /// (integer tiling: output pixel `ox` covers native x
    /// `[floor(ox*nw/ow), floor((ox+1)*nw/ow))`), so the result is a proper
    /// area resample with no aliasing and no reliance on neighbour pixels.
    ///
    /// With `dedup`, each resampled row is compared against the maintained
    /// output before it is written: identical rows are skipped, and a row
    /// that differs marks only its changed pixel runs dirty (the exact-pixel
    /// dedup of [`project`]). With `!dedup` (the [`resample_full`] path) the
    /// whole region is written and marked dirty unconditionally.
    fn resample_region(&mut self, native: &Display, out: Rect, dedup: bool) {
        let (ow, oh) = self.output.size();
        let out = out.clip_to(ow, oh);
        if out.is_empty() {
            return;
        }
        let (nw, nh) = native.size();
        let nf = native.framebuffer();
        let y0 = out.y.max(0) as u32;
        let y1 = out.bottom().min(i64::from(oh)) as u32;
        // Transient scratch: one output row. Far below the per-pixel encode
        // headroom the output reservation already carries.
        let mut row = vec![0u8; out.w as usize * 4];
        for oy in y0..y1 {
            let ny0 = (oy * nh) / oh;
            let ny1 = (((oy + 1) * nh) / oh).max(ny0 + 1).min(nh);
            for ox_local in 0..out.w {
                let ox = out.x as u32 + ox_local;
                let nx0 = (ox * nw) / ow;
                let nx1 = (((ox + 1) * nw) / ow).max(nx0 + 1).min(nw);
                let mut sr = 0u64;
                let mut sg = 0u64;
                let mut sb = 0u64;
                for y in ny0..ny1 {
                    let base = (y * nw) as usize;
                    for x in nx0..nx1 {
                        let o = (base + x as usize) * 4;
                        sr += nf[o] as u64;
                        sg += nf[o + 1] as u64;
                        sb += nf[o + 2] as u64;
                    }
                }
                let area = ((nx1 - nx0) * (ny1 - ny0)) as u64;
                let li = ox_local as usize * 4;
                row[li] = (sr / area) as u8;
                row[li + 1] = (sg / area) as u8;
                row[li + 2] = (sb / area) as u8;
                // The framebuffer is opaque: alpha is forced to 255 exactly
                // like `put_row_raw`, so the native alpha channel never
                // leaks into the output (and a dedup comparison sees the
                // bytes the write would produce).
                row[li + 3] = 255;
            }
            if dedup {
                let runs = {
                    let ofb = self.output.framebuffer();
                    let base = (oy as usize * ow as usize + out.x as usize) * 4;
                    let end = base + out.w as usize * 4;
                    changed_runs(&row, &ofb[base..end])
                };
                if runs.is_empty() {
                    continue; // identical row: nothing to write, nothing dirty
                }
                self.output.put_row_raw(out.x as u32, oy, &row);
                for (s, e) in runs {
                    self.output
                        .mark_dirty(Rect::new(out.x + s as i32, oy as i32, e - s, 1));
                }
            } else {
                self.output.put_row_raw(out.x as u32, oy, &row);
            }
        }
        if !dedup {
            self.output.mark_dirty(out);
        }
    }

    /// Map one pointer coordinate from the declared (output) space onto the
    /// native desktop, once, with integer proportional arithmetic, clamped to
    /// the native bounds. Delegates to [`map_output_to_native`].
    pub fn map_point(&self, x: i32, y: i32, native: (u32, u32)) -> (i32, i32) {
        map_output_to_native(x, y, self.output.size(), native)
    }
}

/// Map a pointer from the declared (output) space onto the native desktop,
/// once, per axis. `output` is the resolution the server declared (the size
/// the client's canvas is); `native` is the desktop size. Integer-only, so a
/// non-integer scale factor is exact; the result is clamped into the native
/// bounds so stale or edge input can never leave the desktop. Exposed as a
/// free function so the session's input handler can map with the current
/// output size even while the pipeline itself lives on the message loop.
pub fn map_output_to_native(x: i32, y: i32, output: (u32, u32), native: (u32, u32)) -> (i32, i32) {
    (
        map_axis(x, output.0, native.0),
        map_axis(y, output.1, native.1),
    )
}

/// Map one axis: the output coordinate `v` — a position in `[0, out]`, the
/// client may send exactly `out` at the display edge — onto the native axis
/// proportionally (`round(v * nat / out)`, integer-only so a non-integer
/// scale factor is exact), clamped into `[0, nat-1]`. The origin maps to the
/// origin, the far edge clamps onto the last native pixel, stale or negative
/// input clamps to 0, and the result is monotonic with bounded steps.
fn map_axis(v: i32, out: u32, nat: u32) -> i32 {
    let out = i64::from(out.max(1));
    let nat = i64::from(nat.max(1));
    let vf = i64::from(v);
    // round(vf * nat / out) without floating point: (2*vf*nat + out) / (2*out).
    let r = (vf.saturating_mul(nat).saturating_mul(2) + out) / (out * 2);
    r.clamp(0, nat - 1) as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    use guac_display::Rect;

    /// Serialises the tests that touch the process-wide render budget — the
    /// same lock the native screen tests use, so the two modules cannot race
    /// for the shared permits.
    fn guard_global_budget() -> std::sync::MutexGuard<'static, ()> {
        crate::screen::guard_global_budget()
    }

    /// A deterministic, colourful native pattern that distinguishes every
    /// pixel (so a resample error is never masked by uniform content).
    fn paint_pattern(d: &mut Display, w: u32, h: u32) {
        for y in 0..h {
            for x in 0..w {
                let r = (x * 7 + y * 13) % 256;
                let g = (x * 3 + y * 29) % 256;
                let b = (x * 11 + y * 5) % 256;
                d.put_pixel_raw(x, y, [r as u8, g as u8, b as u8, 255]);
            }
        }
    }

    /// Reference area-average resample (independent of the pipeline) used to
    /// check the pipeline's incremental projection leaves no stale pixel.
    fn reference_resample(native: &Display, ow: u32, oh: u32) -> Vec<u8> {
        let (nw, nh) = native.size();
        let nf = native.framebuffer();
        let mut out = vec![0u8; (ow * oh * 4) as usize];
        for oy in 0..oh {
            let ny0 = (oy * nh) / oh;
            let ny1 = (((oy + 1) * nh) / oh).max(ny0 + 1).min(nh);
            for ox in 0..ow {
                let nx0 = (ox * nw) / ow;
                let nx1 = (((ox + 1) * nw) / ow).max(nx0 + 1).min(nw);
                let mut sr = 0u64;
                let mut sg = 0u64;
                let mut sb = 0u64;
                let mut sa = 0u64;
                for y in ny0..ny1 {
                    let base = (y * nw) as usize;
                    for x in nx0..nx1 {
                        let o = (base + x as usize) * 4;
                        sr += nf[o] as u64;
                        sg += nf[o + 1] as u64;
                        sb += nf[o + 2] as u64;
                        sa += nf[o + 3] as u64;
                    }
                }
                let area = ((nx1 - nx0) * (ny1 - ny0)) as u64;
                let o = ((oy * ow + ox) * 4) as usize;
                out[o] = (sr / area) as u8;
                out[o + 1] = (sg / area) as u8;
                out[o + 2] = (sb / area) as u8;
                out[o + 3] = (sa / area) as u8;
            }
        }
        out
    }

    #[test]
    fn output_size_respects_caps_and_never_enlarges() {
        // 5K landscape: each named mode lands on its cap class.
        let five_k = (5120, 2880);
        assert_eq!(output_size(five_k, ScaleMode::Qhd, (0, 0)), (2560, 1440));
        assert_eq!(output_size(five_k, ScaleMode::Fhd, (0, 0)), (1920, 1080));
        // Auto with a target at the cap class lands on the cap.
        assert_eq!(
            output_size(five_k, ScaleMode::Auto, (2560, 1440)),
            (2560, 1440)
        );
        // Rotated 5K: the cap's long/short edges follow the desktop.
        let portrait = (2880, 5120);
        assert_eq!(output_size(portrait, ScaleMode::Qhd, (0, 0)), (1440, 2560));
        assert_eq!(output_size(portrait, ScaleMode::Fhd, (0, 0)), (1080, 1920));
        assert_eq!(
            output_size(portrait, ScaleMode::Auto, (1440, 2560)),
            (1440, 2560)
        );
        // A small desktop is never enlarged even under a generous cap.
        let small = (1024, 768);
        assert_eq!(output_size(small, ScaleMode::Qhd, (0, 0)), small);
        assert_eq!(output_size(small, ScaleMode::Fhd, (0, 0)), small);
        assert_eq!(output_size(small, ScaleMode::Auto, (9999, 9999)), small);
    }

    #[test]
    fn auto_hard_caps_an_oversized_request_at_1440p() {
        // The user cap: however large the client target (an arbitrary high
        // device pixel ratio or a huge mount), the received frame never
        // exceeds the 2560x1440 class — and never the 4K/native desktop.
        let four_k = (3840, 2160);
        let five_k = (5120, 2880);
        assert_eq!(
            output_size(five_k, ScaleMode::Auto, (9999, 9999)),
            (2560, 1440)
        );
        assert_eq!(
            output_size(five_k, ScaleMode::Auto, (u32::MAX, u32::MAX)),
            (2560, 1440)
        );
        // A 4K desktop must not pass 4K through: the cap holds below it.
        assert_eq!(
            output_size(four_k, ScaleMode::Auto, (9999, 9999)),
            (2560, 1440)
        );
        // Portrait: the cap swaps the long/short edges with the desktop.
        let portrait = (2880, 5120);
        assert_eq!(
            output_size(portrait, ScaleMode::Auto, (9999, 9999)),
            (1440, 2560)
        );
        // A realistic high-DPR mount (e.g. 1920x1080 CSS at DPR 4) is clamped
        // to the cap, never past it.
        assert_eq!(
            output_size(five_k, ScaleMode::Auto, (7680, 4320)),
            (2560, 1440)
        );
        // The named modes are capped identically regardless of the target
        // (they ignore it), so an oversized target cannot lift them either.
        assert_eq!(
            output_size(five_k, ScaleMode::Qhd, (9999, 9999)),
            (2560, 1440)
        );
        assert_eq!(
            output_size(five_k, ScaleMode::Fhd, (9999, 9999)),
            (1920, 1080)
        );
    }

    #[test]
    fn mode_tokens_round_trip() {
        for token in ["auto", "1440p", "1080p"] {
            let mode = ScaleMode::parse(token).expect(token);
            assert_eq!(mode.token(), token);
        }
        // The native / 4K options are gone: the Web transport is hard-capped.
        assert!(ScaleMode::parse("native").is_none());
        assert!(ScaleMode::parse("4k").is_none());
        assert!(ScaleMode::parse("2160p").is_none());
        assert!(ScaleMode::parse("").is_none());
    }

    #[test]
    fn full_resample_matches_the_reference_area_average() {
        let _guard = guard_global_budget();
        let native_size = (640, 480);
        let out_size = (160, 120);
        let mut native = Display::new_with_max_dimension(native_size.0, native_size.1, 5120);
        paint_pattern(&mut native, native_size.0, native_size.1);
        let mut pipe = ScalePipeline::new(native_size, ScaleMode::Auto, out_size, false).unwrap();
        assert_eq!(pipe.output_size(), out_size);
        pipe.resample_full(&mut native);
        let expected = reference_resample(&native, out_size.0, out_size.1);
        assert_eq!(pipe.output().framebuffer(), expected.as_slice());
    }

    #[test]
    fn incremental_projection_matches_a_full_resample_after_arbitrary_updates() {
        let _guard = guard_global_budget();
        let native_size = (320, 240);
        let out_size = (128, 96);
        let mut native = Display::new_with_max_dimension(native_size.0, native_size.1, 5120);
        paint_pattern(&mut native, native_size.0, native_size.1);
        let mut pipe = ScalePipeline::new(native_size, ScaleMode::Auto, out_size, false).unwrap();
        pipe.resample_full(&mut native);
        // A series of partial updates and copies; after each, the output must
        // equal a fresh full resample (no stale pixel anywhere).
        let mut rng = 0x1234_5678u32;
        for round in 0..40 {
            // Random partial repaint.
            let rw = 8 + rng % 64;
            let rh = 8 + rng % 48;
            let rx = rng % (native_size.0 - rw);
            let ry = (rng / 7) % (native_size.1 - rh);
            paint_region(&mut native, rx, ry, rw, rh, &mut rng);
            // Sometimes a CopyRect scroll (records a CopyOp, marks no span).
            if round % 5 == 0 {
                native.copy_rect(Rect::new(0, 0, 60, 40), 100, 60);
            }
            pipe.project(&mut native);
            let expected = reference_resample(&native, out_size.0, out_size.1);
            assert_eq!(
                pipe.output().framebuffer(),
                expected.as_slice(),
                "round {round}: incremental projection diverged from full resample"
            );
        }
    }

    fn paint_region(d: &mut Display, x: u32, y: u32, w: u32, h: u32, rng: &mut u32) {
        for dy in 0..h {
            for dx in 0..w {
                *rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let r = (*rng % 256) as u8;
                let g = (*rng % 256) as u8;
                let b = (*rng % 256) as u8;
                d.put_pixel_raw(x + dx, y + dy, [r, g, b, 255]);
            }
        }
        // put_pixel_raw does not mark dirty; a real RFB draw does, so the
        // projection has a changed region to take.
        d.mark_dirty(Rect::new(x as i32, y as i32, w, h));
    }

    #[test]
    fn projection_covers_a_full_frame_dirty_region() {
        let _guard = guard_global_budget();
        let native_size = (256, 192);
        let out_size = (128, 96);
        let mut native = Display::new_with_max_dimension(native_size.0, native_size.1, 5120);
        paint_pattern(&mut native, native_size.0, native_size.1);
        let mut pipe = ScalePipeline::new(native_size, ScaleMode::Auto, out_size, false).unwrap();
        pipe.resample_full(&mut native);
        // Repaint the entire native framebuffer, then a single project must
        // bring the whole output in line.
        paint_pattern(&mut native, native_size.0, native_size.1);
        native.mark_dirty(Rect::new(0, 0, native_size.0, native_size.1));
        pipe.project(&mut native);
        let expected = reference_resample(&native, out_size.0, out_size.1);
        assert_eq!(pipe.output().framebuffer(), expected.as_slice());
    }

    #[test]
    fn pointer_mapping_is_bounded_and_hits_the_corners() {
        let _guard = guard_global_budget();
        let native_size = (5120, 2880);
        let pipe = ScalePipeline::new(native_size, ScaleMode::Fhd, (0, 0), false).unwrap();
        let (ow, oh) = pipe.output_size();
        assert_eq!((ow, oh), (1920, 1080));
        // The origin maps to the origin; the far edge (the client may send a
        // coordinate of exactly `out` at the display edge) clamps onto the
        // last native pixel — never outside.
        assert_eq!(pipe.map_point(0, 0, native_size), (0, 0));
        assert_eq!(
            pipe.map_point(ow as i32, oh as i32, native_size),
            (native_size.0 as i32 - 1, native_size.1 as i32 - 1)
        );
        // Stale / out-of-range input is clamped onto the desktop.
        let (xc, yc) = pipe.map_point(999_999, -50, native_size);
        assert!(xc < native_size.0 as i32 && xc >= 0 && yc >= 0 && yc < native_size.1 as i32);
        // Non-integer ratio (5120x2880 -> 1920x1080 is 8/3 per axis): the
        // mapping is monotonic and in bounds across the whole axis, and a
        // step of one output pixel never jumps more than one output pixel's
        // worth of native pixels (no drift, no wrap).
        let step = (native_size.0 / ow + 2) as i32;
        let mut prev = 0;
        for v in 0..=ow {
            let (mx, _) = pipe.map_point(v as i32, 0, native_size);
            assert!(mx >= 0 && mx < native_size.0 as i32, "oob at {v}: {mx}");
            assert!(mx >= prev, "non-monotonic at {v}");
            assert!(mx - prev <= step, "jump too large at {v}: {prev} -> {mx}");
            prev = mx;
        }
        // Same for the vertical axis.
        let vstep = (native_size.1 / oh + 2) as i32;
        let mut prev = 0;
        for v in 0..=oh {
            let (_, my) = pipe.map_point(0, v as i32, native_size);
            assert!(my >= 0 && my < native_size.1 as i32, "oob at {v}: {my}");
            assert!(my >= prev, "non-monotonic at {v}");
            assert!(my - prev <= vstep, "jump too large at {v}");
            prev = my;
        }
    }

    #[test]
    fn configure_resizes_peak_safely_and_keeps_the_screen_usable() {
        let _guard = guard_global_budget();
        let native_size = (5120, 2880);
        let mut pipe = ScalePipeline::new(native_size, ScaleMode::Fhd, (0, 0), false).unwrap();
        assert_eq!(pipe.output_size(), (1920, 1080));
        // Switch to 1440p: the output grows to 2560x1440.
        pipe.configure(native_size, ScaleMode::Qhd, (0, 0)).unwrap();
        assert_eq!(pipe.output_size(), (2560, 1440));
        // Auto with an oversized target clamps to the 1440p cap (never 4K/5K).
        pipe.configure(native_size, ScaleMode::Auto, (9999, 9999))
            .unwrap();
        assert_eq!(pipe.output_size(), (2560, 1440));
        // Back to 1080p.
        pipe.configure(native_size, ScaleMode::Fhd, (0, 0)).unwrap();
        assert_eq!(pipe.output_size(), (1920, 1080));
    }

    #[test]
    fn resample_after_native_resize_reflects_the_new_geometry() {
        let _guard = guard_global_budget();
        let mut native = Display::new_with_max_dimension(640, 480, 5120);
        paint_pattern(&mut native, 640, 480);
        let mut pipe = ScalePipeline::new((640, 480), ScaleMode::Auto, (160, 120), false).unwrap();
        pipe.resample_full(&mut native);
        assert_eq!(pipe.output_size(), (160, 120));
        // Native resizes; the pipeline re-configures and re-samples.
        native.resize(320, 240);
        pipe.configure((320, 240), ScaleMode::Auto, (160, 120))
            .unwrap();
        pipe.resample_full(&mut native);
        assert_eq!(pipe.output_size(), (160, 120));
        let expected = reference_resample(&native, 160, 120);
        assert_eq!(pipe.output().framebuffer(), expected.as_slice());
    }

    /// The equal-native-size regression, pinned. A configured pipeline owns
    /// the flush even when the output equals the native size, so the
    /// identity projection MUST copy the changed pixels onto the maintained
    /// output — the old branch only marked the dirty box, which made the
    /// flush encode stale pixels (the content of the last full resample).
    #[test]
    fn equal_size_projection_copies_pixels_and_marks_only_changes() {
        let _guard = guard_global_budget();
        let size = (64, 48);
        let mut native = Display::new_with_max_dimension(size.0, size.1, 5120);
        paint_pattern(&mut native, size.0, size.1);
        // A small desktop under a generous cap: the output equals native.
        let mut pipe = ScalePipeline::new(size, ScaleMode::Qhd, (0, 0), false).unwrap();
        assert_eq!(pipe.output_size(), size);
        pipe.resample_full(&mut native);
        assert_eq!(pipe.output().framebuffer(), native.framebuffer());
        pipe.output_mut().take_dirty_bounds(); // the first flush consumed it
                                               // A normal colour update at equal size must land in the output.
        native.fill_rect(Rect::new(10, 10, 20, 12), [255, 0, 0, 255]);
        pipe.project(&mut native);
        assert_eq!(
            pipe.output().framebuffer(),
            native.framebuffer(),
            "the equal-size projection must copy the updated pixels"
        );
        // Only the changed box is dirty — exactly the update's footprint.
        let bounds = pipe
            .output_mut()
            .take_dirty_bounds()
            .expect("the colour update is dirty");
        assert_eq!((bounds.x, bounds.y, bounds.w, bounds.h), (10, 10, 20, 12));
    }

    /// A repeated identical frame (the RFB server re-sending the same pixels)
    /// marks nothing dirty: nothing is encoded and nothing is sent. Covers
    /// the equal-size identity path; the resampled path is covered by
    /// [`a_change_the_resample_washes_out_sends_nothing`].
    #[test]
    fn repeated_identical_frames_mark_nothing_dirty() {
        let _guard = guard_global_budget();
        let size = (96, 64);
        let mut native = Display::new_with_max_dimension(size.0, size.1, 5120);
        paint_pattern(&mut native, size.0, size.1);
        let mut pipe = ScalePipeline::new(size, ScaleMode::Fhd, (0, 0), false).unwrap();
        assert_eq!(pipe.output_size(), size, "equal-size identity path");
        pipe.resample_full(&mut native);
        pipe.output_mut().take_dirty_bounds(); // the first frame went out
        for round in 0..5 {
            // The decoder re-paints the identical pixels and marks the rect
            // (put_pixel_raw does not mark; a real draw does).
            paint_pattern(&mut native, size.0, size.1);
            native.mark_dirty(Rect::new(0, 0, size.0, size.1));
            pipe.project(&mut native);
            assert!(
                pipe.output_mut().take_dirty_bounds().is_none(),
                "round {round}: an identical frame must mark nothing dirty"
            );
        }
        // The maintained output still matches the native truth byte for byte.
        assert_eq!(pipe.output().framebuffer(), native.framebuffer());
    }

    /// A native change the resample washes out (one pixel of a 4x4 box
    /// brightened by 3: the area average 3/16 truncates to the same value)
    /// sends nothing; a change that survives (the same pixel to full white:
    /// average 255/16 = 15) marks exactly its one output pixel.
    #[test]
    fn a_change_the_resample_washes_out_sends_nothing() {
        let _guard = guard_global_budget();
        let native_size = (64, 64);
        let out_size = (16, 16); // each output pixel averages a 4x4 box
        let mut native = Display::new_with_max_dimension(native_size.0, native_size.1, 5120);
        native.fill_rect(Rect::new(0, 0, 64, 64), [0, 0, 0, 255]);
        let mut pipe = ScalePipeline::new(native_size, ScaleMode::Auto, out_size, false).unwrap();
        assert_eq!(pipe.output_size(), out_size);
        pipe.resample_full(&mut native);
        pipe.output_mut().take_dirty_bounds();
        // Washed out: the output pixel value is unchanged.
        native.put_pixel_raw(4, 4, [3, 3, 3, 255]);
        native.mark_dirty(Rect::new(4, 4, 1, 1));
        pipe.project(&mut native);
        assert!(
            pipe.output_mut().take_dirty_bounds().is_none(),
            "a washed-out change must mark nothing dirty"
        );
        // Surviving: the same pixel at full white moves the average.
        native.put_pixel_raw(4, 4, [255, 255, 255, 255]);
        native.mark_dirty(Rect::new(4, 4, 1, 1));
        pipe.project(&mut native);
        let bounds = pipe
            .output_mut()
            .take_dirty_bounds()
            .expect("a surviving change marks its output pixel");
        assert_eq!(
            (bounds.x, bounds.y, bounds.w, bounds.h),
            (1, 1, 1, 1),
            "only the one output pixel whose box contains the change"
        );
        assert_eq!(pipe.output().pixel(1, 1).unwrap()[0], 15);
    }

    /// CopyRect semantics are unchanged by the dedup: the native move is
    /// applied to the native layer, the output receives the moved pixels
    /// resampled as ordinary pixels (never a copy instruction), and the
    /// result equals a fresh full resample.
    #[test]
    fn copy_rect_projection_moves_resampled_pixels() {
        let _guard = guard_global_budget();
        let native_size = (64, 48);
        let out_size = (32, 24);
        let mut native = Display::new_with_max_dimension(native_size.0, native_size.1, 5120);
        paint_pattern(&mut native, 64, 48);
        let mut pipe = ScalePipeline::new(native_size, ScaleMode::Auto, out_size, false).unwrap();
        pipe.resample_full(&mut native);
        pipe.output_mut().take_dirty_bounds();
        // A replayable CopyRect (source and destination clean since the take
        // above): recorded as a CopyOp, which take_dirty_bounds reports.
        native.copy_rect(Rect::new(0, 0, 16, 12), 32, 24);
        pipe.project(&mut native);
        let expected = reference_resample(&native, out_size.0, out_size.1);
        assert_eq!(
            pipe.output().framebuffer(),
            expected.as_slice(),
            "the output must equal a fresh full resample after the copy"
        );
        let bounds = pipe
            .output_mut()
            .take_dirty_bounds()
            .expect("the move changed output pixels");
        // The destination (32,24 16x12) maps to output (16,12 8x6); the
        // source's output footprint is unchanged by the move, so only the
        // destination region is dirty.
        assert_eq!((bounds.x, bounds.y, bounds.w, bounds.h), (16, 12, 8, 6));
    }

    /// A size / quality switch still marks the whole output dirty (no dedup):
    /// the client's canvas was resized and must be redrawn pixel by pixel.
    #[test]
    fn size_switch_still_marks_the_whole_output_dirty() {
        let _guard = guard_global_budget();
        let native_size = (64, 48);
        let mut native = Display::new_with_max_dimension(native_size.0, native_size.1, 5120);
        paint_pattern(&mut native, 64, 48);
        let mut pipe = ScalePipeline::new(native_size, ScaleMode::Auto, (32, 24), false).unwrap();
        pipe.resample_full(&mut native);
        pipe.output_mut().take_dirty_bounds();
        // Quality switch to a smaller output.
        pipe.configure(native_size, ScaleMode::Auto, (16, 12))
            .unwrap();
        assert_eq!(pipe.output_size(), (16, 12));
        pipe.resample_full(&mut native);
        let bounds = pipe
            .output_mut()
            .take_dirty_bounds()
            .expect("a size switch repaints everything");
        assert_eq!((bounds.x, bounds.y, bounds.w, bounds.h), (0, 0, 16, 12));
        let expected = reference_resample(&native, 16, 12);
        assert_eq!(pipe.output().framebuffer(), expected.as_slice());
    }

    /// A cursor-like small change marks exactly its own output runs — the
    /// incremental contract survives the dedup: small updates stay small and
    /// nothing outside the changed region is re-encoded.
    #[test]
    fn a_small_changed_region_marks_only_its_own_output_runs() {
        let _guard = guard_global_budget();
        let native_size = (320, 240);
        let out_size = (160, 120); // each output pixel averages a 2x2 box
        let mut native = Display::new_with_max_dimension(native_size.0, native_size.1, 5120);
        native.fill_rect(Rect::new(0, 0, 320, 240), [0, 0, 0, 255]);
        let mut pipe = ScalePipeline::new(native_size, ScaleMode::Auto, out_size, false).unwrap();
        pipe.resample_full(&mut native);
        pipe.output_mut().take_dirty_bounds();
        // An 8x8 native block brightens: it covers output pixels (50..54,
        // 50..54), each box entirely inside the block.
        native.fill_rect(Rect::new(100, 100, 8, 8), [255, 255, 255, 255]);
        pipe.project(&mut native);
        let bounds = pipe
            .output_mut()
            .take_dirty_bounds()
            .expect("the cursor-like block is dirty");
        assert_eq!(
            (bounds.x, bounds.y, bounds.w, bounds.h),
            (50, 50, 4, 4),
            "exactly the output pixels the block covers"
        );
        assert_eq!(pipe.output().pixel(51, 51).unwrap()[0], 255);
        assert_eq!(
            pipe.output().pixel(10, 10).unwrap()[0],
            0,
            "far pixels untouched"
        );
    }
}
