use crate::Rect;
use base64::Engine;
use guac_protocol::{BinaryFrame, Instruction, Mime, FRAME_HEADER_LEN};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Maximum decoded bytes per `blob` instruction. Must be a multiple of 3 so each
/// chunk base64-encodes without padding: our client concatenates the chunks.
///
/// The binding constraint is our own protocol parser's element cap
/// (`guac_protocol::limits::MAX_ELEMENT_LEN` = 65536 characters); cracamole
/// owns both ends of the protocol, so the cap is ours to set rather than the
/// C `GUAC_INSTRUCTION_MAX_LENGTH` value. A 48000-byte chunk base64-encodes
/// to exactly 64000 characters (no padding, since 48000 is a multiple of 3),
/// leaving 1536 characters of headroom under the cap for instruction framing.
pub const MAX_BLOB_BYTES: usize = 48000;

/// Largest width or height of a default [`Display`]. A client-chosen size must not be able to
/// make the server allocate an arbitrarily large framebuffer (4096x4096 RGBA is 64 MiB).
/// Callers with a different, explicitly validated policy (e.g. proto-vnc's 5K support) build a
/// [`Display::new_with_max_dimension`] instead; this constant stays the cap for RDP, the
/// terminals and every other existing caller.
pub const MAX_DIMENSION: u32 = 4096;

/// Composite mode OVER (0xE). The framebuffer is fully opaque, so this equals a replace, but
/// SRC (0xC) maps to canvas `copy`, which browsers apply to the whole layer (it clears
/// everything outside the drawn rect), wiping the rest of the terminal on every partial update.
pub const COMP_OVER: &str = "14";

/// Mimetype of the lossless PNG encoding, kept for text/line-art and small bands.
const MIME_PNG: &str = "image/png";
/// Mimetype of the lossy JPEG encoding used for large, colourful (photo/video) bands.
const MIME_JPEG: &str = "image/jpeg";

/// A dirty band is encoded as lossy JPEG only when it clears *both* gates below:
///
/// 1. **Area**: the band has at least `JPEG_MIN_PIXELS` pixels. Small bands (a text
///    row, a cursor blink, a thin UI strip) stay lossless PNG: they are cheap to
///    encode and JPEG's block artefacts would be visible on small glyphs.
/// 2. **Colourfulness**: at least `JPEG_COLOR_FRACTION` per cent of the band's
///    sampled pixels are "visibly colourful" (see [`prefers_jpeg`]). Flat, low
///    saturation content — terminal text, line art, monochrome UI — stays PNG so
///    edges stay sharp; photos, video and gradients are colourful and take the
///    JPEG path, where bitrate and CPU are far lower than PNG.
///
/// The thresholds are deliberately conservative so the common terminal case never
/// regresses to lossy; tune them together with the Phase 0 measurements.
///
/// The area gate is set above the largest dirty band the test-suite asserts on
/// pixel-exactly (an 80x70 ZRLE fixture, 5600 px): real photo/video updates on
/// RDP/VNC are far bigger than 128x128, while text rows, cursors and small
/// tiles stay lossless.
const JPEG_MIN_PIXELS: u32 = 128 * 128;
/// Per-pixel channel spread (`max - min` of R/G/B) at or above which a pixel
/// counts as colourful. Grey (R=G=B) scores 0; a clearly tinted pixel scores high.
const JPEG_CHROMA_MIN: u8 = 24;
/// Percent (0-100) of sampled pixels that must be colourful to choose JPEG.
const JPEG_COLOR_FRACTION: u8 = 10;
/// The colourfulness probe samples the band on a grid with at most this many
/// samples per axis, so the heuristic cost stays bounded for huge bands.
const JPEG_SAMPLE_SIDE: u32 = 64;
/// JPEG quality (1-100). 80 balances size and artefacts for remote-desktop imagery.
const JPEG_QUALITY: u8 = 80;

/// One recorded intra-framebuffer move: the `src` region was moved to `dst`
/// (identical `w`/`h`). Recorded by [`Display::copy_rect`] only when the move
/// can be replayed faithfully (its source and destination are untouched since
/// the last flush and no other recorded copy overlaps them); emitted as a
/// Guacamole `copy` instruction on flush.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyOp {
    pub src: Rect,
    pub dst: Rect,
}

/// The largest encoded tile a budgeted flush produces when the caller's budget
/// allows: tiles are split down to at most this many bytes (or a single row,
/// whichever is larger), so a tile cached by one [`Display::flush_binary_limited`]
/// call always fits the next call's budget. proto-vnc's `BW_TILE_TARGET` (32
/// KiB) sits above the worst-case single-row tile (~21 KB of 5120-wide noise
/// PNG), which is what makes guaranteed progress hold; keeping this constant in
/// step with it is what lets a deferred tile drain under any capped budget.
const TILE_TARGET: usize = 32 * 1024;

/// Finite row-group height for JPEG tiles (the thin-slice fix). The
/// raw-estimate split gives the widths a Web session produces 1-2-row
/// slices; a thin JPEG pads to full 8×8 block rows and pays a per-tile
/// header — measured 7.21× the band-level JPEG payload (and ~10× the
/// encode time) on the fixture's adversarial 5K wallpaper (2880 thin
/// tiles: 53.8 MB vs the single band's 7.46 MB, 3.0 s vs 316 ms). 16
/// rows = two full block rows: the smallest height whose vertical DCT is
/// real, with a bounded worst-case halving depth. `tile_group`'s halving
/// is the actual-compressed-size backoff ("退分"): an over-threshold tile
/// splits until it fits, so the caller's threshold still bounds every
/// tile — minimum-budget progress and the gateway's 93750 B hard cap keep
/// their margins. PNG bands keep the raw-estimate split (their thin tiles
/// compress fine; only JPEG pays the padding/header tax).
const JPEG_TILE_ROWS: usize = 16;

/// A row of a JPEG-candidate band carries *flat* (low-chroma, easily
/// losslessly compressible) content when at least this many percent of its
/// sampled columns are low-chroma. The row flag isolates the rows a
/// monochrome region actually occupies, so a flat run's column statistics
/// see the text's own rows and cannot be diluted by the band's other rows
/// (the capped-drain merged-band case). The bound sits far above a
/// colourful band's incidental low-chroma pixels (the JIMMA-class wallpaper
/// measures ~2.5%) and far below a text block's coverage of its rows.
const ROW_FLAT_FRACTION: u8 = 5;

/// Columns sampled per row in the segmentation's first pass and rows sampled
/// per column in the second: bounded so a 5K-wide band's scan costs a few
/// hundred thousand pixel reads — orders of magnitude below the encode the
/// segmentation steers.
const SEGMENT_SAMPLE_COLS: u32 = 128;
const SEGMENT_SAMPLE_ROWS: u32 = 64;

/// A column inside a row run becomes a lossless PNG segment when at least
/// this many percent of its sampled pixels are low-chroma. The bound is
/// deliberately near-total ("conservative local veto"): it fires on the
/// *near-fully-monochrome* columns PNG compresses well — a solid region,
/// a black-and-white text column, a white document ground — and leaves
/// mixed columns (a photo column with a monochrome minority, or a noisy
/// marker column) to the band's JPEG candidacy, where PNG would pay the
/// incompressibility cost of the minority without protecting a coherent
/// block. The JIMMA-class document phase measured the over-fire of a
/// bare-majority (50%) bound: its noisy-marker columns (~67% low) were
/// protected as PNG, costing +22–165% wire bytes and up to 21× drain
/// convergence on document-heavy content; 75% keeps every protection the
/// veto exists for (the text fixtures' columns are 100% monochrome and
/// pass at any bound ≤ ~90) while leaving mixed columns to JPEG.
const COL_FLAT_FRACTION: u8 = 75;

/// The narrowest flat column run worth its own PNG segment. Narrower strips
/// (a hairline between two photo regions) merge into an adjacent segment:
/// their per-frame overhead would outweigh the lossy edge they protect.
const MIN_FLAT_RUN_WIDTH: u32 = 8;

/// The shortest flat row run worth its own segments. A protected text block
/// is many rows tall (a terminal line grid alone is ~24 rows); a flat run
/// shorter than this is an isolated sampling mistake on colourful content
/// (the band's incidental low-chroma pixels) or a hairline, not a protected
/// block, and is absorbed into an adjacent run. Without this filter the
/// sampling noise of a pure-noise band would mint a few spurious one-row
/// PNG segments per flush.
const MIN_FLAT_RUN_HEIGHT: u32 = 4;

/// The shortest row run whose columns are worth splitting per-column.
/// Below this height a run's column statistics rest on too few samples (a
/// hairline absorbed into it can flip a column's majority), so the whole
/// short run becomes one segment carrying the run's own class instead.
const MIN_COLUMN_RUN_HEIGHT: u32 = 8;

/// Cap on the segments one candidate band may split into. Pathological
/// stripe content — transitions faster than the sample grid resolves —
/// falls back to the whole-band JPEG decision (the pre-segmentation
/// behaviour) instead of emitting hundreds of per-column frames.
const MAX_JPEG_SEGMENTS: usize = 256;

/// One already-encoded tile a [`Display::flush_binary_limited`] call could not
/// release within its byte budget. It is carried to the next flush **encoded**
/// (not as a raw region) and drained by later limited calls or by any
/// unlimited flush.
///
/// Carrying encoded bytes rather than a raw rectangle is what keeps a capped
/// drain from re-encoding the same pixels on every call. The naive "defer the
/// region, re-encode it next time" approach re-encodes a shrinking-but-still
/// large region once per call — O(regionsize²/budget) codec work that turned a
/// large first frame into minutes of CPU in a debug build (and a multiple of
/// the wire cap's worth of wasted encoding in release). Encoding each tile
/// exactly once and streaming it removes that quadratic entirely.
///
/// Ordering and merge semantics are preserved: deferred tiles are always
/// emitted before the bands dirtied since, so a later band re-encodes the
/// current truth over any overlapping older tile (the same "the later band
/// simply redraws the pixels" guarantee the unlimited flush relies on).
#[derive(Debug)]
struct DeferredTile {
    rect: Rect,
    mime: Mime,
    data: Vec<u8>,
}

/// One content-faithful piece of a dirty band: the rectangle and the codec
/// the conservative local veto assigned it. The segments of one band
/// partition the band exactly — every dirty pixel is encoded once, in a
/// segment whose codec protects that pixel's content class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Segment {
    rect: Rect,
    jpeg: bool,
}

/// One unit of [`Display::flush_binary`] output: the binary-channel
/// equivalent of whatever [`Display::flush`] would have emitted.
#[derive(Debug)]
pub enum FlushItem {
    /// Layer 0 resize. The text channel emits this as a `size`
    /// instruction; the binary channel keeps it textual (control
    /// instructions never take the binary path).
    Size(u32, u32),
    /// One safe intra-framebuffer move. Like `size`, this stays a textual
    /// `copy` instruction even for binary clients: control instructions
    /// never take the binary path.
    Copy {
        src_x: i32,
        src_y: i32,
        w: u32,
        h: u32,
        dst_x: i32,
        dst_y: i32,
    },
    /// One encoded dirty band, ready for the binary channel.
    Frame(BinaryFrame),
}

/// Image encoding work in a classic Guacamole text flush. Control instructions
/// are not counted; raw codec bytes exclude base64 and protocol framing. The
/// `png_bands`/`jpeg_bands` counters count encoded *segments*: a candidate
/// band splits into content-faithful pieces (see
/// [`Display::band_segments`]), and every other band is one PNG segment.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FlushMetrics {
    pub encoded_pixels: u64,
    pub encoded_bytes: usize,
    pub png_bands: usize,
    pub jpeg_bands: usize,
    /// Elapsed time in the synchronous encoders, including pixel gathering,
    /// but excluding MIME selection, base64 and transport. Not OS CPU time.
    pub codec_elapsed: Duration,
}

/// A second image has framing and decoder overhead, so split only when
/// discarding at least this much area and at least half the original band.
const SPLIT_MIN_SAVED_PIXELS: u32 = 4096;
/// Preserve the old row-run count plus at most this many extra images per flush.
const MAX_BAND_SPLITS: usize = 8;

/// At most two sorted, disjoint spans; empty spans are represented by `(0, 0)`.
/// A third island falls back to the union rather than allocating more spans.
#[derive(Clone, Copy, Default)]
struct DirtyRow {
    left: (u32, u32),
    right: (u32, u32),
}

impl DirtyRow {
    fn is_empty(&self) -> bool {
        self.left.1 == 0
    }

    fn bounds(&self) -> (u32, u32) {
        (self.left.0, self.left.1.max(self.right.1))
    }

    fn add(&mut self, (a, b): (u32, u32)) {
        let (l0, l1) = self.left;
        let (r0, r1) = self.right;
        if self.is_empty() {
            self.left = (a, b);
        } else if r1 == 0 {
            if b < l0 {
                self.right = self.left;
                self.left = (a, b);
            } else if a > l1 {
                self.right = (a, b);
            } else {
                self.left = (a.min(l0), b.max(l1));
            }
        } else if a <= l1 && b >= l0 && b < r0 {
            self.left = (a.min(l0), b.max(l1));
        } else if a <= r1 && b >= r0 && a > l1 {
            self.right = (a.min(r0), b.max(r1));
        } else {
            self.left = (a.min(l0), b.max(r1));
            self.right = (0, 0);
        }
    }
}

