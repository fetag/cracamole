use crate::Rect;
use base64::Engine;
use guac_protocol::{BinaryFrame, Instruction, Mime};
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
/// are not counted; raw codec bytes exclude base64 and protocol framing.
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
        // moot (and would reference stale geometry): drop it.
        self.copies.clear();
        self.size_dirty = true;
        self.mark_dirty(Rect::new(0, 0, w, h));
    }

    pub fn mark_dirty(&mut self, r: Rect) {
        let r = r.clip_to(self.w, self.h);
        if r.is_empty() {
            return;
        }
        let (x0, x1) = (r.x as u32, r.x as u32 + r.w);
        for y in r.y as u32..r.y as u32 + r.h {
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
        // source and destination are untouched since the last flush and no
        // other recorded copy overlaps them.
        let replayable = !self.rect_dirty(&eff_src)
            && !self.rect_dirty(&eff_dst)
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

    /// Collect the recorded copies and the dirty bands to encode.
    ///
    /// Safety is decided at [`Display::copy_rect`] call time, not here: a
    /// recorded copy already has a source the client provably still holds
    /// (untouched since the last flush) and a destination no other recorded
    /// copy shares, and a flush emits every `copy` before any `img` band.
    /// So the flush replays the copies as-is; a copy that failed the gate
    /// was never recorded and its destination re-encodes as a band.
    fn take_copies(&mut self) -> (Vec<CopyOp>, Vec<Rect>) {
        (std::mem::take(&mut self.copies), self.dirty_bands())
    }

    pub fn is_dirty(&self) -> bool {
        self.size_dirty || !self.copies.is_empty() || self.spans.iter().any(|row| !row.is_empty())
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
        let (kept, bands) = self.take_copies();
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
            // Adaptive encoding: large colourful bands (photos/video) go lossy
            // JPEG for a big bitrate/CPU win; small or low-saturation bands
            // (text, line art) stay lossless PNG so glyphs remain sharp.
            let jpeg = self.prefers_jpeg(band);
            let start = MEASURE.then(Instant::now);
            let (mimetype, data) = if jpeg {
                (MIME_JPEG, self.encode_jpeg(band))
            } else {
                (MIME_PNG, self.encode_png(band))
            };
            if let Some(start) = start {
                metrics.codec_elapsed += start.elapsed();
                metrics.encoded_pixels += u64::from(band.w) * u64::from(band.h);
                metrics.encoded_bytes += data.len();
                metrics.png_bands += usize::from(!jpeg);
                metrics.jpeg_bands += usize::from(jpeg);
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
                    band.x.to_string(),
                    band.y.to_string(),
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
        self.spans.fill(DirtyRow::default());
        (out, metrics)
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
        for band in bands {
            let (mime, data) = if self.prefers_jpeg(band) {
                (Mime::Jpeg, self.encode_jpeg(band))
            } else {
                (Mime::Png, self.encode_png(band))
            };
            let stream = self.next_stream;
            self.next_stream = (self.next_stream + 1) % 0x7FFF_FFFF;
            out.push(FlushItem::Frame(BinaryFrame {
                stream,
                x: band.x,
                y: band.y,
                mime,
                data,
            }));
        }
        self.spans.fill(DirtyRow::default());
        out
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
}