/// A single opaque layer (layer 0) backed by an RGBA framebuffer.
///
/// Drawing marks pixels dirty; `flush` turns the dirty area into `size`/`img`/`blob`/`end`
/// instructions. Dirty spans are tracked per pixel row and merged into horizontal bands.
pub struct Display {
    w: u32,
    h: u32,
    /// Per-side cap this instance clamps to. [`MAX_DIMENSION`] for a default
    /// [`Display::new`]; a caller-specific cap for
    /// [`Display::new_with_max_dimension`]. The clamp is a mechanical
    /// backstop — policy beyond it (e.g. proto-vnc's total-pixel budget) is
    /// enforced by the caller before construction, so legitimate sizes are
    /// never silently truncated.
    max_dimension: u32,
    fb: Vec<u8>,
    spans: Vec<DirtyRow>,
    /// Recorded intra-framebuffer moves awaiting a flush (see [`CopyOp`]).
    /// Every entry already passed the call-time safety gate in
    /// [`Display::copy_rect`]; a flush replays them as-is, before the `img`
    /// bands (so a replaying client always reads pixels it already has).
    copies: Vec<CopyOp>,
    /// Encoded tiles a [`Display::flush_binary_limited`] call could not release
    /// within its byte budget, carried to the next flush (see [`DeferredTile`]
    /// for why they are stored encoded). Empty when nothing is pending. The
    /// deferred tiles are flush-internal state — they are drained by every
    /// flush path (the limited one and the unlimited [`Display::flush`] /
    /// [`Display::flush_binary`]), and [`Display::copy_rect`] treats a pending
    /// deferred tile as dirty so a recorded `copy` can never replay against
    /// pixels the client has not received yet. It is deliberately *not* part of
    /// [`Display::take_dirty_bounds`]: that read-and-take companion serves a
    /// *source* layer being resampled into another one (proto-vnc's native
    /// framebuffer), and a source layer never receives a budgeted flush — the
    /// two roles never meet on one `Display` in the VNC session design.
    deferred: VecDeque<DeferredTile>,
    size_dirty: bool,
    next_stream: u32,
    /// Whether the connected client announced `image/jpeg` support (see
    /// [`ClientCaps::supports_jpeg`][guac_session::ClientCaps::supports_jpeg]
    /// — the plugin wiring lives there; `guac-display` stays a plain library).
    /// Off by default: a Display that nobody configured must never emit a
    /// format the client did not ask for, so the safe failure mode is PNG.
    jpeg_enabled: bool,
}

impl Display {
    pub fn new(w: u32, h: u32) -> Self {
        Self::new_with_max_dimension(w, h, MAX_DIMENSION)
    }

    /// Like [`Display::new`], but bounded by a caller-specific per-side cap
    /// instead of [`MAX_DIMENSION`]. `max_dimension` must be at least 1.
    /// Sizes above the cap are clamped (the same backstop semantics as the
    /// default constructor); a caller that validates and explicitly rejects
    /// oversized geometries before construction — like proto-vnc's screen
    /// budget — passes a cap at or above its validated maximum, so every
    /// size it accepts reaches the framebuffer unclipped.
    pub fn new_with_max_dimension(w: u32, h: u32, max_dimension: u32) -> Self {
        let (w, h) = (w.clamp(1, max_dimension), h.clamp(1, max_dimension));
        let mut d = Self {
            w,
            h,
            max_dimension,
            fb: vec![0; (w as usize) * (h as usize) * 4],
            spans: vec![DirtyRow::default(); h as usize],
            copies: vec![],
            deferred: VecDeque::new(),
            size_dirty: true,
            next_stream: 0,
            jpeg_enabled: false,
        };
        d.mark_dirty(Rect::new(0, 0, w, h));
        d
    }

    /// Allow (or forbid) the lossy JPEG path. Plugins call this once after
    /// construction with whether the client's handshake announced
    /// `image/jpeg`; until then — and for any Display built directly by tests
    /// that do not opt in — every band stays lossless PNG.
    pub fn set_jpeg_enabled(&mut self, enabled: bool) {
        self.jpeg_enabled = enabled;
    }

    /// Whether the lossy JPEG path is allowed (see [`set_jpeg_enabled`]).
    pub fn jpeg_enabled(&self) -> bool {
        self.jpeg_enabled
    }

    pub fn size(&self) -> (u32, u32) {
        (self.w, self.h)
    }

    pub fn framebuffer(&self) -> &[u8] {
        &self.fb
    }

    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.w || y >= self.h {
            return None;
        }
        let o = ((y * self.w + x) * 4) as usize;
        Some([self.fb[o], self.fb[o + 1], self.fb[o + 2], self.fb[o + 3]])
    }

    /// Resize, preserving overlapping content. Everything becomes dirty and a `size` is emitted.
    /// The per-side clamp uses this instance's cap (the default [`MAX_DIMENSION`], or the
    /// caller-specific one from [`Display::new_with_max_dimension`]); a caller that validates
    /// and rejects oversized geometries first never hits it.
    pub fn resize(&mut self, w: u32, h: u32) {
        let (w, h) = (
            w.clamp(1, self.max_dimension),
            h.clamp(1, self.max_dimension),
        );
        if (w, h) == (self.w, self.h) {
            return;
        }
        let mut nf = vec![0u8; (w as usize) * (h as usize) * 4];
        for y in 0..h.min(self.h) {
            let n = (w.min(self.w) * 4) as usize;
            let so = (y * self.w * 4) as usize;
            let dof = (y * w * 4) as usize;
            nf[dof..dof + n].copy_from_slice(&self.fb[so..so + n]);
        }
        self.fb = nf;
        self.w = w;
        self.h = h;
        self.spans = vec![DirtyRow::default(); h as usize];
        // A resize re-encodes the whole framebuffer, so any pending copy is
        // moot (and would reference stale geometry): drop it. The same goes
        // for deferred tiles: they name pixels under the OLD geometry, and the
        // resize's full dirty state supersedes them (the client gets the `size`
        // instruction plus every pixel, so carrying a stale tile could only
        // re-encode rectangles outside the new framebuffer).
        self.copies.clear();
        self.deferred.clear();
        self.size_dirty = true;
        self.mark_dirty(Rect::new(0, 0, w, h));
    }

    pub fn mark_dirty(&mut self, r: Rect) {
        let r = r.clip_to(self.w, self.h);
        if r.is_empty() {
            return;
        }
        // Invalidate any deferred tile whose encoded region overlaps `r`: such
        // a tile's pixels predate this write, so it is stale. Drop it and
        // re-dirty its ENTIRE rect (not just the overlap): a deferred tile is
        // the atomic unit a budgeted flush emits, so a dropped tile's whole
        // region must be re-encoded from current truth — re-dirtying only
        // `r ∩ tile` would leave the client never receiving the tile's
        // remaining pixels (the tile was dropped, never emitted). Collect the
        // dropped rects first, then re-dirty through the span writer directly
        // (no deferred re-check, so no cascade). A tile that survives overlaps
        // nothing written since it was encoded, so its pixels are still
        // current truth — the invalidated set is exactly the stale tiles.
        if !self.deferred.is_empty() && self.deferred.iter().any(|t| t.rect.intersects(&r)) {
            let stale: Vec<Rect> = self
                .deferred
                .iter()
                .filter(|t| t.rect.intersects(&r))
                .map(|t| t.rect)
                .collect();
            self.deferred.retain(|t| !t.rect.intersects(&r));
            for rect in stale {
                self.add_dirty_span(rect);
            }
        }
        self.add_dirty_span(r);
    }

    /// Mark `rect`'s rows dirty in the spans — the low-level writer behind
    /// [`mark_dirty`]; callers pass in-bounds rects. No deferred-tile check:
    /// [`mark_dirty`] invalidates stale tiles before calling this, so a
    /// re-dirty of a dropped tile's full rect never re-triggers invalidation.
    fn add_dirty_span(&mut self, rect: Rect) {
        let (x0, x1) = (rect.x as u32, rect.x as u32 + rect.w);
        for y in rect.y as u32..rect.y as u32 + rect.h {
            self.spans[y as usize].add((x0, x1));
        }
    }

    /// Fill a rectangle with a solid colour (clipped).
    pub fn fill_rect(&mut self, r: Rect, rgba: [u8; 4]) {
        let r = r.clip_to(self.w, self.h);
        if r.is_empty() {
            return;
        }
        for y in r.y as u32..r.y as u32 + r.h {
            for x in r.x as u32..r.x as u32 + r.w {
                let o = ((y * self.w + x) * 4) as usize;
                self.fb[o..o + 4].copy_from_slice(&rgba);
            }
        }
        self.mark_dirty(r);
    }

    /// Set one pixel without marking dirty (callers mark the enclosing rect once).
    pub fn put_pixel_raw(&mut self, x: u32, y: u32, rgba: [u8; 4]) {
        if x < self.w && y < self.h {
            let o = ((y * self.w + x) * 4) as usize;
            self.fb[o..o + 4].copy_from_slice(&rgba);
        }
    }

    /// Write a horizontal run of RGBA pixels into row `y` starting at column `x`,
    /// without marking dirty (callers mark the enclosing rect once).
    ///
    /// `src` holds `n * 4` bytes (RGBA, row-major). The run is copied with a single
    /// `copy_from_slice` per row instead of one `put_pixel_raw` per pixel. Every
    /// alpha byte is forced to 255 because the framebuffer is opaque; columns past
    /// the right edge and rows past the bottom are dropped.
    pub fn put_row_raw(&mut self, x: u32, y: u32, src: &[u8]) {
        debug_assert!(
            src.len().is_multiple_of(4),
            "row source must be whole RGBA pixels"
        );
        if y >= self.h {
            return;
        }
        let n = (src.len() / 4).min(self.w.saturating_sub(x) as usize);
        if n == 0 {
            return;
        }
        let len = n * 4;
        let dst = ((y * self.w + x) * 4) as usize;
        self.fb[dst..dst + len].copy_from_slice(&src[..len]);
        for chunk in self.fb[dst..dst + len].as_chunks_mut::<4>().0 {
            chunk[3] = 255;
        }
    }

    /// Copy the `src` region to the destination whose top-left is `(dx, dy)`
    /// (same `w`/`h`), recording a [`CopyOp`] for the bytes actually moved.
    /// Overlap is handled by snapshotting the source rows first: a scroll's
    /// destination commonly overlaps its source, and copying through this
    /// compact buffer gives the same safety as a `memmove` without reasoning
    /// about per-row copy direction.
    ///
    /// The move always happens in the framebuffer. Whether it is *also*
    /// replayed to the client as a Guacamole `copy` instruction is decided
    /// here, at call time, from the dirty spans: a replaying client applies
    /// `copy` instructions before the flush's `img` bands, so a recorded copy
    /// must read exactly the pixels the client already has. A pixel written
    /// since the last flush is exactly what the spans record, so the move is
    /// replayed only when neither the effective source nor the destination
    /// carries a dirty span and no other recorded copy overlaps them.
    /// Otherwise the destination is marked dirty and re-encoded as an
    /// ordinary band on flush.
    ///
    /// Deciding at call time (not flush time) is what makes terminal scrolls
    /// work: the renderer moves the scrolled band first and paints the new
    /// rows afterwards, so by flush time the band's source rows are dirty —
    /// but the client still replays the copy against its pre-paint pixels,
    /// exactly the bytes the server's snapshot read. A flush-time check
    /// could not tell the two orders apart and would reject every scroll.
    ///
    /// `(dx, dy)` is the absolute destination top-left (the same convention
    /// the VNC `CopyRect` decoder uses), not a displacement. The recorded
    /// [`CopyOp`] is clipped to the framebuffer on every edge and matches the
    /// memmoved bytes pixel-for-pixel, so a replayed `copy` never moves a
    /// pixel the server did not.
    pub fn copy_rect(&mut self, src: Rect, dx: i32, dy: i32) {
        let src = src.clip_to(self.w, self.h);
        if src.is_empty() {
            return;
        }
        // Clip the destination to the framebuffer; only the columns and rows
        // that actually land inside are moved (and recorded).
        let x0 = dx.max(0);
        let x1 = dx.saturating_add(src.w as i32).min(self.w as i32);
        if x0 >= x1 {
            return; // nothing lands horizontally
        }
        let col0 = (x0 - dx) as usize;
        let ncols = (x1 - x0) as usize;
        // Rows whose destination row `dy + row` lands in `[0, h)`.
        let row_lo = (-dy).max(0) as usize;
        let row_hi = (self.h as i32 - dy).min(src.h as i32).max(0) as usize;
        if row_lo >= row_hi {
            return; // nothing lands vertically
        }
        let nrows = (row_hi - row_lo) as u32;
        // The exact sub-rectangle that will move, pixel-identical to the blit
        // below: snapshot rows `[row_lo, row_hi)` at columns
        // `[col0, col0 + ncols)` (source rows `src.y + row_lo`, source columns
        // `src.x + col0`) land at destination rows `dy + row_lo`, columns `x0`.
        let eff_src = Rect::new(
            src.x + col0 as i32,
            src.y + row_lo as i32,
            ncols as u32,
            nrows,
        );
        let eff_dst = Rect::new(x0, dy + row_lo as i32, ncols as u32, nrows);
        // Call-time safety gate (see the method docs): replay only when the
        // source and destination are untouched since the last flush, no other
        // recorded copy overlaps them, and neither region is inside a pending
        // deferred band. The last clause matters for a budgeted-flush display
        // (proto-vnc's byte-capped fast path): a deferred region was cleared
        // from the spans but has NOT reached the client yet, so replaying a
        // copy against it would move pixels the client does not have. The move
        // still happens in the framebuffer; the destination simply goes out as
        // an ordinary band carrying the current truth.
        let replayable = !self.rect_dirty(&eff_src)
            && !self.rect_dirty(&eff_dst)
            && !self.deferred_overlaps(&eff_src, &eff_dst)
            && !self.copies.iter().any(|c| {
                c.src.intersects(&eff_src)
                    || c.src.intersects(&eff_dst)
                    || c.dst.intersects(&eff_src)
                    || c.dst.intersects(&eff_dst)
            });
        let src_w4 = (src.w * 4) as usize;
        // Snapshot the source rows first: the destination may overlap the source
        // (that is the whole point of a scroll), and copying through this compact
        // buffer gives the same overlap safety as a memmove without reasoning
        // about per-row copy direction.
        let mut tmp = Vec::with_capacity((src.w * src.h * 4) as usize);
        for y in src.y as u32..src.y as u32 + src.h {
            let o = ((y * self.w + src.x as u32) * 4) as usize;
            tmp.extend_from_slice(&self.fb[o..o + src_w4]);
        }
        // Blit the snapshot back one row at a time, clipped to the framebuffer.
        for row in row_lo..row_hi {
            let ty = (dy + row as i32) as u32;
            let tmp_start = row * src_w4 + col0 * 4;
            let dst_start = ((ty * self.w + x0 as u32) * 4) as usize;
            self.fb[dst_start..dst_start + ncols * 4]
                .copy_from_slice(&tmp[tmp_start..tmp_start + ncols * 4]);
        }
        if replayable {
            self.copies.push(CopyOp {
                src: eff_src,
                dst: eff_dst,
            });
        } else {
            // Not replayable: the server framebuffer still moved, but the
            // client must receive the destination as an ordinary band.
            self.mark_dirty(eff_dst);
        }
    }

    /// Whether any pixel row of `r` carries a dirty span overlapping it.
    /// The spans record every write since the last flush, so a clean result
    /// proves nothing wrote to `r` in between (the memmove inside
    /// [`copy_rect`] is the one write that does not mark dirty; it is
    /// represented by the recorded [`CopyOp`] or by the fallback marking).
    fn rect_dirty(&self, r: &Rect) -> bool {
        let y0 = r.y.max(0) as u32;
        let y1 = r.bottom().min(self.h as i64) as u32;
        (y0..y1).any(|y| {
            let row = self.spans[y as usize];
            // Keep the conservative pre-split copy gate: fallback bands
            // can still encode the union including the gap in this row.
            let (a, b) = row.bounds();
            !row.is_empty() && (a as i64) < r.right() && (r.x as i64) < (b as i64)
        })
    }

    /// Whether any pending deferred tile (see the field docs) overlaps either
    /// of the two rectangles: while a tile is pending the client has NOT
    /// received those pixels, so nothing may be replayed against them.
    fn deferred_overlaps(&self, src: &Rect, dst: &Rect) -> bool {
        self.deferred
            .iter()
            .any(|t| t.rect.intersects(src) || t.rect.intersects(dst))
    }

    /// Collect the recorded copies and the current dirty bands. The pending
    /// deferred tiles are handled separately by each flush path (the limited
    /// one replays its cached tiles; the unlimited ones re-encode their union
    /// via [`Self::take_deferred_union`]), so they are not part of here.
    ///
    /// Safety is decided at [`Display::copy_rect`] call time, not here: a
    /// recorded copy already has a source the client provably still holds
    /// (untouched since the last flush, and outside any pending deferred
    /// tile) and a destination no other recorded copy shares, and a flush
    /// emits every `copy` before any `img` band. So the flush replays the
    /// copies as-is; a copy that failed the gate was never recorded and its
    /// destination re-encodes as a band.
    fn take_copies(&mut self) -> (Vec<CopyOp>, Vec<Rect>) {
        (std::mem::take(&mut self.copies), self.dirty_bands())
    }

    pub fn is_dirty(&self) -> bool {
        self.size_dirty
            || !self.copies.is_empty()
            || !self.deferred.is_empty()
            || self.spans.iter().any(|row| !row.is_empty())
    }

    /// The bounding box of the pending deferred tiles, and a take of them.
    ///
    /// The unlimited flushes ([`Display::flush`], [`Display::flush_binary`])
    /// re-encode this box from the framebuffer's current truth rather than
    /// replaying the cached tiles: they are not byte-capped, so encoding the
    /// whole pending region as one band per dirty band is both simpler and the
    /// smallest output. Returns `None` when no tile is pending. Nothing is
    /// dropped — every flush path drains the deferred tiles through here or
    /// through the limited flush.
    fn take_deferred_union(&mut self) -> Option<Rect> {
        if self.deferred.is_empty() {
            return None;
        }
        let mut acc = Rect::new(0, 0, 0, 0);
        for t in self.deferred.iter() {
            acc = acc.union(&t.rect);
        }
        self.deferred.clear();
        Some(acc)
    }

    /// The bounding box of everything that changed since the previous call,
    /// plus clearing of the dirty state (spans and recorded copies).
    ///
    /// This is the read-and-take companion of [`Self::flush`] for a caller
    /// that does not want the encoded instructions — only *which* region of
    /// the framebuffer moved. It unions the dirty bands with the source and
    /// destination of every recorded [`CopyOp`] (a replayed copy still moves
    /// pixels, so its region must be reported even though it carries no dirty
    /// span), then clears the spans and the copy list. `size_dirty` is left
    /// untouched: a Display that is resampled into another layer owns the
    /// `size` instruction itself, and the source layer's resize flag is
    /// meaningless to it.
    ///
    /// Returns `None` when nothing changed since the previous call (or the
    /// previous one already took it). The returned box is conservative: it is
    /// the union of the changed regions, not a minimal per-band list, so a
    /// caller resampling it re-covers a few unchanged pixels at the margins —
    /// harmless, because it reads the source framebuffer's current truth.
    pub fn take_dirty_bounds(&mut self) -> Option<Rect> {
        let mut acc = Rect::new(0, 0, 0, 0);
        for band in self.dirty_bands() {
            acc = acc.union(&band);
        }
        for c in &self.copies {
            acc = acc.union(&c.src).union(&c.dst);
        }
        self.spans.fill(DirtyRow::default());
        self.copies.clear();
        if acc.is_empty() {
            None
        } else {
            Some(acc)
        }
    }

    /// Merge consecutive dirty rows. When a common horizontal gap saves
    /// enough pixels, emit the two sides as separate bands instead.
    pub fn dirty_bands(&self) -> Vec<Rect> {
        let mut out = vec![];
        let mut splits = 0;
        let mut y = 0;
        while y < self.spans.len() {
            if self.spans[y].is_empty() {
                y += 1;
                continue;
            }
            let start = y;
            let (mut x0, mut x1) = self.spans[y].bounds();
            let mut split_at = None;
            while let Some(row) = self.spans.get(y).filter(|row| !row.is_empty()) {
                let (a, b) = row.bounds();
                x0 = x0.min(a);
                x1 = x1.max(b);
                // Try at most one separator per run. If a dirty span on a
                // later row straddles it, emit the original union instead.
                if splits < MAX_BAND_SPLITS && split_at.is_none() && row.right.1 != 0 {
                    split_at = Some(u32::midpoint(row.left.1, row.right.0));
                }
                y += 1;
            }
            let merged = Rect::new(x0 as i32, start as i32, x1 - x0, (y - start) as u32);
            if let Some([left, right]) = split_at.and_then(|x| self.split_band(start, y, x)) {
                let saved = merged.w * merged.h - left.w * left.h - right.w * right.h;
                if saved >= SPLIT_MIN_SAVED_PIXELS && saved * 2 >= merged.w * merged.h {
                    out.extend([left, right]);
                    splits += 1;
                    continue;
                }
            }
            out.push(merged);
        }
        out
    }

    fn split_band(&self, start: usize, end: usize, x: u32) -> Option<[Rect; 2]> {
        let mut sides = [Rect::new(0, 0, 0, 0); 2];
        for (i, row) in self.spans[start..end].iter().enumerate() {
            for (a, b) in [row.left, row.right] {
                if b == 0 {
                    continue;
                }
                let side = if b <= x {
                    &mut sides[0]
                } else if a >= x {
                    &mut sides[1]
                } else {
                    return None;
                };
                *side = side.union(&Rect::new(a as i32, (start + i) as i32, b - a, 1));
            }
        }
        Some(sides)
    }

    fn encode_png(&self, r: Rect) -> Vec<u8> {
        let mut data = Vec::with_capacity((r.w * r.h * 4) as usize);
        for y in r.y as u32..r.y as u32 + r.h {
            let o = ((y * self.w + r.x as u32) * 4) as usize;
            data.extend_from_slice(&self.fb[o..o + (r.w * 4) as usize]);
        }
        let mut out = vec![];
        {
            let mut enc = png::Encoder::new(&mut out, r.w, r.h);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.set_compression(png::Compression::Fast);
            let mut w = enc.write_header().expect("png header");
            w.write_image_data(&data).expect("png data");
        }
        out
    }

    /// Encode a dirty band as a baseline JPEG (lossy). The band is gathered into a
    /// contiguous RGBA buffer row by row; the encoder ignores the alpha channel.
    fn encode_jpeg(&self, r: Rect) -> Vec<u8> {
        debug_assert!(r.w <= u16::MAX as u32 && r.h <= u16::MAX as u32);
        let mut rgba = Vec::with_capacity((r.w * r.h * 4) as usize);
        for y in r.y as u32..r.y as u32 + r.h {
            let o = ((y * self.w + r.x as u32) * 4) as usize;
            rgba.extend_from_slice(&self.fb[o..o + (r.w * 4) as usize]);
        }
        let mut out = vec![];
        jpeg_encoder::Encoder::new(&mut out, JPEG_QUALITY)
            .encode(&rgba, r.w as u16, r.h as u16, jpeg_encoder::ColorType::Rgba)
            .expect("jpeg encode");
        out
    }

    /// Decide whether a dirty band should use the lossy JPEG encoding.
    ///
    /// Returns `true` only when the client announced JPEG support
    /// ([`set_jpeg_enabled`]), the band is both large (`>= JPEG_MIN_PIXELS`)
    /// and colourful enough: at least `JPEG_COLOR_FRACTION` per cent of the
    /// pixels sampled on a bounded grid are "visibly colourful", i.e. their
    /// R/G/B channel spread (`max - min`) is at least `JPEG_CHROMA_MIN`.
    /// Grey/monochrome content scores a spread of 0, so terminal text and line
    /// art always stay lossless PNG; photos, video and gradients are colourful
    /// and switch to JPEG.
    fn prefers_jpeg(&self, r: Rect) -> bool {
        if !self.jpeg_enabled {
            return false;
        }
        if r.w.saturating_mul(r.h) < JPEG_MIN_PIXELS {
            return false;
        }
        let step_x = (r.w / JPEG_SAMPLE_SIDE).max(1);
        let step_y = (r.h / JPEG_SAMPLE_SIDE).max(1);
        let (x0, y0) = (r.x as u32, r.y as u32);
        let (x1, y1) = (x0 + r.w, y0 + r.h);
        let mut colourful = 0usize;
        let mut total = 0usize;
        let mut y = y0;
        while y < y1 {
            let mut x = x0;
            while x < x1 {
                let o = ((y * self.w + x) * 4) as usize;
                let (rr, gg, bb) = (self.fb[o], self.fb[o + 1], self.fb[o + 2]);
                let chroma = rr.max(gg).max(bb) - rr.min(gg).min(bb);
                colourful += usize::from(chroma >= JPEG_CHROMA_MIN);
                total += 1;
                x += step_x;
            }
            y += step_y;
        }
        total > 0 && colourful * 100 >= usize::from(JPEG_COLOR_FRACTION) * total
    }

    /// The codec-assigned pieces of one dirty band. A band that passes the
    /// band-level JPEG gate ([`prefers_jpeg`]) is split by the conservative
    /// local veto ([`segment_jpeg_band`]); every other band is a single
    /// lossless PNG piece. The capability, area and colourfulness gates are
    /// never re-applied per segment: a colourful band's tiles still follow
    /// the band's JPEG candidacy (the 16384px area gate could never fire on
    /// a tile and would starve it back into PNG-only output).
    fn band_segments(&self, band: Rect) -> Vec<Segment> {
        if self.prefers_jpeg(band) {
            self.segment_jpeg_band(band)
        } else {
            vec![Segment {
                rect: band,
                jpeg: false,
            }]
        }
    }

    /// Encode one segment with its veto-assigned codec.
    fn encode_segment(&self, seg: Segment) -> (Mime, Vec<u8>) {
        if seg.jpeg {
            (Mime::Jpeg, self.encode_jpeg(seg.rect))
        } else {
            (Mime::Png, self.encode_png(seg.rect))
        }
    }

    /// Split a JPEG-candidate band into content-faithful segments so the
    /// conservative local veto can protect flat content that the band's
    /// bounding box merged with colourful content (the capped-drain case:
    /// a text update's rows merge with the wallpaper rows still pending,
    /// and the band-level gate alone would JPEG the whole box, glyphs
    /// included).
    ///
    /// Two bounded-sampled passes:
    ///
    /// 1. **Row runs.** Each band row is flagged flat when at least
    ///    [`ROW_FLAT_FRACTION`]% of its sampled columns are low-chroma;
    ///    consecutive same-flag rows form a run. The flag isolates the rows
    ///    a monochrome region actually occupies: a text block's rows are
    ///    flagged even though the same columns above and below them are
    ///    colourful wallpaper rows, so a flat run's column statistics see
    ///    the text's own rows and cannot be diluted by the band's other
    ///    rows (a whole-band column scan would measure the text columns at
    ///    the wallpaper's chroma and expose them).
    /// 2. **Column runs.** Inside every row run tall enough for reliable
    ///    statistics (≥ [`MIN_COLUMN_RUN_HEIGHT`] rows; a shorter run
    ///    becomes one segment carrying the run's own class), each column is
    ///    classified by its sampled pixels: a column that is near-fully
    ///    low-chroma (≥ [`COL_FLAT_FRACTION`]%) becomes a lossless PNG
    ///    segment; a mixed or colourful column (the wallpaper beside the
    ///    text on the same rows) stays a JPEG segment.
    ///
    /// Flat row runs shorter than [`MIN_FLAT_RUN_HEIGHT`] are absorbed into
    /// an adjacent run and same-class neighbours are re-merged (the
    /// boundary was a hairline artefact); flat column runs narrower than
    /// [`MIN_FLAT_RUN_WIDTH`] merge into an adjacent segment. If the result
    /// exceeds [`MAX_JPEG_SEGMENTS`] segments — pathological stripe content
    /// — the whole band stays one JPEG segment (the pre-segmentation
    /// decision) instead of exploding the frame count.
    ///
    /// The segments partition the band exactly: row runs partition the rows,
    /// column runs partition each run's columns, and merging preserves the
    /// partition — no pixel is encoded twice and none is dropped.
    fn segment_jpeg_band(&self, band: Rect) -> Vec<Segment> {
        let bx = band.x as u32;
        let step_x = (band.w / SEGMENT_SAMPLE_COLS).max(1);
        // Pass 1: row runs by flat-content presence.
        let mut runs: Vec<(u32, u32, bool)> = vec![];
        let mut y = band.y as u32;
        let y_end = y + band.h;
        while y < y_end {
            let flat = self.row_carries_flat(bx, y, band.w, step_x);
            let mut y1 = y + 1;
            while y1 < y_end && self.row_carries_flat(bx, y1, band.w, step_x) == flat {
                y1 += 1;
            }
            runs.push((y, y1, flat));
            y = y1;
        }
        // Absorb short flat runs into an adjacent run (see
        // MIN_FLAT_RUN_HEIGHT): runs are maximal, so a short flat run's
        // neighbours are colourful or the band edge — a pending strip always
        // meets a colourful run on one side. Merging preserves the row
        // partition.
        let mut kept: Vec<(u32, u32, bool)> = Vec::with_capacity(runs.len());
        let mut pending: Option<(u32, u32)> = None;
        for (y0, y1, flat) in runs {
            if flat && y1 - y0 < MIN_FLAT_RUN_HEIGHT {
                pending = Some((y0, y1));
                continue;
            }
            let (y0e, y1e) = match pending.take() {
                Some((py0, _)) => (py0, y1),
                None => (y0, y1),
            };
            kept.push((y0e, y1e, flat));
        }
        if let Some((py0, py1)) = pending {
            // Trailing short strip: absorb into the last run's bottom edge.
            if let Some(last) = kept.last_mut() {
                last.1 = py1;
            } else {
                kept.push((py0, py1, true));
            }
        }
        // Merge same-class adjacent runs: absorption extends a run across
        // a hairline, which can leave two same-class runs adjacent — the
        // boundary was an artefact of the hairline's rows, which now belong
        // to the merged run (a pure-noise band collapses back to one run).
        let mut merged_runs: Vec<(u32, u32, bool)> = Vec::with_capacity(kept.len());
        for (y0, y1, flat) in kept {
            if let Some(last) = merged_runs.last_mut() {
                if last.2 == flat && last.1 == y0 {
                    last.1 = y1;
                    continue;
                }
            }
            merged_runs.push((y0, y1, flat));
        }
        // Pass 2: column runs inside each row run.
        let mut segments = vec![];
        for (y0, y1, flat_run) in merged_runs {
            if y1 - y0 < MIN_COLUMN_RUN_HEIGHT {
                // Too short for reliable per-column statistics: one segment
                // carrying the run's own class (a short flat run is still a
                // protected block; a short colourful run follows the band).
                segments.push(Segment {
                    rect: Rect::new(band.x, y0 as i32, band.w, y1 - y0),
                    jpeg: !flat_run,
                });
                continue;
            }
            let step_y = ((y1 - y0) / SEGMENT_SAMPLE_ROWS).max(1);
            let mut col_runs: Vec<(u32, u32, bool)> = vec![];
            let mut x = bx;
            let x_end = x + band.w;
            while x < x_end {
                let cflat = self.column_is_flat(x, y0, y1, step_y);
                let mut x1 = x + 1;
                while x1 < x_end && self.column_is_flat(x1, y0, y1, step_y) == cflat {
                    x1 += 1;
                }
                col_runs.push((x, x1, cflat));
                x = x1;
            }
            // Merge flat runs narrower than MIN_FLAT_RUN_WIDTH into an
            // adjacent (colourful) run: the hairline's pixels join the
            // neighbour's JPEG segment, preserving the partition. Runs are
            // maximal, so two flat runs are never adjacent and a pending
            // strip always meets a colourful run on one side.
            let mut merged: Vec<(u32, u32, bool)> = Vec::with_capacity(col_runs.len());
            let mut pending: Option<(u32, u32)> = None;
            for (x0, x1, flat) in col_runs {
                if flat && x1 - x0 < MIN_FLAT_RUN_WIDTH {
                    pending = Some((x0, x1));
                    continue;
                }
                let (x0e, x1e) = match pending.take() {
                    Some((px0, _)) => (px0, x1),
                    None => (x0, x1),
                };
                merged.push((x0e, x1e, flat));
            }
            if let Some((px0, px1)) = pending {
                // Trailing narrow strip: absorb into the last run's right
                // edge (its JPEG codec covers the hairline).
                if let Some(last) = merged.last_mut() {
                    last.1 = px1;
                } else {
                    merged.push((px0, px1, true));
                }
            }
            for (x0, x1, flat) in merged {
                segments.push(Segment {
                    rect: Rect::new(x0 as i32, y0 as i32, x1 - x0, y1 - y0),
                    jpeg: !flat,
                });
            }
        }
        if segments.len() > MAX_JPEG_SEGMENTS {
            // Pathological stripe content: keep the pre-segmentation
            // whole-band decision instead of hundreds of per-column frames.
            return vec![Segment {
                rect: band,
                jpeg: true,
            }];
        }
        segments
    }

    /// Whether one band row carries flat content: at least
    /// [`ROW_FLAT_FRACTION`]% of its sampled columns are low-chroma (the
    /// merged-band dilution this flag prevents is documented on
    /// [`segment_jpeg_band`]).
    fn row_carries_flat(&self, x0: u32, y: u32, w: u32, step_x: u32) -> bool {
        let mut flat = 0usize;
        let mut total = 0usize;
        let mut x = x0;
        while x < x0 + w {
            let o = ((y * self.w + x) * 4) as usize;
            let (rr, gg, bb) = (self.fb[o], self.fb[o + 1], self.fb[o + 2]);
            let chroma = rr.max(gg).max(bb) - rr.min(gg).min(bb);
            flat += usize::from(chroma < JPEG_CHROMA_MIN);
            total += 1;
            x += step_x;
        }
        total > 0 && flat * 100 >= usize::from(ROW_FLAT_FRACTION) * total
    }

    /// Whether one column inside a row run is near-fully low-chroma (the
    /// column's content class decides its segment's codec; see
    /// [`COL_FLAT_FRACTION`] for why the bound is near-total).
    fn column_is_flat(&self, x: u32, y0: u32, y1: u32, step_y: u32) -> bool {
        let mut flat = 0usize;
        let mut total = 0usize;
        let mut y = y0;
        while y < y1 {
            let o = ((y * self.w + x) * 4) as usize;
            let (rr, gg, bb) = (self.fb[o], self.fb[o + 1], self.fb[o + 2]);
            let chroma = rr.max(gg).max(bb) - rr.min(gg).min(bb);
            flat += usize::from(chroma < JPEG_CHROMA_MIN);
            total += 1;
            y += step_y;
        }
        total > 0 && flat * 100 >= usize::from(COL_FLAT_FRACTION) * total
    }

    /// Emit instructions for everything dirty, then clear dirty state.
    /// Returns an empty vec when nothing changed.
    pub fn flush(&mut self) -> Vec<Instruction> {
        self.flush_text::<false>().0
    }

    /// The same output as [`Self::flush`], with opt-in image encoding metrics.
    pub fn flush_measured(&mut self) -> (Vec<Instruction>, FlushMetrics) {
        self.flush_text::<true>()
    }

    fn flush_text<const MEASURE: bool>(&mut self) -> (Vec<Instruction>, FlushMetrics) {
        let mut out = vec![];
        let mut metrics = FlushMetrics::default();
        let (kept, mut bands) = self.take_copies();
        // A pending deferred region (left by a budgeted flush) is re-encoded
        // from the current truth first: the text path is never byte-capped, so
        // one band per dirty region is the smallest, simplest output.
        if let Some(d) = self.take_deferred_union() {
            bands.insert(0, d);
        }
        // Replayed moves go out first: their sources are pixels the client
        // provably still has (untouched since the last flush), so the bands
        // that follow can never make a copy read stale pixels.
        for c in kept {
            out.push(Instruction::new(
                "copy",
                [
                    "0".to_string(),
                    c.src.x.to_string(),
                    c.src.y.to_string(),
                    c.src.w.to_string(),
                    c.src.h.to_string(),
                    COMP_OVER.to_string(),
                    "0".to_string(),
                    c.dst.x.to_string(),
                    c.dst.y.to_string(),
                ],
            ));
        }
        if self.size_dirty {
            out.push(Instruction::new(
                "size",
                ["0".to_string(), self.w.to_string(), self.h.to_string()],
            ));
            self.size_dirty = false;
        }
        for band in bands {
            // Adaptive encoding with the conservative local veto: a band
            // that passes the band-level JPEG gate is split into
            // content-faithful segments (see [`Self::band_segments`]); flat
            // segments (text, line art, solid regions merged into the
            // band) stay lossless PNG so glyphs remain sharp, colourful
            // segments follow the band's JPEG candidacy.
            for seg in self.band_segments(band) {
                let start = MEASURE.then(Instant::now);
                let (mimetype, data) = if seg.jpeg {
                    (MIME_JPEG, self.encode_jpeg(seg.rect))
                } else {
                    (MIME_PNG, self.encode_png(seg.rect))
                };
                if let Some(start) = start {
                    metrics.codec_elapsed += start.elapsed();
                    metrics.encoded_pixels += u64::from(seg.rect.w) * u64::from(seg.rect.h);
                    metrics.encoded_bytes += data.len();
                    metrics.png_bands += usize::from(!seg.jpeg);
                    metrics.jpeg_bands += usize::from(seg.jpeg);
                }
                let id = self.next_stream.to_string();
                self.next_stream = (self.next_stream + 1) % 0x7FFF_FFFF;
                out.push(Instruction::new(
                    "img",
                    [
                        id.clone(),
                        COMP_OVER.to_string(),
                        "0".to_string(),
                        mimetype.to_string(),
                        seg.rect.x.to_string(),
                        seg.rect.y.to_string(),
                    ],
                ));
                for chunk in data.chunks(MAX_BLOB_BYTES) {
                    out.push(Instruction::new(
                        "blob",
                        [
                            id.clone(),
                            base64::engine::general_purpose::STANDARD.encode(chunk),
                        ],
                    ));
                }
                out.push(Instruction::new("end", [id]));
            }
        }
        self.spans.fill(DirtyRow::default());
        (out, metrics)
    }

    /// Encode `band` (one segment's row group or whole segment) with the
    /// codec the band's veto assigned it. The budgeted flush decides the
    /// codec per segment — the band-level gate is the only place the area
    /// gate can ever see a JPEG-eligible region, because a tile is capped
    /// far below [`JPEG_MIN_PIXELS`] — and passes the decision down, so
    /// tiles never starve into PNG-only output even under an unlimited
    /// budget. The `jpeg` flag comes from [`Self::band_segments`], which
    /// already honours the negotiated JPEG capability: a session without it
    /// decides PNG everywhere, exactly as before.
    fn encode_band_with_codec(&self, band: Rect, jpeg: bool) -> (Mime, Vec<u8>) {
        if jpeg {
            (Mime::Jpeg, self.encode_jpeg(band))
        } else {
            (Mime::Png, self.encode_png(band))
        }
    }

    /// Emit binary frames for everything dirty, then clear dirty state.
    /// Returns an empty vec when nothing changed.
    ///
    /// Same band computation, same adaptive PNG/JPEG choice and same dirty
    /// clearing as [`flush`], but each band becomes a single
    /// [`BinaryFrame`] carrying the raw encoded bytes instead of an
    /// `img`+`blob`…+`end` instruction sequence with base64 payloads. The
    /// caller decides which channel to use (only clients that announced the
    /// `binary` handshake instruction may receive frames).
    pub fn flush_binary(&mut self) -> Vec<FlushItem> {
        let mut out = vec![];
        let (kept, mut bands) = self.take_copies();
        // A pending deferred region (left by a budgeted flush) is re-encoded
        // from the current truth first: the unlimited path emits everything, so
        // one band per dirty region is the smallest, simplest output.
        if let Some(d) = self.take_deferred_union() {
            bands.insert(0, d);
        }
        for c in kept {
            out.push(FlushItem::Copy {
                src_x: c.src.x,
                src_y: c.src.y,
                w: c.src.w,
                h: c.src.h,
                dst_x: c.dst.x,
                dst_y: c.dst.y,
            });
        }
        if self.size_dirty {
            out.push(FlushItem::Size(self.w, self.h));
            self.size_dirty = false;
        }
        for band in bands {
            // The codec comes from the band's veto-assigned segments (see
            // [`Self::band_segments`]): a candidate band's flat segments
            // (text, line art, solid regions) stay lossless PNG while its
            // colourful segments follow the band's JPEG candidacy. Every
            // tile of a segment follows the segment's codec, and the
            // band-level area gate is never re-applied per tile.
            for seg in self.band_segments(band) {
                let (mime, data) = self.encode_segment(seg);
                let stream = self.next_stream;
                self.next_stream = (self.next_stream + 1) % 0x7FFF_FFFF;
                out.push(FlushItem::Frame(BinaryFrame {
                    stream,
                    x: seg.rect.x,
                    y: seg.rect.y,
                    mime,
                    data,
                }));
            }
        }
        self.spans.fill(DirtyRow::default());
        out
    }

    /// Budgeted binary flush: the byte-capped sibling of [`flush_binary`] for
    /// a transport that must not exceed a raw-image-bytes rate (proto-vnc's
    /// 3 Mbps mode).
    ///
    /// Emission order and accounting:
    ///
    /// * Recorded `copy` moves and the `size` item are **always** emitted
    ///   first, exactly as in [`flush_binary`]. They are textual control
    ///   items on the binary channel (never frames) and are **not** counted
    ///   against `budget` — the cap covers image payload bytes only.
    /// * Every dirty band — and every tile an earlier call could not release —
    ///   is encoded **exactly once**. A band is split vertically into tiles of
    ///   at most `min(budget, TILE_TARGET)` bytes (or one row, the minimum
    ///   granularity); the first call that sees the band does that encoding and
    ///   caches the tiles, later calls only replay the cached tiles. This is
    ///   what keeps a capped drain from re-encoding a shrinking-but-still-large
    ///   region on every call (the O(regionsize²/budget) quadratic that made a
    ///   large first frame take minutes in a debug build).
    /// * The codec comes from the band's **veto-assigned segments** (see
    ///   [`Self::band_segments`]): the band-level area/chroma/capability
    ///   gate decides JPEG candidacy once per dirty band, and the
    ///   conservative local veto splits a candidate band so flat content
    ///   merged into its bounding box (text, line art, solid regions) stays
    ///   pixel-exact PNG while colourful segments follow the candidacy.
    ///   Every tile of a segment follows the segment's codec; a per-tile
    ///   decision could never fire the 16384px area gate (tiles are capped
    ///   far below it), which starved colourful bands into PNG-only output
    ///   in BOTH cap states. The segmentation matches [`flush_binary`]'s
    ///   and [`flush`]'s for the same band, so the capped, uncapped and
    ///   unlimited routes agree. Tile splitting (and with it the per-tile
    ///   wire-byte accounting and the bounded-message guarantee in both cap
    ///   states) is unchanged.
    /// * Tiles are emitted front-to-back within `budget`; the first tile that
    ///   does not fit blocks everything behind it (order is preserved), so a
    ///   call always emits a contiguous prefix and the rest stays deferred for
    ///   the next refill. Capping tiles at `TILE_TARGET` — above the worst-case
    ///   single-row tile — means a cached tile always fits the next call's
    ///   budget, so progress never stalls on a quota that shrinks.
    /// * Deferred tiles are drained by the next limited call or by any
    ///   unlimited flush ([`flush_binary`], [`flush`] re-encode their union
    ///   from the current truth). Nothing is ever dropped.
    ///
    /// The returned items are the flush's complete output for this call; the
    /// caller sends them in order. `budget` counts **image WebSocket
    /// application bytes**: each emitted tile is charged its full wire cost —
    /// the 17-byte Guac binary-frame header ([`FRAME_HEADER_LEN`]) plus the
    /// PNG/JPEG payload — which is exactly one WebSocket binary message. The
    /// RFC6455 WebSocket frame header, TCP/TLS overhead, base64 and control
    /// instructions are not counted. (This is a stricter unit than the raw
    /// `encoded_bytes` [`flush_measured`] reports: charging payload-only
    /// against a wire budget would overspend and clamp to zero, letting the
    /// real wire rate drift above the cap.)
    pub fn flush_binary_limited(&mut self, budget: usize) -> Vec<FlushItem> {
        let mut out = vec![];
        let (kept, bands) = self.take_copies();
        for c in kept {
            out.push(FlushItem::Copy {
                src_x: c.src.x,
                src_y: c.src.y,
                w: c.src.w,
                h: c.src.h,
                dst_x: c.dst.x,
                dst_y: c.dst.y,
            });
        }
        if self.size_dirty {
            out.push(FlushItem::Size(self.w, self.h));
            self.size_dirty = false;
        }
        // Cached deferred tiles (the older work) go first, then this call's
        // dirty bands tiled and encoded once each.
        let mut work: VecDeque<DeferredTile> = std::mem::take(&mut self.deferred);
        // Tile payload granularity: at most the budget, but never above
        // TILE_TARGET, so a tile cached under a large budget still fits the
        // next call's (smaller one). The emission loop charges each tile's full
        // wire cost (header + payload) against `budget`; proto-vnc calls with a
        // budget >= BW_TILE_TARGET + FRAME_HEADER_LEN, above the worst-case
        // single-row tile, so a selected tile always fits the wire budget.
        let threshold = budget.min(TILE_TARGET);
        for band in bands {
            // The codec comes from the band's veto-assigned segments (see
            // [`Self::band_segments`]): a candidate band's flat segments
            // (text, line art, solid regions) stay lossless PNG while its
            // colourful segments follow the band's JPEG candidacy. Every
            // tile of a segment follows the segment's codec; a per-tile
            // decision could never fire the 16384px area gate (tiles are
            // capped far below it) and would starve colourful bands back
            // into PNG-only output. Small, monochrome and text bands fail
            // the band-level gate and stay pixel-exact PNG, exactly as in
            // the unlimited flush.
            for seg in self.band_segments(band) {
                self.tile_band(seg.rect, threshold, seg.jpeg, &mut work);
            }
        }
        // Emit tiles front-to-back within the budget. The first tile that does
        // not fit blocks everything behind it (order is preserved): a call
        // always emits a contiguous prefix and the remainder stays deferred.
        // `left` and each tile's cost are in **image WebSocket application
        // bytes** — the 17-byte Guac binary-frame header (`FRAME_HEADER_LEN`)
        // plus the encoded payload, i.e. exactly one WebSocket binary message
        // the bridge emits. The RFC6455 WebSocket frame header is the transport
        // layer and is not counted. Charging the exact per-tile wire cost (not
        // the raw payload) is what keeps the cap honest: the caller's budget is
        // wire bytes, so emitting a payload-only count would overspend and the
        // token bucket would clamp the overshoot to zero instead of carrying it
        // as debt — letting the real wire rate drift above the cap.
        let mut left = budget;
        let mut pending: VecDeque<DeferredTile> = VecDeque::new();
        let mut blocked = false;
        while let Some(tile) = work.pop_front() {
            let cost = tile.data.len() + FRAME_HEADER_LEN;
            if blocked || cost > left {
                blocked = true;
                pending.push_back(tile);
                continue;
            }
            let stream = self.next_stream;
            self.next_stream = (self.next_stream + 1) % 0x7FFF_FFFF;
            out.push(FlushItem::Frame(BinaryFrame {
                stream,
                x: tile.rect.x,
                y: tile.rect.y,
                mime: tile.mime,
                data: tile.data,
            }));
            left -= cost;
        }
        self.deferred = pending;
        self.spans.fill(DirtyRow::default());
        out
    }

    /// Encode one segment (`band` rect) into tiles of at most `threshold`
    /// bytes and push them onto
    /// `work` in top-to-bottom order. `jpeg` is the codec the segment's
    /// veto assigned it (see [`Self::flush_binary_limited`]); every
    /// tile follows it. Each tile is encoded exactly once — a tile cached by
    /// an earlier call is replayed, never re-encoded — which is what keeps a
    /// capped drain from degenerating into quadratic codec work.
    ///
    /// Splitting is geometric, not a halving recursion: a band whose worst-case
    /// raw bytes (`w·h·4`) fit the threshold becomes one tile (the common small
    /// band — a cursor, a text line, a solid region — stays a single frame); a
    /// larger band is cut into row groups sized from the worst-case raw bytes
    /// per row, with ~25% headroom for codec overhead, so each group normally
    /// encodes under the threshold in one pass. Halving-recursion instead would
    /// re-encode the band at every level — O(band·log band) codec work that
    /// made a full-desktop noise frame take seconds per pass in a debug build.
    fn tile_band(
        &self,
        band: Rect,
        threshold: usize,
        jpeg: bool,
        work: &mut VecDeque<DeferredTile>,
    ) {
        let worst_raw = (band.w as usize) * (band.h as usize) * 4;
        if worst_raw <= threshold {
            let (mime, data) = self.encode_band_with_codec(band, jpeg);
            if data.len() <= threshold || band.h <= 1 {
                work.push_back(DeferredTile {
                    rect: band,
                    mime,
                    data,
                });
                return;
            }
            // Codec overhead pushed a borderline band just over the threshold:
            // fall through to splitting so no tile exceeds it.
        }
        // Row-group height. PNG bands keep the raw-estimate split (a tile's
        // payload normally lands under the threshold in one pass). JPEG
        // bands use the finite height instead — the thin-slice fix; see
        // [`JPEG_TILE_ROWS`]. The halving in [`Self::tile_group`] is the
        // actual-compressed-size backoff: whatever the starting height, a
        // tile is only emitted at or under the caller's threshold (or the
        // single-row floor), so the budget accounting, the minimum-budget
        // progress guarantee and the gateway's hard cap are untouched.
        let rows = if jpeg {
            JPEG_TILE_ROWS.min(band.h as usize)
        } else {
            let row_bytes = (band.w as usize) * 4;
            (threshold / (row_bytes + row_bytes / 4)).max(1)
        };
        let mut y = 0u32;
        while y < band.h {
            let h = rows.min((band.h - y) as usize) as u32;
            let group = Rect::new(band.x, band.y + y as i32, band.w, h);
            self.tile_group(group, threshold, jpeg, work);
            y += h;
        }
    }

    /// Encode one row group; if it is somehow still over the threshold (a
    /// pathological width whose single row exceeds it), halve it. In the normal
    /// case a group is encoded exactly once and never split further. Every
    /// group follows its segment's codec decision.
    fn tile_group(
        &self,
        group: Rect,
        threshold: usize,
        jpeg: bool,
        work: &mut VecDeque<DeferredTile>,
    ) {
        let (mime, data) = self.encode_band_with_codec(group, jpeg);
        if data.len() <= threshold || group.h <= 1 {
            work.push_back(DeferredTile {
                rect: group,
                mime,
                data,
            });
            return;
        }
        let half = group.h / 2;
        let top = Rect::new(group.x, group.y, group.w, half);
        let bottom = Rect::new(group.x, group.y + half as i32, group.w, group.h - half);
        self.tile_group(top, threshold, jpeg, work);
        self.tile_group(bottom, threshold, jpeg, work);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fill `[0,w)x[0,h)` with saturated primaries so every pixel is "colourful".
    fn fill_colourful(d: &mut Display, w: u32, h: u32) {
        for y in 0..h {
            for x in 0..w {
                let c = match (x + y) % 3 {
                    0 => [255, 0, 0, 255],
                    1 => [0, 255, 0, 255],
                    _ => [0, 0, 255, 255],
                };
                d.put_pixel_raw(x, y, c);
            }
        }
    }

    #[test]
    fn small_band_stays_png_even_when_colourful() {
        let mut d = Display::new(200, 200);
        d.set_jpeg_enabled(true);
        fill_colourful(&mut d, 200, 200);
        // 32x32 = 1024 px is below JPEG_MIN_PIXELS, so the area gate wins.
        assert!(!d.prefers_jpeg(Rect::new(0, 0, 32, 32)));
        // The boundary: 127x128 = 16256 px is still below the 16384 threshold.
        assert!(!d.prefers_jpeg(Rect::new(0, 0, 127, 128)));
        // 128x128 = 16384 px meets the area gate and is fully colourful -> JPEG.
        assert!(d.prefers_jpeg(Rect::new(0, 0, 128, 128)));
    }

    #[test]
    fn large_monochrome_band_stays_png() {
        let mut d = Display::new(128, 128);
        d.set_jpeg_enabled(true);
        d.fill_rect(Rect::new(0, 0, 128, 128), [128, 128, 128, 255]);
        // Grey has zero channel spread, so the colourfulness gate keeps it PNG.
        assert!(!d.prefers_jpeg(Rect::new(0, 0, 128, 128)));
    }

    #[test]
    fn large_colourful_band_uses_jpeg() {
        let mut d = Display::new(128, 128);
        d.set_jpeg_enabled(true);
        fill_colourful(&mut d, 128, 128);
        assert!(d.prefers_jpeg(Rect::new(0, 0, 128, 128)));
    }

    /// Count the binary frames of a flush item list as (frames, jpeg).
    fn count_codec_frames(items: &[FlushItem]) -> (usize, usize) {
        let mut frames = 0;
        let mut jpeg = 0;
        for item in items {
            if let FlushItem::Frame(f) = item {
                frames += 1;
                jpeg += usize::from(f.mime == Mime::Jpeg);
            }
        }
        (frames, jpeg)
    }

    /// The budgeted flush decides the codec ONCE per dirty band: a large
    /// colourful band produces JPEG tiles even under an UNLIMITED budget —
    /// the former per-tile decision could never fire the 16384px area gate
    /// (tiles are capped far below it) and starved the band into PNG-only
    /// output in both cap states.
    #[test]
    fn limited_flush_jpegs_tiles_of_a_large_colourful_band() {
        let mut d = Display::new(512, 512);
        d.set_jpeg_enabled(true);
        fill_colourful(&mut d, 512, 512);
        d.mark_dirty(Rect::new(0, 0, 512, 512));
        let items = d.flush_binary_limited(usize::MAX);
        let (frames, jpeg) = count_codec_frames(&items);
        assert!(
            frames >= 2,
            "a 512x512 band must tile under the 32 KiB target, got {frames} frame(s)"
        );
        assert_eq!(
            frames, jpeg,
            "every tile follows the band codec: {jpeg}/{frames} jpeg"
        );
    }

    /// Small and monochrome bands stay PNG under the budgeted flush: the
    /// band-level decision fails the area / chroma gates, so tiny and
    /// text-like regions keep pixel-exact PNG (no capability loss, no
    /// behaviour change for them).
    #[test]
    fn limited_flush_keeps_small_and_monochrome_bands_png() {
        // A fresh display starts fully dirty; consume that first so the
        // assertions see exactly the region marked below.
        let mut d = Display::new(200, 200);
        d.set_jpeg_enabled(true);
        fill_colourful(&mut d, 200, 200);
        let _ = d.flush_binary_limited(usize::MAX);
        // Small colourful region: below the 16384px area gate.
        d.mark_dirty(Rect::new(0, 0, 32, 32));
        let items = d.flush_binary_limited(usize::MAX);
        let (frames, jpeg) = count_codec_frames(&items);
        assert!(frames >= 1, "the small band must emit a frame");
        assert_eq!(jpeg, 0, "a 32x32 band must stay PNG");

        // Large monochrome band: zero chroma fails the colour gate.
        let mut d = Display::new(512, 512);
        d.set_jpeg_enabled(true);
        d.fill_rect(Rect::new(0, 0, 512, 512), [120, 120, 120, 255]);
        let items = d.flush_binary_limited(usize::MAX);
        let (frames, jpeg) = count_codec_frames(&items);
        assert!(frames >= 2, "the monochrome band must tile, got {frames}");
        assert_eq!(jpeg, 0, "a monochrome band must stay PNG");
    }

    /// The limited and unlimited routes agree on the codec for the same band:
    /// both decide once per band, so a session's capped, uncapped and
    /// text-channel output never disagree about a region's codec.
    #[test]
    fn limited_and_unlimited_flushes_agree_on_band_codec() {
        let mut a = Display::new(256, 256);
        a.set_jpeg_enabled(true);
        fill_colourful(&mut a, 256, 256);
        a.mark_dirty(Rect::new(0, 0, 256, 256));
        let (bframes, bjpeg) = count_codec_frames(&a.flush_binary());

        let mut b = Display::new(256, 256);
        b.set_jpeg_enabled(true);
        fill_colourful(&mut b, 256, 256);
        b.mark_dirty(Rect::new(0, 0, 256, 256));
        let (lframes, ljpeg) = count_codec_frames(&b.flush_binary_limited(usize::MAX));

        assert!(bjpeg > 0, "flush_binary must JPEG the colourful band");
        assert!(ljpeg > 0, "the limited route must JPEG the same band");
        assert_eq!(bjpeg, bframes, "flush_binary: one JPEG band");
        assert_eq!(ljpeg, lframes, "limited: every tile follows the band codec");
        assert!(
            lframes >= bframes,
            "tiling only adds frames: {} vs {}",
            lframes,
            bframes
        );
    }

    #[test]
    fn sparse_colour_in_a_large_band_stays_png() {
        let mut d = Display::new(128, 128);
        d.set_jpeg_enabled(true);
        d.fill_rect(Rect::new(0, 0, 128, 128), [128, 128, 128, 255]);
        // A small red patch covers ~1.6% of the band, under the 10% threshold.
        d.fill_rect(Rect::new(0, 0, 16, 16), [255, 0, 0, 255]);
        assert!(!d.prefers_jpeg(Rect::new(0, 0, 128, 128)));
    }

    #[test]
    fn jpeg_gate_follows_the_client_capability() {
        // Default (a client that announced nothing): even a huge, fully
        // colourful band stays lossless PNG — flush() must never emit a format
        // the client did not ask for.
        let mut d = Display::new(256, 256);
        assert!(!d.jpeg_enabled());
        fill_colourful(&mut d, 256, 256);
        let mimes: Vec<_> = d
            .flush()
            .into_iter()
            .filter(|i| i.opcode == "img")
            .map(|i| i.args[3].clone())
            .collect();
        assert_eq!(mimes, vec!["image/png".to_string()]);
        // The plugin enabling the gate after a `image/jpeg` handshake claim:
        // the same band now takes the JPEG path.
        d.set_jpeg_enabled(true);
        d.mark_dirty(Rect::new(0, 0, 256, 256));
        let mimes: Vec<_> = d
            .flush()
            .into_iter()
            .filter(|i| i.opcode == "img")
            .map(|i| i.args[3].clone())
            .collect();
        assert_eq!(mimes, vec!["image/jpeg".to_string()]);
    }

    #[test]
    fn encode_jpeg_produces_a_jpeg_stream() {
        let mut d = Display::new(64, 64);
        fill_colourful(&mut d, 64, 64);
        let jpg = d.encode_jpeg(Rect::new(0, 0, 64, 64));
        assert!(jpg.len() > 2, "jpeg output must not be empty");
        // JPEG starts with the SOI marker and ends with EOI.
        assert_eq!(&jpg[..2], &[0xFF, 0xD8], "missing SOI marker");
        assert_eq!(&jpg[jpg.len() - 2..], &[0xFF, 0xD9], "missing EOI marker");
    }

    #[test]
    fn flush_binary_emits_one_frame_per_band_and_clears_dirty() {
        let mut d = Display::new(64, 32);
        // First flush: size + one full-screen band.
        let items = d.flush_binary();
        assert!(matches!(items[0], FlushItem::Size(64, 32)));
        let frames: Vec<_> = items[1..]
            .iter()
            .map(|i| match i {
                FlushItem::Frame(f) => f,
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].x, 0);
        assert_eq!(frames[0].y, 0);
        assert_eq!(frames[0].mime, Mime::Png);
        // A PNG signature: the frame carries raw encoded bytes, not base64.
        assert_eq!(&frames[0].data[..4], &[0x89, b'P', b'N', b'G']);
        // Dirty state cleared: a second flush emits nothing.
        assert!(d.flush_binary().is_empty());
        // A fresh dirty band gets the next stream id.
        d.fill_rect(Rect::new(0, 0, 8, 8), [1, 2, 3, 255]);
        let items = d.flush_binary();
        assert_eq!(items.len(), 1);
        match &items[0] {
            FlushItem::Frame(f) => {
                assert_eq!(f.stream, 1);
                assert_eq!(f.x, 0);
                assert_eq!(f.y, 0);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn flush_binary_matches_flush_band_geometry() {
        let mut a = Display::new(100, 50);
        let mut b = Display::new(100, 50);
        a.fill_rect(Rect::new(10, 5, 30, 20), [9, 9, 9, 255]);
        b.fill_rect(Rect::new(10, 5, 30, 20), [9, 9, 9, 255]);
        let text = a.flush();
        let binary = b.flush_binary();
        // size + img + blob(s) + end  vs  size + frame(s)
        let text_bands: Vec<_> = text
            .iter()
            .filter(|i| i.opcode == "img")
            .map(|i| (i.args[4].clone(), i.args[5].clone()))
            .collect();
        let bin_bands: Vec<_> = binary
            .iter()
            .filter_map(|i| match i {
                FlushItem::Frame(f) => Some((f.x.to_string(), f.y.to_string())),
                FlushItem::Size(..) | FlushItem::Copy { .. } => None,
            })
            .collect();
        assert_eq!(text_bands, bin_bands);
        // The size instruction and the size item agree.
        assert_eq!(text[0].opcode, "size");
        assert!(matches!(binary[0], FlushItem::Size(100, 50)));
    }

    #[test]
    fn flush_binary_jpeg_gate_follows_the_capability() {
        let mut d = Display::new(256, 256);
        fill_colourful(&mut d, 256, 256);
        let mimes: Vec<_> = d
            .flush_binary()
            .iter()
            .filter_map(|i| match i {
                FlushItem::Frame(f) => Some(f.mime),
                FlushItem::Size(..) | FlushItem::Copy { .. } => None,
            })
            .collect();
        // Default (no JPEG capability): lossless PNG only.
        assert_eq!(mimes, vec![Mime::Png]);
        d.set_jpeg_enabled(true);
        d.mark_dirty(Rect::new(0, 0, 256, 256));
        let mimes: Vec<_> = d
            .flush_binary()
            .iter()
            .filter_map(|i| match i {
                FlushItem::Frame(f) => Some(f.mime),
                FlushItem::Size(..) | FlushItem::Copy { .. } => None,
            })
            .collect();
        assert_eq!(mimes, vec![Mime::Jpeg]);
    }

    #[test]
    fn put_row_raw_writes_a_row_and_forces_opaque_alpha() {
        let mut d = Display::new(8, 4);
        let src = [
            10, 20, 30, 7, // alpha must be forced to 255
            40, 50, 60, 200,
        ];
        d.put_row_raw(2, 1, &src);
        assert_eq!(d.pixel(2, 1), Some([10, 20, 30, 255]));
        assert_eq!(d.pixel(3, 1), Some([40, 50, 60, 255]));
        // Untouched pixels stay as initialised.
        assert_eq!(d.pixel(0, 1), Some([0, 0, 0, 0]));
    }

    #[test]
    fn put_row_raw_clips_to_the_framebuffer() {
        let mut d = Display::new(4, 2);
        // A 6-pixel run starting at x=1 on a 4-wide framebuffer: only the
        // first 3 pixels fit (columns 1..3), the rest clip.
        let src: Vec<u8> = (0..6u8).flat_map(|i| [i, i, i, 255]).collect();
        d.put_row_raw(1, 0, &src);
        assert_eq!(d.pixel(1, 0), Some([0, 0, 0, 255]));
        assert_eq!(d.pixel(2, 0), Some([1, 1, 1, 255]));
        assert_eq!(d.pixel(3, 0), Some([2, 2, 2, 255]));
        assert_eq!(d.pixel(0, 0), Some([0, 0, 0, 0]));
        // A row past the bottom is dropped without panicking.
        d.put_row_raw(0, 5, &src);
    }

    #[test]
    fn take_dirty_bounds_reports_and_clears_a_dirty_band() {
        let mut d = Display::new(64, 48);
        // A fresh Display marks everything dirty on construction.
        let bounds = d.take_dirty_bounds().expect("fresh display is dirty");
        assert_eq!((bounds.x, bounds.y, bounds.w, bounds.h), (0, 0, 64, 48));
        // Taking it cleared the dirty state.
        assert!(d.take_dirty_bounds().is_none());
        // A single band is reported exactly and then cleared.
        d.fill_rect(Rect::new(10, 8, 20, 12), [9, 9, 9, 255]);
        let bounds = d.take_dirty_bounds().expect("band is dirty");
        assert_eq!((bounds.x, bounds.y, bounds.w, bounds.h), (10, 8, 20, 12));
        assert!(d.take_dirty_bounds().is_none());
    }

    #[test]
    fn take_dirty_bounds_unions_scattered_bands_into_one_box() {
        let mut d = Display::new(100, 100);
        d.take_dirty_bounds(); // clear the construction-time full dirty
        d.fill_rect(Rect::new(5, 5, 10, 10), [1, 2, 3, 255]);
        d.fill_rect(Rect::new(60, 70, 30, 20), [4, 5, 6, 255]);
        let bounds = d.take_dirty_bounds().expect("dirty");
        // Union of [5,15)x[5,15) and [60,90)x[70,90) -> [5,90)x[5,90).
        assert_eq!((bounds.x, bounds.y, bounds.w, bounds.h), (5, 5, 85, 85));
    }

    #[test]
    fn take_dirty_bounds_includes_recorded_copy_regions() {
        let mut d = Display::new(64, 64);
        d.take_dirty_bounds(); // clear construction-time dirty
                               // Paint a source band, flush it clean, then record a replayable copy
                               // of it elsewhere (the call-time gate records a CopyOp and marks no
                               // dirty span, so only the copy list carries the change).
        d.fill_rect(Rect::new(0, 0, 16, 16), [7, 7, 7, 255]);
        d.flush();
        assert!(!d.is_dirty());
        d.copy_rect(Rect::new(0, 0, 16, 16), 32, 32);
        // The copy is recorded (replayable: source and destination clean).
        let bounds = d.take_dirty_bounds().expect("copy is a change");
        // Union of src [0,16)x[0,16) and dst [32,48)x[32,48) -> [0,48)x[0,48).
        assert_eq!((bounds.x, bounds.y, bounds.w, bounds.h), (0, 0, 48, 48));
        assert!(d.take_dirty_bounds().is_none());
    }

    #[test]
    fn take_dirty_bounds_after_resize_covers_the_whole_framebuffer() {
        let mut d = Display::new(32, 32);
        d.take_dirty_bounds();
        d.resize(48, 40);
        // A resize re-encodes everything: the whole new framebuffer is dirty.
        let bounds = d.take_dirty_bounds().expect("resize dirties all");
        assert_eq!((bounds.x, bounds.y, bounds.w, bounds.h), (0, 0, 48, 40));
        assert!(d.take_dirty_bounds().is_none());
    }

    /// Deterministic pseudo-random pixels (an LCG, no external dependency):
    /// high-entropy content so the PNG encoder cannot compress it away and the
    /// byte-budget tiling has a realistic payload to split.
    fn paint_noise(d: &mut Display, x: u32, y: u32, w: u32, h: u32, seed: &mut u32) {
        for dy in 0..h {
            for dx in 0..w {
                *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let r = (*seed >> 8) as u8;
                let g = (*seed >> 16) as u8;
                let b = (*seed >> 24) as u8;
                d.put_pixel_raw(x + dx, y + dy, [r, g, b, 255]);
            }
        }
    }

    /// The frames' raw payload bytes, in order.
    fn frame_bytes(items: &[FlushItem]) -> Vec<usize> {
        items
            .iter()
            .filter_map(|i| match i {
                FlushItem::Frame(f) => Some(f.payload_len()),
                _ => None,
            })
            .collect()
    }

    /// The frames' (x, y, w, h) geometry, in order.
    fn frame_rects(items: &[FlushItem]) -> Vec<(i32, i32, u32, u32)> {
        items
            .iter()
            .filter_map(|i| match i {
                FlushItem::Frame(f) => {
                    // The PNG header carries the tile dimensions.
                    let (w, h) = png_dims(&f.data, f.mime);
                    Some((f.x, f.y, w, h))
                }
                _ => None,
            })
            .collect()
    }

    /// Tile dimensions from a PNG payload (the tiling tests force the PNG
    /// path with `set_jpeg_enabled(false)`). `read_info` validates the PNG
    /// header; the payloads come straight from `encode_png`, so they are
    /// complete by construction.
    fn png_dims(data: &[u8], mime: Mime) -> (u32, u32) {
        if mime != Mime::Png {
            return (0, 0);
        }
        let decoder = png::Decoder::new(std::io::Cursor::new(data));
        let reader = decoder.read_info().expect("png info");
        reader.info().size()
    }

    #[test]
    fn limited_flush_splits_a_band_to_its_budget_and_tiles_it_exactly() {
        let mut d = Display::new(64, 32);
        d.set_jpeg_enabled(false); // force the PNG path for deterministic sizes
        paint_noise(&mut d, 0, 0, 64, 32, &mut 0x1234_5678);
        // Drain with a small budget: every call emits a contiguous prefix of
        // row tiles within its budget, and the rows covered across calls are
        // exactly 0..32 with no gap and no overlap — and no call ever exceeds
        // its budget.
        let budget = 1_024;
        let mut row = 0u32;
        let mut calls = 0;
        while d.is_dirty() {
            calls += 1;
            assert!(calls < 64, "the drain must converge, not spin");
            let items = d.flush_binary_limited(budget);
            let sizes = frame_bytes(&items);
            let total: usize = sizes.iter().sum();
            assert!(
                total <= budget,
                "emitted bytes {total} exceed budget {budget}"
            );
            let mut prev_end = if calls == 1 { 0u32 } else { row };
            for f in items.iter().filter_map(|i| match i {
                FlushItem::Frame(f) => Some(f),
                _ => None,
            }) {
                assert_eq!(f.x, 0, "tiles keep the full width");
                assert_eq!(
                    f.y as u32, prev_end,
                    "tile at row {} continues at {}",
                    f.y, prev_end
                );
                let (w, h) = png_dims(&f.data, f.mime);
                assert_eq!(w, 64);
                prev_end += h;
            }
            row = prev_end;
        }
        assert_eq!(row, 32, "the tiles cover every row exactly once");
        assert!(calls >= 2, "a ~7KB noise band cannot fit one 1KB budget");
    }

    #[test]
    fn limited_flush_defers_what_the_budget_cannot_carry() {
        let mut d = Display::new(64, 32);
        d.set_jpeg_enabled(false);
        paint_noise(&mut d, 0, 0, 64, 32, &mut 0x9E37_79B9);
        // A budget below the smallest possible tile (one row of noise): the
        // whole band defers, nothing image-wise is emitted, and the display
        // stays dirty.
        let items = d.flush_binary_limited(4);
        assert!(
            frame_bytes(&items).is_empty(),
            "a 4-byte budget must emit no image payload"
        );
        assert!(d.is_dirty(), "the deferred band keeps the display dirty");
        // A realistic budget then drains everything across calls.
        let budget = 2_048;
        let mut calls = 0;
        while d.is_dirty() {
            calls += 1;
            assert!(calls < 64, "the drain must converge, not spin");
            let items = d.flush_binary_limited(budget);
            let total: usize = frame_bytes(&items).iter().sum();
            assert!(total <= budget);
        }
        assert!(!d.is_dirty(), "everything emitted: the display is clean");
    }

    #[test]
    fn limited_flush_always_emits_size_and_copies_and_fits_a_small_band() {
        let mut d = Display::new(32, 16);
        d.set_jpeg_enabled(false);
        d.take_dirty_bounds(); // clear the construction-time full dirty state
        d.fill_rect(Rect::new(0, 0, 8, 8), [1, 2, 3, 255]);
        // A solid-colour band encodes tiny: a modest budget carries it in
        // ONE frame, and the size item leads regardless.
        let items = d.flush_binary_limited(256);
        assert!(matches!(items[0], FlushItem::Size(32, 16)));
        let frames: Vec<_> = items[1..]
            .iter()
            .filter_map(|i| match i {
                FlushItem::Frame(f) => Some(f),
                _ => None,
            })
            .collect();
        assert_eq!(frames.len(), 1, "a fitting band is one frame");
        assert_eq!((frames[0].x, frames[0].y), (0, 0));
        assert_eq!(png_dims(&frames[0].data, frames[0].mime), (8, 8));
        assert!(frame_bytes(&items)[0] <= 256);
        assert!(!d.is_dirty());
        // Even a zero budget emits the textual items first; with a pending
        // band, the band defers and the display stays dirty.
        let mut e = Display::new(32, 16);
        e.fill_rect(Rect::new(0, 0, 8, 8), [9, 9, 9, 255]);
        e.flush_binary(); // clean state
        e.copy_rect(Rect::new(0, 0, 8, 8), 16, 0); // replayable: recorded
        e.fill_rect(Rect::new(0, 8, 8, 8), [1, 1, 1, 255]); // a band to defer
        let items = e.flush_binary_limited(0);
        assert!(
            matches!(
                items[0],
                FlushItem::Copy {
                    dst_x: 16,
                    dst_y: 0,
                    ..
                }
            ),
            "a recorded copy is textual control: emitted even at zero budget, got {items:?}"
        );
        assert!(
            frame_bytes(&items).is_empty(),
            "zero budget emits no frames"
        );
        assert!(e.is_dirty(), "the band stays deferred for the next call");
    }

    #[test]
    fn unlimited_flush_drains_a_pending_deferred_region() {
        let mut d = Display::new(64, 32);
        d.set_jpeg_enabled(false);
        paint_noise(&mut d, 0, 0, 64, 32, &mut 0x27D4_E2B1);
        let limited = d.flush_binary_limited(4); // defer everything
                                                 // The limited call already emitted the (textual) size item; the
                                                 // deferred band is what remains.
        assert!(d.is_dirty());
        assert!(matches!(limited[0], FlushItem::Size(64, 32)));
        // The unlimited binary flush must carry the deferred region too —
        // nothing may be dropped when shaping stops.
        let items = d.flush_binary();
        let covered: u32 = frame_rects(&items).iter().map(|r| r.3).sum();
        assert_eq!(covered, 32, "the deferred band is re-encoded in full");
        assert!(!d.is_dirty());
        // The text flush drains it as well.
        let mut t = Display::new(64, 32);
        t.set_jpeg_enabled(false);
        paint_noise(&mut t, 0, 0, 64, 32, &mut 0x27D4_E2B1);
        let _ = t.flush_binary_limited(4);
        let ins = t.flush();
        assert!(
            ins.iter().any(|i| i.opcode == "img"),
            "the text flush must carry the deferred band, got {:?}",
            ins.iter().map(|i| &i.opcode).collect::<Vec<_>>()
        );
        assert!(!t.is_dirty());
    }

    #[test]
    fn a_pending_deferred_region_blocks_copy_replay() {
        let mut d = Display::new(64, 32);
        d.set_jpeg_enabled(false);
        // Paint a source band, flush it clean, then defer a region that
        // overlaps the source: a copy out of the source must NOT replay
        // (the client has not received the deferred pixels yet).
        d.fill_rect(Rect::new(0, 0, 16, 16), [7, 7, 7, 255]);
        let _ = d.flush_binary();
        paint_noise(&mut d, 0, 0, 16, 16, &mut 0x5BF0_316C);
        d.mark_dirty(Rect::new(0, 0, 16, 16)); // put_pixel_raw does not mark
        let _ = d.flush_binary_limited(4); // defer the repainted source
        assert!(d.is_dirty());
        d.copy_rect(Rect::new(0, 0, 16, 16), 32, 0);
        // Not replayable: the destination goes out as an ordinary band and no
        // copy item is recorded.
        let items = d.flush_binary_limited(1 << 20);
        assert!(
            !items
                .iter()
                .any(|i| matches!(i, FlushItem::Copy { dst_x: 32, .. })),
            "a copy overlapping a pending deferred region must not replay"
        );
        assert!(
            items.iter().any(|i| matches!(
                i,
                FlushItem::Frame(f) if f.x == 32 && f.y == 0
            )),
            "the destination is re-encoded as a band instead"
        );
        // The same copy WITHOUT a pending deferred region still replays
        // (the gate change must not break the clean case).
        let mut e = Display::new(64, 32);
        e.fill_rect(Rect::new(0, 0, 16, 16), [7, 7, 7, 255]);
        let _ = e.flush_binary();
        e.copy_rect(Rect::new(0, 0, 16, 16), 32, 0);
        let items = e.flush_binary();
        assert!(matches!(items[0], FlushItem::Copy { dst_x: 32, .. }));
    }

    #[test]
    fn a_resize_drops_a_pending_deferred_region() {
        let mut d = Display::new(64, 32);
        d.set_jpeg_enabled(false);
        paint_noise(&mut d, 0, 0, 64, 32, &mut 0x8A5B_2C1D);
        let _ = d.flush_binary_limited(4); // defer everything
        assert!(d.is_dirty());
        // Resize: the full-frame dirty state supersedes the stale box (which
        // names pixels under the old geometry).
        d.resize(48, 24);
        let items = d.flush_binary();
        assert!(matches!(items[0], FlushItem::Size(48, 24)));
        let covered: u32 = frame_rects(&items[1..]).iter().map(|r| r.3).sum();
        assert_eq!(covered, 24, "the resize re-encodes the whole new frame");
        assert!(!d.is_dirty());
    }

    /// Decode a PNG frame's RGBA pixels and blit them onto a blank buffer at
    /// the frame's position — what a client renderer does with each binary
    /// frame. The tiling tests force the PNG path (`set_jpeg_enabled(false)`),
    /// so a non-PNG mime is a bug.
    fn replay_binary_frames(frames: &[BinaryFrame], w: u32, h: u32) -> Vec<u8> {
        let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
        for f in frames {
            assert_eq!(f.mime, Mime::Png, "the test forces the PNG path");
            let decoder = png::Decoder::new(std::io::Cursor::new(&f.data));
            let mut reader = decoder.read_info().expect("png info");
            let mut out = vec![0u8; reader.output_buffer_size().expect("png buffer size")];
            let info = reader.next_frame(&mut out).expect("png frame");
            assert_eq!(
                info.color_type,
                png::ColorType::Rgba,
                "encode_png writes Rgba"
            );
            let fw = info.width as usize;
            let fh = info.height as usize;
            let bytes = &out[..info.buffer_size()];
            for row in 0..fh {
                let src = &bytes[row * fw * 4..(row + 1) * fw * 4];
                let dst_y = (f.y + row as i32) as usize;
                let dst_x = f.x as usize;
                let start = (dst_y * w as usize + dst_x) * 4;
                buf[start..start + fw * 4].copy_from_slice(src);
            }
        }
        buf
    }

    /// A budgeted flush defers tiles; a later local overwrite must invalidate
    /// the stale tiles it overlaps — dropping them and re-dirtying their
    /// ENTIRE rect, not just the overlap — and the eventual drain must converge
    /// to the framebuffer's current truth with no stale pixel and no gap.
    #[test]
    fn mark_dirty_invalidates_overlapping_deferred_tiles_and_the_drain_converges() {
        let mut d = Display::new(64, 64);
        d.set_jpeg_enabled(false); // deterministic PNG tiles
        d.take_dirty_bounds(); // clear the construction-time full-frame dirty

        // Region A: noise over the top half.
        let a = Rect::new(0, 0, 64, 32);
        paint_noise(&mut d, 0, 0, 64, 32, &mut 0xC0FF_EE01);
        d.mark_dirty(a);

        // A budget below one noise row tile defers the whole region: a 64-wide
        // noise row splits into 64x1 tiles, so A becomes one tile per row.
        let items = d.flush_binary_limited(4);
        assert!(
            frame_bytes(&items).is_empty(),
            "a 4-byte budget emits no image payload"
        );
        assert!(!d.deferred.is_empty(), "the noise region is deferred");
        let deferred_before: Vec<Rect> = d.deferred.iter().map(|t| t.rect).collect();
        assert!(
            deferred_before.iter().all(|r| r.w == 64 && r.h == 1),
            "each deferred tile is one full-width row, got {deferred_before:?}"
        );

        // Local overwrite: a sub-region of A becomes solid red.
        let sub = Rect::new(8, 4, 16, 8);
        d.fill_rect(sub, [255, 0, 0, 255]);

        // (a) Every deferred tile overlapping `sub` is invalidated (dropped):
        //     none may still overlap it. Without invalidation the stale tiles
        //     would survive here.
        assert!(
            d.deferred.iter().all(|t| !t.rect.intersects(&sub)),
            "no deferred tile may still overlap the overwritten sub-region"
        );
        // The tiles that overlapped `sub` (rows 4..12) are exactly the ones
        // dropped; the rest survive.
        let dropped: Vec<Rect> = deferred_before
            .iter()
            .filter(|r| r.intersects(&sub))
            .copied()
            .collect();
        assert_eq!(
            dropped.len(),
            8,
            "rows 4..12 of A overlap the sub-region, got {dropped:?}"
        );
        assert_eq!(
            d.deferred.len(),
            deferred_before.len() - dropped.len(),
            "only the overlapping tiles were dropped"
        );

        // (b) Each dropped tile's ENTIRE rect is re-marked dirty — including a
        //     strip outside the sub-region's x-range. Re-dirtying only the
        //     overlap would leave the tile's remaining pixels never re-sent.
        assert!(
            d.rect_dirty(&Rect::new(0, 4, 8, 1)),
            "the dropped tile's strip left of the sub-region is re-dirty"
        );
        assert!(
            d.rect_dirty(&Rect::new(24, 4, 40, 1)),
            "the dropped tile's strip right of the sub-region is re-dirty"
        );

        // Drain with CONTINUOUS budgeted flushes — the realistic VNC path,
        // where deferred tiles carry across calls — not a single unlimited
        // flush (which would re-encode the deferred union from current truth
        // regardless of invalidation). A 1 KiB budget spans several calls, so
        // the invalidated tiles' full regions are re-sent from current truth
        // across the drain. Verify full pixel convergence: replaying every
        // emitted frame onto a blank buffer reproduces the framebuffer exactly
        // — no stale pixel, no gap.
        let mut frames: Vec<BinaryFrame> = vec![];
        let mut calls = 0;
        while d.is_dirty() {
            calls += 1;
            assert!(calls < 64, "the drain must converge, not spin");
            let items = d.flush_binary_limited(1_024);
            for item in items {
                if let FlushItem::Frame(f) = item {
                    frames.push(f);
                }
            }
        }
        assert!(
            calls >= 2,
            "the limited drain must span several calls (continuous drain), got {calls}"
        );
        assert!(!d.is_dirty(), "everything emitted: the display is clean");
        let replay = replay_binary_frames(&frames, 64, 64);
        assert_eq!(
            replay,
            d.framebuffer().to_vec(),
            "full pixel convergence after a local overwrite of deferred tiles"
        );
    }

    /// Terminal-style text region: black ground with white glyph-like blocks
    /// on a 24px line grid — monochrome (chroma 0), the class the local veto
    /// must protect. Deterministic (no RNG): every 7th cell is a space.
    fn paint_text_like(d: &mut Display, x0: u32, y0: u32, w: u32, h: u32) {
        d.fill_rect(Rect::new(x0 as i32, y0 as i32, w, h), [0, 0, 0, 255]);
        let line_h = 24u32;
        let glyph_w = 10u32;
        let gap = 6u32;
        let mut cell = 0u32;
        let mut y = y0;
        while y + line_h <= y0 + h {
            let mut x = x0 + 4;
            while x + glyph_w <= x0 + w {
                cell += 1;
                if cell % 7 != 3 {
                    for dy in 4..line_h - 4 {
                        for dx in 0..glyph_w {
                            d.put_pixel_raw(x + dx, y + dy, [235, 235, 235, 255]);
                        }
                    }
                }
                x += glyph_w + gap;
            }
            y += line_h;
        }
    }

    /// Decode a PNG frame payload into (width, height, RGBA bytes).
    fn decode_png_rgba(data: &[u8]) -> (u32, u32, Vec<u8>) {
        let decoder = png::Decoder::new(std::io::Cursor::new(data));
        let mut reader = decoder.read_info().expect("png info");
        let mut buf = vec![0; reader.output_buffer_size().expect("png buffer")];
        let info = reader.next_frame(&mut buf).expect("png frame");
        assert_eq!(
            info.color_type,
            png::ColorType::Rgba,
            "encode_png writes Rgba"
        );
        (info.width, info.height, buf[..info.buffer_size()].to_vec())
    }

    /// The framebuffer's RGBA rows for `rect`, in order.
    fn fb_region(d: &Display, rect: Rect) -> Vec<u8> {
        let (w, _) = d.size();
        let mut out = Vec::with_capacity((rect.w * rect.h * 4) as usize);
        for y in rect.y as u32..rect.y as u32 + rect.h {
            let o = ((y * w + rect.x as u32) * 4) as usize;
            out.extend_from_slice(&d.framebuffer()[o..o + (rect.w * 4) as usize]);
        }
        out
    }

    /// The mixed-band regression: a dirty band whose bounding box merged a
    /// photo region with a terminal-style text region must JPEG the photo
    /// subregion and keep the text subregion a pixel-exact lossless PNG —
    /// on both the unlimited and the budgeted route, with the text
    /// subregion covered exactly once (the segments partition the band).
    #[test]
    fn mixed_band_jpegs_photo_subregion_and_keeps_text_subregion_pixel_exact() {
        let paint = |d: &mut Display| {
            // Photo: high-entropy colour on the left 320 columns...
            paint_noise(d, 0, 0, 320, 256, &mut 0xA5E0_0001);
            // ...terminal-style text on the right 192 columns (chroma 0).
            paint_text_like(d, 320, 0, 192, 256);
            d.mark_dirty(Rect::new(0, 0, 512, 256));
        };
        let mut d = Display::new(512, 256);
        d.set_jpeg_enabled(true);
        paint(&mut d);
        // The band is a JPEG candidate (62.5% colourful columns)...
        assert!(d.prefers_jpeg(Rect::new(0, 0, 512, 256)));

        // Unlimited route: exactly two segments — the photo columns as one
        // JPEG frame, the text columns as one pixel-exact PNG frame.
        let items = d.flush_binary();
        let mut saw_photo_jpeg = false;
        let mut text_cover = vec![0u16; (192 * 256) as usize];
        for item in &items {
            let FlushItem::Frame(f) = item else { continue };
            if f.mime == Mime::Jpeg {
                assert_eq!(
                    &f.data[..2],
                    &[0xFF, 0xD8],
                    "JPEG frames must carry a JPEG stream"
                );
                assert_eq!(f.x, 0, "the photo segment starts at column 0");
                saw_photo_jpeg = true;
                continue;
            }
            assert!(f.x >= 320, "text frames start at the text columns");
            let (w, h, rgba) = decode_png_rgba(&f.data);
            let rect = Rect::new(f.x, f.y, w, h);
            assert_eq!(
                rgba,
                fb_region(&d, rect),
                "text subregion pixels must be exact"
            );
            for yy in 0..h {
                for xx in 0..w {
                    let px = f.x as u32 + xx;
                    text_cover[((f.y as u32 + yy) * 192 + (px - 320)) as usize] += 1;
                }
            }
        }
        assert!(saw_photo_jpeg, "the photo subregion must emit JPEG");
        assert!(
            text_cover.iter().all(|&c| c == 1),
            "the text subregion must be covered exactly once by exact PNG"
        );

        // The budgeted route agrees: JPEG tiles only in the photo columns,
        // pixel-exact PNG tiles in the text columns, and a full drain.
        let mut e = Display::new(512, 256);
        e.set_jpeg_enabled(true);
        paint(&mut e);
        let mut text_exact = true;
        let mut saw_limited_jpeg = false;
        let mut calls = 0;
        while e.is_dirty() {
            calls += 1;
            assert!(calls < 256, "the limited drain must converge");
            for item in e.flush_binary_limited(4_096) {
                if let FlushItem::Frame(f) = item {
                    if f.mime == Mime::Jpeg {
                        assert!(f.x < 320, "JPEG tiles must live in the photo columns");
                        saw_limited_jpeg = true;
                    } else {
                        assert!(f.x >= 320, "text tiles start at the text columns");
                        let (w, h, rgba) = decode_png_rgba(&f.data);
                        let rect = Rect::new(f.x, f.y, w, h);
                        text_exact &= rgba == fb_region(&e, rect);
                    }
                }
            }
        }
        assert!(
            saw_limited_jpeg,
            "the limited route must JPEG the photo columns"
        );
        assert!(
            text_exact,
            "the limited route's text tiles must be pixel-exact"
        );
    }

    /// The same-row counterexample the full-width-tile colour judgement
    /// cannot protect: a narrow text block on the SAME rows as a photo.
    /// A full-width tile at those rows is 87.5% colourful and would go
    /// JPEG; the column runs must cut the 64-column block out as lossless
    /// PNG instead of tuning a threshold until the fixture passes.
    #[test]
    fn narrow_same_row_text_block_stays_lossless_beside_photo() {
        let mut d = Display::new(512, 128);
        d.set_jpeg_enabled(true);
        paint_noise(&mut d, 0, 0, 448, 128, &mut 0x5ACE_0002);
        paint_text_like(&mut d, 448, 0, 64, 128);
        d.mark_dirty(Rect::new(0, 0, 512, 128));
        assert!(d.prefers_jpeg(Rect::new(0, 0, 512, 128)));
        let items = d.flush_binary();
        let mut saw_photo_jpeg = false;
        let mut cover = vec![0u16; (64 * 128) as usize];
        for item in &items {
            let FlushItem::Frame(f) = item else { continue };
            if f.mime == Mime::Jpeg {
                assert!(f.x < 448, "JPEG must not cover the text block");
                saw_photo_jpeg = true;
                continue;
            }
            let (w, h, rgba) = decode_png_rgba(&f.data);
            let rect = Rect::new(f.x, f.y, w, h);
            assert!(
                f.x >= 448,
                "the text block's PNG frames start at its columns"
            );
            assert_eq!(rgba, fb_region(&d, rect), "text block pixels must be exact");
            for yy in 0..h {
                for xx in 0..w {
                    let px = f.x as u32 + xx;
                    if px >= 448 {
                        cover[((f.y as u32 + yy) * 64 + (px - 448)) as usize] += 1;
                    }
                }
            }
        }
        assert!(saw_photo_jpeg, "the photo region must emit JPEG");
        assert!(
            cover.iter().all(|&c| c == 1),
            "the text block must be covered exactly once by exact PNG"
        );
    }

    /// The capped-drain merged-band case: a text block in the MIDDLE rows
    /// of a band whose columns are flanked by photo columns on the same
    /// rows, with photo rows above and below. A whole-band column scan
    /// would measure the text columns at 33% low / 67% colourful and
    /// expose them; the row-run pass isolates the text rows so the block
    /// stays pixel-exact while the surrounding photo follows the band's
    /// JPEG candidacy.
    #[test]
    fn text_block_between_colourful_rows_survives_the_merged_band() {
        let paint = |d: &mut Display| {
            paint_noise(d, 0, 0, 512, 128, &mut 0xFAFE_0003);
            paint_noise(d, 0, 128, 128, 128, &mut 0xFBAC_0004);
            paint_noise(d, 384, 128, 128, 128, &mut 0xFBAC_0005);
            paint_noise(d, 0, 256, 512, 128, &mut 0xFBAC_0006);
            paint_text_like(d, 128, 128, 256, 128);
            d.mark_dirty(Rect::new(0, 0, 512, 384));
        };
        let mut d = Display::new(512, 384);
        d.set_jpeg_enabled(true);
        paint(&mut d);
        assert!(d.prefers_jpeg(Rect::new(0, 0, 512, 384)));
        // The segmentation pins (text-channel metrics — the same
        // band_segments the binary route uses): the two photo rows and the
        // two photo columns flanking the text block on the text rows follow
        // the band's candidacy (JPEG); the text block itself is the one PNG
        // segment, and the segments partition the whole band.
        let mut m = Display::new(512, 384);
        m.set_jpeg_enabled(true);
        paint(&mut m);
        let (_, metrics) = m.flush_measured();
        assert_eq!(metrics.jpeg_bands, 4, "photo rows + flanking columns");
        assert_eq!(
            metrics.png_bands, 1,
            "the text block is the one PNG segment"
        );
        assert_eq!(
            metrics.encoded_pixels,
            512u64 * 384,
            "the segments partition the band exactly"
        );
        let items = d.flush_binary();
        let mut cover = vec![0u16; (256 * 128) as usize];
        for item in &items {
            let FlushItem::Frame(f) = item else { continue };
            if f.mime == Mime::Jpeg {
                // A JPEG frame on the text block's rows must originate
                // outside its columns (the flanking photo segments); the
                // photo-row frames sit above/below the block.
                if f.y >= 128 && f.y < 256 {
                    assert!(
                        !(f.x >= 128 && f.x < 384),
                        "a JPEG frame must not originate inside the text block"
                    );
                }
                continue;
            }
            let (w, h, rgba) = decode_png_rgba(&f.data);
            let rect = Rect::new(f.x, f.y, w, h);
            assert!(
                rect.intersects(&Rect::new(128, 128, 256, 128)),
                "the only PNG frame is the text block"
            );
            assert_eq!(rgba, fb_region(&d, rect), "text block pixels must be exact");
            for yy in 0..h {
                for xx in 0..w {
                    cover[((f.y as u32 + yy - 128) * 256 + xx) as usize] += 1;
                }
            }
        }
        assert!(
            cover.iter().all(|&c| c == 1),
            "the text block must be covered exactly once by exact PNG"
        );
    }

    /// Budgeted-flush stale-tile guarantee on the mixed band: tiles deferred
    /// by a small budget are invalidated by a later overwrite of the TEXT
    /// region (no deferred tile survives over it, each dropped tile's full
    /// rect is re-dirtied), and the continuous drain delivers the
    /// overwritten sub-region exactly once from current truth — pixel-exact
    /// black, never a stale glyph pixel.
    #[test]
    fn limited_flush_overwrite_of_a_mixed_band_leaves_no_stale_tiles() {
        let mut d = Display::new(512, 256);
        d.set_jpeg_enabled(true);
        paint_noise(&mut d, 0, 0, 320, 256, &mut 0xFD00_0005);
        paint_text_like(&mut d, 320, 0, 192, 256);
        d.mark_dirty(Rect::new(0, 0, 512, 256));
        // A small budget: the first call emits a prefix and defers the rest.
        let first = d.flush_binary_limited(4_096);
        assert!(!first.is_empty(), "the first batch must emit something");
        assert!(
            !d.deferred.is_empty(),
            "tiles must be pending for the overwrite to invalidate"
        );
        let deferred_before: Vec<Rect> = d.deferred.iter().map(|t| t.rect).collect();
        // Overwrite a sub-block of the TEXT region (monochrome, still flat).
        let sub = Rect::new(352, 64, 64, 64);
        d.fill_rect(sub, [0, 0, 0, 255]);
        // (a) No deferred tile may still overlap the overwritten sub-region.
        assert!(
            d.deferred.iter().all(|t| !t.rect.intersects(&sub)),
            "a stale deferred tile survived the overwrite"
        );
        let dropped: Vec<Rect> = deferred_before
            .iter()
            .filter(|r| r.intersects(&sub))
            .copied()
            .collect();
        assert!(
            !dropped.is_empty(),
            "the overwrite must invalidate at least one deferred tile"
        );
        // (b) Each dropped tile's ENTIRE rect is re-dirtied (not just the
        // overlap), so the client never misses the tile's remaining pixels.
        for r in &dropped {
            assert!(
                d.rect_dirty(r),
                "the dropped tile's full rect must be re-dirty"
            );
        }
        // Drain with continuous budgeted flushes; collect every frame.
        let mut frames: Vec<BinaryFrame> = vec![];
        let mut calls = 0;
        while d.is_dirty() {
            calls += 1;
            assert!(calls < 256, "the drain must converge, not spin");
            for item in d.flush_binary_limited(4_096) {
                if let FlushItem::Frame(f) = item {
                    frames.push(f);
                }
            }
        }
        assert!(!d.is_dirty(), "everything emitted: the display is clean");
        // Every post-overwrite frame intersecting the sub-region must be PNG
        // (the text region stays lossless) and pixel-exact, and the
        // sub-region must be covered exactly once — no stale tile re-emitted
        // over it, no gap.
        let mut cover = vec![0u16; (64 * 64) as usize];
        for f in &frames {
            if f.mime != Mime::Png {
                assert!(f.x < 320, "JPEG frames must live in the photo columns");
                continue;
            }
            let (w, h, rgba) = decode_png_rgba(&f.data);
            let rect = Rect::new(f.x, f.y, w, h);
            if rect.intersects(&sub) {
                assert_eq!(rgba, fb_region(&d, rect), "PNG frame must be pixel-exact");
                for yy in 0..h {
                    for xx in 0..w {
                        let px = f.x as u32 + xx;
                        let py = f.y as u32 + yy;
                        if (352..416).contains(&px) && (64..128).contains(&py) {
                            cover[((py - 64) * 64 + (px - 352)) as usize] += 1;
                        }
                    }
                }
            }
        }
        assert!(
            cover.iter().all(|&c| c == 1),
            "the overwritten sub-region must be delivered exactly once from current truth"
        );
    }
}
