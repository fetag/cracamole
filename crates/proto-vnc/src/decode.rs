//! Server-to-client RFB messages and the rectangle encodings Raw, CopyRect, Hextile, Tight and
//! ZRLE, plus the DesktopSize / ExtendedDesktopSize pseudo-encodings.
//!
//! Everything read here comes from an untrusted peer: sizes are checked before allocation and
//! rectangles must lie inside the framebuffer.

use crate::format::PixelFormat;
use crate::screen::Screen;
use flate2::{Decompress, FlushDecompress, Status as ZStatus};
use guac_display::Rect;
use guac_session::{SessionError, Status};
use tokio::io::{AsyncRead, AsyncReadExt};

pub const ENC_RAW: i32 = 0;
pub const ENC_COPY_RECT: i32 = 1;
pub const ENC_HEXTILE: i32 = 5;
pub const ENC_TIGHT: i32 = 7;
/// JPEG quality level pseudo-encoding (Tight spec §1.7.7.1): -23 is the highest
/// quality (level 9), -32 the lowest (level 0); a compliant server only sends
/// Tight-JPEG rectangles when the client advertises a quality level. -26 is
/// level 6, a quality-leaning default for photo-heavy desktops.
pub const ENC_TIGHT_JPEG_QLVL: i32 = -26;
pub const ENC_ZRLE: i32 = 16;
pub const ENC_DESKTOP_SIZE: i32 = -223;
pub const ENC_EXTENDED_DESKTOP_SIZE: i32 = -308;

/// Encodings requested from the server, most preferred first.
pub const REQUESTED_ENCODINGS: &[i32] = &[
    ENC_TIGHT,
    ENC_TIGHT_JPEG_QLVL,
    ENC_ZRLE,
    ENC_HEXTILE,
    ENC_COPY_RECT,
    ENC_RAW,
    ENC_EXTENDED_DESKTOP_SIZE,
    ENC_DESKTOP_SIZE,
];

/// Clipboard text longer than this is skipped instead of buffered.
pub const MAX_CUT_TEXT: usize = 1 << 20;
/// Largest compressed ZRLE payload accepted for one rectangle.
const MAX_ZRLE_COMPRESSED: usize = 64 << 20;
/// Worst case decoded size of one 64x64 ZRLE tile (plain RLE with 1-pixel runs, 4 bytes each).
const ZRLE_TILE_WORST: usize = 64 * 64 * 4 + 16;
/// Tight basic data smaller than this is sent raw, without a length prefix.
const TIGHT_MIN_TO_COMPRESS: usize = 12;
const MAX_NAME: usize = 4096;

#[derive(Debug, PartialEq, Eq)]
pub enum Message {
    /// A framebuffer update was applied; `resized` when the desktop size changed.
    Update {
        resized: bool,
    },
    Bell,
    CutText(Option<Vec<u8>>),
    ColourMap,
}

/// The type byte plus fixed header of one server message, as returned by
/// [`Decoder::read_message_head`]. An `Update` carries only the rectangle
/// count: the session reads the header without the framebuffer lock (so a
/// static desktop parks lock-free and the transport-scale branch can resample
/// locally), then applies the rectangles one at a time under the lock with the
/// original validate-first, row-by-row / tile-by-tile decoder.
#[derive(Debug)]
pub(crate) enum Head {
    /// A framebuffer update with `count` rectangles to follow.
    Update { count: u16 },
    /// A colour-map change (the palette data was discarded).
    ColourMap,
    /// A bell.
    Bell,
    /// Clipboard text: `Some` within [`MAX_CUT_TEXT`], else `None` (skipped).
    CutText(Option<Vec<u8>>),
}

fn lost(e: std::io::Error) -> SessionError {
    SessionError::plugin(
        Status::UpstreamUnavailable,
        format!("VNC connection lost: {e}"),
    )
}

pub fn bad(message: impl Into<String>) -> SessionError {
    SessionError::plugin(
        Status::UpstreamError,
        format!("VNC protocol error: {}", message.into()),
    )
}

async fn skip<R: AsyncRead + Unpin>(rd: &mut R, mut n: usize) -> Result<(), SessionError> {
    let mut buf = [0u8; 4096];
    while n > 0 {
        let k = n.min(buf.len());
        rd.read_exact(&mut buf[..k]).await.map_err(lost)?;
        n -= k;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
struct Region {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

impl Region {
    fn rect(&self) -> Rect {
        Rect::new(self.x as i32, self.y as i32, self.w, self.h)
    }
}

pub struct Decoder {
    format: PixelFormat,
    zrle: Decompress,
    /// The four zlib streams of the Tight encoding, shared across rectangles
    /// and reset per the compression-control byte (NOTE1).
    tight: [Decompress; 4],
}

impl Decoder {
    pub fn new(format: PixelFormat) -> Self {
        Self {
            format,
            zrle: Decompress::new(true),
            tight: std::array::from_fn(|_| Decompress::new(true)),
        }
    }

    /// Read and apply one server message (the fused form). Used by the
    /// robustness tests; the session splits the header read (`read_message_head`)
    /// from the rectangle apply so it can wait for the next message lock-free
    /// and resample locally on a static desktop.
    pub async fn read_message<R: AsyncRead + Unpin>(
        &mut self,
        rd: &mut R,
        screen: &mut Screen,
    ) -> Result<Message, SessionError> {
        match self.read_message_head(rd).await? {
            Head::Update { count } => {
                let mut resized = false;
                for _ in 0..count {
                    resized |= self.read_rect(rd, screen).await?;
                }
                Ok(Message::Update { resized })
            }
            Head::ColourMap => Ok(Message::ColourMap),
            Head::Bell => Ok(Message::Bell),
            Head::CutText(text) => Ok(Message::CutText(text)),
        }
    }

    /// Read one server message's type byte and fixed header **without the
    /// framebuffer lock and without touching the screen**. An `Update` returns
    /// the rectangle count; the session then applies the rectangles one at a
    /// time under the lock with the original validate-first decoder, so the
    /// peak temporary memory stays at one rectangle's incremental workspace (a
    /// Raw row, a Hextile tile) and never a whole update. The other message
    /// types carry their small payloads here. Every size is bounds-checked
    /// before any allocation.
    pub(crate) async fn read_message_head<R: AsyncRead + Unpin>(
        &mut self,
        rd: &mut R,
    ) -> Result<Head, SessionError> {
        let kind = rd.read_u8().await.map_err(lost)?;
        match kind {
            0 => {
                let mut head = [0u8; 3];
                rd.read_exact(&mut head).await.map_err(lost)?;
                let count = u16::from_be_bytes([head[1], head[2]]);
                Ok(Head::Update { count })
            }
            1 => {
                let mut head = [0u8; 5];
                rd.read_exact(&mut head).await.map_err(lost)?;
                let n = usize::from(u16::from_be_bytes([head[3], head[4]]));
                skip(rd, n * 6).await?;
                Ok(Head::ColourMap)
            }
            2 => Ok(Head::Bell),
            3 => {
                let mut head = [0u8; 7];
                rd.read_exact(&mut head).await.map_err(lost)?;
                let len = u32::from_be_bytes([head[3], head[4], head[5], head[6]]) as usize;
                if len > MAX_CUT_TEXT {
                    skip(rd, len).await?;
                    return Ok(Head::CutText(None));
                }
                let mut data = vec![0u8; len];
                rd.read_exact(&mut data).await.map_err(lost)?;
                Ok(Head::CutText(Some(data)))
            }
            other => Err(bad(format!("unsupported server message type {other}"))),
        }
    }

    /// Read and apply one rectangle with the original validate-first policy:
    /// the region is bounds-checked against the live framebuffer **before** any
    /// payload is read, then Raw streams row-by-row, Hextile tile-by-tile, and
    /// Tight / ZRLE / CopyRect apply incrementally — so no whole-rectangle
    /// buffer is ever allocated. Returns `true` when the rectangle changed the
    /// desktop size. The session calls this under the framebuffer lock, one
    /// rectangle at a time, for the duration of an update.
    pub(crate) async fn read_rect<R: AsyncRead + Unpin>(
        &mut self,
        rd: &mut R,
        screen: &mut Screen,
    ) -> Result<bool, SessionError> {
        let mut head = [0u8; 12];
        rd.read_exact(&mut head).await.map_err(lost)?;
        let x = u32::from(u16::from_be_bytes([head[0], head[1]]));
        let y = u32::from(u16::from_be_bytes([head[2], head[3]]));
        let w = u32::from(u16::from_be_bytes([head[4], head[5]]));
        let h = u32::from(u16::from_be_bytes([head[6], head[7]]));
        let encoding = i32::from_be_bytes([head[8], head[9], head[10], head[11]]);

        match encoding {
            ENC_DESKTOP_SIZE => {
                screen.resize(w, h)?;
                return Ok(true);
            }
            ENC_EXTENDED_DESKTOP_SIZE => {
                let mut info = [0u8; 4];
                rd.read_exact(&mut info).await.map_err(lost)?;
                skip(rd, usize::from(info[0]) * 16).await?;
                // `y` is the status code: non-zero means a request was refused, not a new size.
                if y != 0 {
                    return Ok(false);
                }
                if (w, h) != screen.size() {
                    screen.resize(w, h)?;
                    return Ok(true);
                }
                return Ok(false);
            }
            _ => {}
        }

        let (sw, sh) = screen.size();
        if x.checked_add(w).is_none_or(|r| r > sw) || y.checked_add(h).is_none_or(|b| b > sh) {
            return Err(bad(format!(
                "rectangle {w}x{h}+{x}+{y} lies outside the {sw}x{sh} framebuffer"
            )));
        }
        let region = Region { x, y, w, h };
        match encoding {
            ENC_RAW => self.raw(rd, screen, region).await?,
            ENC_COPY_RECT => copy_rect(rd, screen, region).await?,
            ENC_HEXTILE => self.hextile(rd, screen, region).await?,
            ENC_TIGHT => self.tight(rd, screen, region).await?,
            ENC_ZRLE => self.zrle(rd, screen, region).await?,
            other => return Err(bad(format!("unsupported encoding {other}"))),
        }
        Ok(false)
    }

    async fn raw<R: AsyncRead + Unpin>(
        &mut self,
        rd: &mut R,
        screen: &mut Screen,
        r: Region,
    ) -> Result<(), SessionError> {
        let bpp = self.format.bytes();
        let mut row = vec![0u8; r.w as usize * bpp];
        // Reusable RGBA scratch: pixels are still converted one at a time (the
        // wire format is per-pixel), but the framebuffer receives one memcpy
        // per row instead of one write per pixel.
        let mut rgba_row = vec![0u8; r.w as usize * 4];
        for dy in 0..r.h {
            rd.read_exact(&mut row).await.map_err(lost)?;
            for (dx, px) in row.chunks_exact(bpp).enumerate() {
                let rgba = self.format.to_rgba(self.format.read(px, bpp));
                let o = dx * 4;
                rgba_row[o..o + 4].copy_from_slice(&rgba);
            }
            screen.display.put_row_raw(r.x, r.y + dy, &rgba_row);
        }
        screen.display.mark_dirty(r.rect());
        Ok(())
    }

    async fn hextile<R: AsyncRead + Unpin>(
        &mut self,
        rd: &mut R,
        screen: &mut Screen,
        r: Region,
    ) -> Result<(), SessionError> {
        let fmt = self.format;
        let bpp = fmt.bytes();
        let mut background = [0, 0, 0, 255];
        let mut foreground = [255, 255, 255, 255];
        let mut buf = Vec::new();
        for ty in (0..r.h).step_by(16) {
            for tx in (0..r.w).step_by(16) {
                let (tw, th) = ((r.w - tx).min(16), (r.h - ty).min(16));
                let (px, py) = (r.x + tx, r.y + ty);
                let sub = rd.read_u8().await.map_err(lost)?;
                if sub & 1 != 0 {
                    buf.resize((tw * th) as usize * bpp, 0);
                    rd.read_exact(&mut buf).await.map_err(lost)?;
                    for (i, p) in buf.chunks_exact(bpp).enumerate() {
                        let (dx, dy) = (i as u32 % tw, i as u32 / tw);
                        screen.display.put_pixel_raw(
                            px + dx,
                            py + dy,
                            fmt.to_rgba(fmt.read(p, bpp)),
                        );
                    }
                    screen
                        .display
                        .mark_dirty(Rect::new(px as i32, py as i32, tw, th));
                    continue;
                }
                let mut pixel = [0u8; 4];
                if sub & 2 != 0 {
                    rd.read_exact(&mut pixel[..bpp]).await.map_err(lost)?;
                    background = fmt.to_rgba(fmt.read(&pixel, bpp));
                }
                if sub & 4 != 0 {
                    rd.read_exact(&mut pixel[..bpp]).await.map_err(lost)?;
                    foreground = fmt.to_rgba(fmt.read(&pixel, bpp));
                }
                screen
                    .display
                    .fill_rect(Rect::new(px as i32, py as i32, tw, th), background);
                if sub & 8 == 0 {
                    continue;
                }
                let coloured = sub & 16 != 0;
                let count = rd.read_u8().await.map_err(lost)?;
                for _ in 0..count {
                    let colour = if coloured {
                        rd.read_exact(&mut pixel[..bpp]).await.map_err(lost)?;
                        fmt.to_rgba(fmt.read(&pixel, bpp))
                    } else {
                        foreground
                    };
                    let xy = rd.read_u8().await.map_err(lost)?;
                    let wh = rd.read_u8().await.map_err(lost)?;
                    let (sx, sy) = (u32::from(xy >> 4), u32::from(xy & 15));
                    let (sw, sh) = (u32::from(wh >> 4) + 1, u32::from(wh & 15) + 1);
                    if sx + sw > tw || sy + sh > th {
                        return Err(bad("Hextile subrectangle outside its tile"));
                    }
                    screen.display.fill_rect(
                        Rect::new((px + sx) as i32, (py + sy) as i32, sw, sh),
                        colour,
                    );
                }
            }
        }
        Ok(())
    }

    async fn zrle<R: AsyncRead + Unpin>(
        &mut self,
        rd: &mut R,
        screen: &mut Screen,
        r: Region,
    ) -> Result<(), SessionError> {
        let len = rd.read_u32().await.map_err(lost)? as usize;
        if len > MAX_ZRLE_COMPRESSED {
            return Err(bad("ZRLE payload too large"));
        }
        let mut compressed = Vec::new();
        (&mut *rd)
            .take(len as u64)
            .read_to_end(&mut compressed)
            .await
            .map_err(lost)?;
        if compressed.len() != len {
            return Err(lost(std::io::ErrorKind::UnexpectedEof.into()));
        }
        if r.w == 0 || r.h == 0 {
            return Ok(());
        }
        let tiles = (r.w.div_ceil(64) as usize) * (r.h.div_ceil(64) as usize);
        let cap = tiles.saturating_mul(ZRLE_TILE_WORST);
        let mut data = Vec::new();
        inflate(&mut self.zrle, &compressed, &mut data, cap)?;
        decode_zrle(&data, &self.format, screen, r)
    }

    /// Tight encoding: a compression-control byte, then Fill, JPEG or Basic data.
    /// Spec: Tight Protocol Specification §1.7.6.7.
    async fn tight<R: AsyncRead + Unpin>(
        &mut self,
        rd: &mut R,
        screen: &mut Screen,
        r: Region,
    ) -> Result<(), SessionError> {
        let ctrl = rd.read_u8().await.map_err(lost)?;
        // NOTE1: reset the indicated zlib streams even for Fill and JPEG rectangles.
        for (i, z) in self.tight.iter_mut().enumerate() {
            if ctrl & (1 << i) != 0 {
                z.reset(true);
            }
        }
        match ctrl >> 4 {
            0x8 => self.tight_fill(rd, screen, r).await,
            0x9 => self.tight_jpeg(rd, screen, r).await,
            top if top <= 0x7 => self.tight_basic(rd, screen, r, ctrl).await,
            _ => Err(bad(format!(
                "invalid Tight compression-control byte {ctrl:#04x}"
            ))),
        }
    }

    /// Tight pixel size: three bytes (R, G, B) for 32 bpp true colour with
    /// 8-bit components, otherwise the same as a normal pixel (§1.7.6.7 TPIXEL).
    fn tpixel_bytes(&self) -> usize {
        if self.format.bits_per_pixel == 32
            && self.format.depth == 24
            && self.format.max == [255, 255, 255]
        {
            3
        } else {
            self.format.bytes()
        }
    }

    /// Convert one TPIXEL to opaque RGBA. The three-byte form has a fixed R, G, B
    /// wire order and must not pass through `PixelFormat::read` (little endian).
    fn tpixel_to_rgba(&self, px: &[u8]) -> [u8; 4] {
        match px.len() {
            3 => [px[0], px[1], px[2], 255],
            n => self.format.to_rgba(self.format.read(px, n)),
        }
    }

    /// FillCompression: one TPIXEL applies to the whole rectangle. Even an empty
    /// rectangle carries the pixel, which is read to keep the stream in sync.
    async fn tight_fill<R: AsyncRead + Unpin>(
        &mut self,
        rd: &mut R,
        screen: &mut Screen,
        r: Region,
    ) -> Result<(), SessionError> {
        let mut px = vec![0u8; self.tpixel_bytes()];
        rd.read_exact(&mut px).await.map_err(lost)?;
        screen.display.fill_rect(r.rect(), self.tpixel_to_rgba(&px));
        Ok(())
    }

    /// BasicCompression: an optional filter id, a raw palette for PaletteFilter,
    /// then the filtered data (raw when smaller than 12 bytes, else a compact
    /// length plus a zlib stream that must inflate to exactly the filtered size).
    async fn tight_basic<R: AsyncRead + Unpin>(
        &mut self,
        rd: &mut R,
        screen: &mut Screen,
        r: Region,
        ctrl: u8,
    ) -> Result<(), SessionError> {
        let fmt = self.format;
        let tp = self.tpixel_bytes();
        let (w, h) = (r.w as usize, r.h as usize);
        // The filter-id byte is only present when bit 6 (read-filter-id) is set;
        // otherwise the CopyFilter is assumed.
        let filter = if ctrl & 0x40 != 0 {
            rd.read_u8().await.map_err(lost)?
        } else {
            0
        };
        let mut palette: Vec<[u8; 4]> = Vec::new();
        let expected = match filter {
            0 => w * h * tp,
            1 => {
                let n1 = rd.read_u8().await.map_err(lost)?;
                if n1 == 0 {
                    return Err(bad("Tight palette needs 2 to 256 colours"));
                }
                let n = usize::from(n1) + 1;
                // The palette is sent raw, before the (possibly compressed) indices.
                let mut raw = vec![0u8; n * tp];
                rd.read_exact(&mut raw).await.map_err(lost)?;
                palette = raw
                    .chunks_exact(tp)
                    .map(|p| self.tpixel_to_rgba(p))
                    .collect();
                if n == 2 {
                    // One bit per pixel, each row padded to a byte boundary.
                    h * w.div_ceil(8)
                } else {
                    w * h
                }
            }
            2 => {
                if fmt.bytes() == 1 {
                    return Err(bad("Tight GradientFilter needs 16 or 32 bits per pixel"));
                }
                w * h * tp
            }
            other => return Err(bad(format!("Tight filter id {other} is not valid"))),
        };
        let stream = usize::from((ctrl >> 4) & 3);
        let data = self.tight_payload(rd, expected, stream).await?;
        match filter {
            0 => self.tight_put_copy(screen, r, &data, tp),
            1 => self.tight_put_palette(screen, r, &data, &palette, w, h),
            _ => self.tight_put_gradient(screen, r, &data, tp),
        }?;
        screen.display.mark_dirty(r.rect());
        Ok(())
    }

    /// The filtered pixel data of a basic rectangle, exactly `expected` bytes.
    async fn tight_payload<R: AsyncRead + Unpin>(
        &mut self,
        rd: &mut R,
        expected: usize,
        stream: usize,
    ) -> Result<Vec<u8>, SessionError> {
        if expected < TIGHT_MIN_TO_COMPRESS {
            let mut data = vec![0u8; expected];
            rd.read_exact(&mut data).await.map_err(lost)?;
            return Ok(data);
        }
        let len = read_compact_length(rd).await?;
        // The compact length itself caps the payload at 2^22-1 bytes and `take`
        // bounds the read, so a lying length cannot force a huge allocation.
        let mut compressed = Vec::new();
        (&mut *rd)
            .take(len as u64)
            .read_to_end(&mut compressed)
            .await
            .map_err(lost)?;
        if compressed.len() != len {
            return Err(lost(std::io::ErrorKind::UnexpectedEof.into()));
        }
        // Pin the capacity to `expected`: `decompress_vec` never grows the
        // vector, so the capacity doubles as the decompression-bomb ceiling.
        let mut data = Vec::with_capacity(expected);
        inflate_exact(&mut self.tight[stream], &compressed, &mut data, expected)?;
        Ok(data)
    }

    /// CopyFilter: TPIXELs in raster order.
    fn tight_put_copy(
        &self,
        screen: &mut Screen,
        r: Region,
        data: &[u8],
        tp: usize,
    ) -> Result<(), SessionError> {
        let (w, h) = (r.w as usize, r.h as usize);
        let stride = w * tp;
        let mut rgba_row = vec![0u8; w * 4];
        for dy in 0..h {
            let row = &data[dy * stride..(dy + 1) * stride];
            for (dx, px) in row.chunks_exact(tp).enumerate() {
                let rgba = self.tpixel_to_rgba(px);
                let o = dx * 4;
                rgba_row[o..o + 4].copy_from_slice(&rgba);
            }
            screen.display.put_row_raw(r.x, r.y + dy as u32, &rgba_row);
        }
        Ok(())
    }

    /// PaletteFilter: indices into the raw palette, one bit or eight bits each.
    fn tight_put_palette(
        &self,
        screen: &mut Screen,
        r: Region,
        data: &[u8],
        palette: &[[u8; 4]],
        w: usize,
        h: usize,
    ) -> Result<(), SessionError> {
        let one_bit = palette.len() == 2;
        let row_bytes = if one_bit { w.div_ceil(8) } else { w };
        let mut rgba_row = vec![0u8; w * 4];
        for dy in 0..h {
            let row = &data[dy * row_bytes..(dy + 1) * row_bytes];
            for dx in 0..w {
                let index = if one_bit {
                    // Most significant bit is the leftmost pixel.
                    usize::from((row[dx / 8] >> (7 - dx % 8)) & 1)
                } else {
                    usize::from(row[dx])
                };
                let rgba = *palette
                    .get(index)
                    .ok_or_else(|| bad("Tight palette index out of range"))?;
                let o = dx * 4;
                rgba_row[o..o + 4].copy_from_slice(&rgba);
            }
            screen.display.put_row_raw(r.x, r.y + dy as u32, &rgba_row);
        }
        Ok(())
    }

    /// GradientFilter: each component was stored as `V - clamp(V_left + V_up -
    /// V_upleft, 0, MAX)`; reconstruct in raster order with per-component
    /// modular arithmetic (the difference is stored modulo MAX+1).
    fn tight_put_gradient(
        &self,
        screen: &mut Screen,
        r: Region,
        data: &[u8],
        tp: usize,
    ) -> Result<(), SessionError> {
        let fmt = self.format;
        let (w, h) = (r.w as usize, r.h as usize);
        let stride = w * tp;
        let mut prev = vec![0u8; stride];
        let mut cur = vec![0u8; stride];
        let mut rgba_row = vec![0u8; w * 4];
        if tp == 3 {
            // 32 bpp true colour: the TPIXEL bytes are R, G, B, each 8 bits.
            for dy in 0..h {
                let d = &data[dy * stride..(dy + 1) * stride];
                for dx in 0..w {
                    let o = dx * 3;
                    for i in 0..3 {
                        let left = if dx > 0 { u32::from(cur[o - 3 + i]) } else { 0 };
                        let up = if dy > 0 { u32::from(prev[o + i]) } else { 0 };
                        let upleft = if dx > 0 && dy > 0 {
                            u32::from(prev[o - 3 + i])
                        } else {
                            0
                        };
                        let p = left.saturating_add(up).saturating_sub(upleft).min(255);
                        let v = (u32::from(d[o + i]) + p) % 256;
                        cur[o + i] = v as u8;
                    }
                    let o4 = dx * 4;
                    rgba_row[o4..o4 + 4].copy_from_slice(&[cur[o], cur[o + 1], cur[o + 2], 255]);
                }
                std::mem::swap(&mut prev, &mut cur);
                screen.display.put_row_raw(r.x, r.y + dy as u32, &rgba_row);
            }
        } else {
            // Packed pixel: per-component reconstruction via the pixel format.
            for dy in 0..h {
                let d = &data[dy * stride..(dy + 1) * stride];
                for dx in 0..w {
                    let o = dx * tp;
                    let dv = fmt.read(&d[o..o + tp], tp);
                    let lv = if dx > 0 {
                        fmt.read(&cur[o - tp..o], tp)
                    } else {
                        0
                    };
                    let uv = if dy > 0 {
                        fmt.read(&prev[o..o + tp], tp)
                    } else {
                        0
                    };
                    let ulv = if dx > 0 && dy > 0 {
                        fmt.read(&prev[o - tp..o], tp)
                    } else {
                        0
                    };
                    let mut value = 0u32;
                    for i in 0..3 {
                        let max = u32::from(fmt.max[i]);
                        let shift = u32::from(fmt.shift[i]);
                        let comp = |v: u32| (v >> shift) & max;
                        let p = comp(lv)
                            .saturating_add(comp(uv))
                            .saturating_sub(comp(ulv))
                            .min(max);
                        let v = (comp(dv) + p) % (max + 1);
                        value |= v << shift;
                    }
                    cur[o..o + tp].copy_from_slice(&value.to_le_bytes()[..tp]);
                    let rgba = fmt.to_rgba(value);
                    let o4 = dx * 4;
                    rgba_row[o4..o4 + 4].copy_from_slice(&rgba);
                }
                std::mem::swap(&mut prev, &mut cur);
                screen.display.put_row_raw(r.x, r.y + dy as u32, &rgba_row);
            }
        }
        Ok(())
    }

    /// JpegCompression: a compact length, then a complete JFIF stream whose
    /// dimensions must equal the rectangle (checked before any pixel memory).
    async fn tight_jpeg<R: AsyncRead + Unpin>(
        &mut self,
        rd: &mut R,
        screen: &mut Screen,
        r: Region,
    ) -> Result<(), SessionError> {
        let len = read_compact_length(rd).await?;
        let mut data = Vec::new();
        (&mut *rd)
            .take(len as u64)
            .read_to_end(&mut data)
            .await
            .map_err(lost)?;
        if data.len() != len {
            return Err(lost(std::io::ErrorKind::UnexpectedEof.into()));
        }
        if r.w == 0 || r.h == 0 {
            return Ok(());
        }
        let mut decoder = jpeg_decoder::Decoder::new(std::io::Cursor::new(&data));
        decoder
            .read_info()
            .map_err(|_| bad("invalid Tight JPEG stream"))?;
        let info = decoder
            .info()
            .ok_or_else(|| bad("invalid Tight JPEG header"))?;
        if info.width as u32 != r.w || info.height as u32 != r.h {
            return Err(bad(format!(
                "Tight JPEG is {}x{} but the rectangle is {}x{}",
                info.width, info.height, r.w, r.h
            )));
        }
        // jpeg-decoder's default output is RGB24; JPEG carries no alpha channel.
        let rgb = decoder
            .decode()
            .map_err(|_| bad("invalid Tight JPEG frame"))?;
        if rgb.len() != r.w as usize * r.h as usize * 3 {
            return Err(bad("Tight JPEG buffer size"));
        }
        let stride = r.w as usize * 3;
        let mut rgba_row = vec![0u8; r.w as usize * 4];
        for dy in 0..r.h as usize {
            let row = &rgb[dy * stride..(dy + 1) * stride];
            for (dx, px) in row.as_chunks::<3>().0.iter().enumerate() {
                let o = dx * 4;
                rgba_row[o..o + 4].copy_from_slice(&[px[0], px[1], px[2], 255]);
            }
            screen.display.put_row_raw(r.x, r.y + dy as u32, &rgba_row);
        }
        screen.display.mark_dirty(r.rect());
        Ok(())
    }
}

async fn copy_rect<R: AsyncRead + Unpin>(
    rd: &mut R,
    screen: &mut Screen,
    r: Region,
) -> Result<(), SessionError> {
    let mut b = [0u8; 4];
    rd.read_exact(&mut b).await.map_err(lost)?;
    let sx = u32::from(u16::from_be_bytes([b[0], b[1]]));
    let sy = u32::from(u16::from_be_bytes([b[2], b[3]]));
    let (sw, sh) = screen.size();
    if sx + r.w > sw || sy + r.h > sh {
        return Err(bad("CopyRect source outside the framebuffer"));
    }
    screen.display.copy_rect(
        Rect::new(sx as i32, sy as i32, r.w, r.h),
        r.x as i32,
        r.y as i32,
    );
    Ok(())
}

/// Inflate `input` through the connection-wide zlib stream, refusing to produce more than `cap` bytes.
fn inflate(
    z: &mut Decompress,
    input: &[u8],
    out: &mut Vec<u8>,
    cap: usize,
) -> Result<(), SessionError> {
    let start = z.total_in();
    loop {
        let used = (z.total_in() - start) as usize;
        if used >= input.len() && out.len() < out.capacity() {
            return Ok(());
        }
        if out.len() == out.capacity() {
            if out.len() >= cap {
                return Err(bad(
                    "ZRLE data expands beyond the rectangle's possible size",
                ));
            }
            out.reserve_exact((cap - out.len()).min(256 * 1024));
        }
        let before = (z.total_in(), out.len());
        let status = z
            .decompress_vec(&input[used..], out, FlushDecompress::Sync)
            .map_err(|e| bad(format!("invalid ZRLE stream: {e}")))?;
        if matches!(status, ZStatus::StreamEnd) {
            return Err(bad("ZRLE stream ended unexpectedly"));
        }
        if (z.total_in(), out.len()) == before && out.len() < out.capacity() {
            return Ok(());
        }
    }
}

/// Compact length per Tight spec §1.7.6.7: one to three bytes, the high bit of
/// every byte but the last signalling continuation. The encoding itself caps
/// the value at 2^22-1, so no separate ceiling is needed.
async fn read_compact_length<R: AsyncRead + Unpin>(rd: &mut R) -> Result<usize, SessionError> {
    let b0 = rd.read_u8().await.map_err(lost)?;
    if b0 & 0x80 == 0 {
        return Ok(usize::from(b0));
    }
    let b1 = rd.read_u8().await.map_err(lost)?;
    if b1 & 0x80 == 0 {
        return Ok(usize::from(b0 & 0x7f) | (usize::from(b1) << 7));
    }
    let b2 = rd.read_u8().await.map_err(lost)?;
    Ok(usize::from(b0 & 0x7f) | (usize::from(b1 & 0x7f) << 7) | (usize::from(b2) << 14))
}

/// Inflate a Tight zlib stream into exactly `expected` bytes. `out` must have
/// spare capacity for `expected` bytes: `decompress_vec` never grows the
/// vector, so that capacity doubles as the decompression-bomb ceiling.
fn inflate_exact(
    z: &mut Decompress,
    input: &[u8],
    out: &mut Vec<u8>,
    expected: usize,
) -> Result<(), SessionError> {
    let start_in = z.total_in();
    loop {
        let used = (z.total_in() - start_in) as usize;
        if used >= input.len() || out.len() >= expected {
            break;
        }
        let before = (z.total_in(), z.total_out());
        let status = z
            .decompress_vec(&input[used..], out, FlushDecompress::Sync)
            .map_err(|e| bad(format!("invalid Tight zlib stream: {e}")))?;
        if matches!(status, ZStatus::StreamEnd) {
            break;
        }
        if (z.total_in(), z.total_out()) == before {
            // No progress: the final length check reports the exact failure.
            break;
        }
    }
    if out.len() != expected {
        return Err(bad(format!(
            "Tight zlib stream produced {} bytes, expected {expected}",
            out.len()
        )));
    }
    Ok(())
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], SessionError> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|e| *e <= self.data.len())
            .ok_or_else(|| bad("truncated ZRLE data"))?;
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    fn byte(&mut self) -> Result<u8, SessionError> {
        Ok(self.take(1)?[0])
    }
}

fn decode_zrle(
    data: &[u8],
    fmt: &PixelFormat,
    screen: &mut Screen,
    r: Region,
) -> Result<(), SessionError> {
    let cp = fmt.cpixel_bytes();
    let mut cur = Cursor { data, pos: 0 };
    let pixel = |c: &mut Cursor<'_>| -> Result<[u8; 4], SessionError> {
        let bytes = c.take(cp)?;
        Ok(fmt.to_rgba(fmt.read(bytes, cp)))
    };
    let mut tile_pixels: Vec<[u8; 4]> = Vec::new();
    for ty in (0..r.h).step_by(64) {
        for tx in (0..r.w).step_by(64) {
            let (tw, th) = ((r.w - tx).min(64), (r.h - ty).min(64));
            let total = (tw * th) as usize;
            let (px, py) = (r.x + tx, r.y + ty);
            let sub = cur.byte()?;
            let rle = sub & 0x80 != 0;
            let palette_size = usize::from(sub & 0x7f);
            tile_pixels.clear();
            match (rle, palette_size) {
                (false, 0) => {
                    for _ in 0..total {
                        tile_pixels.push(pixel(&mut cur)?);
                    }
                }
                (false, 1) => {
                    let colour = pixel(&mut cur)?;
                    screen
                        .display
                        .fill_rect(Rect::new(px as i32, py as i32, tw, th), colour);
                    continue;
                }
                (false, 2..=16) => {
                    let mut palette = Vec::with_capacity(palette_size);
                    for _ in 0..palette_size {
                        palette.push(pixel(&mut cur)?);
                    }
                    let bits = match palette_size {
                        2 => 1,
                        3..=4 => 2,
                        _ => 4,
                    };
                    for _ in 0..th {
                        let row_bytes = (tw as usize * bits).div_ceil(8);
                        let row = cur.take(row_bytes)?;
                        for x in 0..tw as usize {
                            let bit = x * bits;
                            let index = usize::from(
                                (row[bit / 8] >> (8 - bits - bit % 8)) & ((1u8 << bits) - 1),
                            );
                            tile_pixels.push(
                                *palette
                                    .get(index)
                                    .ok_or_else(|| bad("ZRLE palette index out of range"))?,
                            );
                        }
                    }
                }
                (true, 0) => {
                    while tile_pixels.len() < total {
                        let colour = pixel(&mut cur)?;
                        let run = run_length(&mut cur)?;
                        push_run(&mut tile_pixels, colour, run, total)?;
                    }
                }
                (true, 2..=127) => {
                    let mut palette = Vec::with_capacity(palette_size);
                    for _ in 0..palette_size {
                        palette.push(pixel(&mut cur)?);
                    }
                    while tile_pixels.len() < total {
                        let index = cur.byte()?;
                        let colour = *palette
                            .get(usize::from(index & 0x7f))
                            .ok_or_else(|| bad("ZRLE palette index out of range"))?;
                        let run = if index & 0x80 != 0 {
                            run_length(&mut cur)?
                        } else {
                            1
                        };
                        push_run(&mut tile_pixels, colour, run, total)?;
                    }
                }
                _ => return Err(bad(format!("invalid ZRLE subencoding {sub}"))),
            }
            for (i, rgba) in tile_pixels.iter().enumerate() {
                let (dx, dy) = (i as u32 % tw, i as u32 / tw);
                screen.display.put_pixel_raw(px + dx, py + dy, *rgba);
            }
            screen
                .display
                .mark_dirty(Rect::new(px as i32, py as i32, tw, th));
        }
    }
    Ok(())
}

fn run_length(cur: &mut Cursor<'_>) -> Result<usize, SessionError> {
    let mut len = 1usize;
    loop {
        let b = cur.byte()?;
        len += usize::from(b);
        if b != 255 {
            return Ok(len);
        }
    }
}

fn push_run(
    pixels: &mut Vec<[u8; 4]>,
    colour: [u8; 4],
    run: usize,
    total: usize,
) -> Result<(), SessionError> {
    if pixels.len() + run > total {
        return Err(bad("ZRLE run overruns its tile"));
    }
    pixels.resize(pixels.len() + run, colour);
    Ok(())
}

/// Parse the ServerInit name field length safely (used by the handshake).
pub fn checked_name_len(len: u32) -> Result<usize, SessionError> {
    let len = len as usize;
    if len > MAX_NAME {
        return Err(bad("desktop name too long"));
    }
    Ok(len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::PixelFormat;
    use crate::screen::{guard_global_budget, Screen};
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, ReadBuf};

    const RED: [u8; 3] = [255, 0, 0];
    const GREEN: [u8; 3] = [0, 255, 0];
    const BLUE: [u8; 3] = [0, 0, 255];

    /// A pixel in the client's requested format (32 bpp, memory order B, G, R, X).
    fn px32(c: [u8; 3]) -> [u8; 4] {
        [c[2], c[1], c[0], 0]
    }

    /// The body of a Raw rectangle: `w*h` pixels of one colour.
    fn raw_body(color: [u8; 3], w: u16, h: u16) -> Vec<u8> {
        let px = px32(color);
        let mut body = Vec::with_capacity(w as usize * h as usize * 4);
        for _ in 0..(w as usize * h as usize) {
            body.extend_from_slice(&px);
        }
        body
    }

    /// One rectangle: a 12-byte header followed by its body.
    fn rect(x: u16, y: u16, w: u16, h: u16, encoding: i32, body: &[u8]) -> Vec<u8> {
        let mut r = Vec::new();
        for v in [x, y, w, h] {
            r.extend_from_slice(&v.to_be_bytes());
        }
        r.extend_from_slice(&encoding.to_be_bytes());
        r.extend_from_slice(body);
        r
    }

    /// A FramebufferUpdate message wrapping the given rectangles.
    fn update(rects: &[Vec<u8>]) -> Vec<u8> {
        let mut m = vec![0, 0];
        m.extend_from_slice(&(rects.len() as u16).to_be_bytes());
        for r in rects {
            m.extend_from_slice(r);
        }
        m
    }

    /// An in-memory [`AsyncRead`] that records how many bytes were consumed, so
    /// a test can prove the decoder validates before it reads a payload.
    struct TrackingReader<'a> {
        data: &'a [u8],
        pos: usize,
    }

    impl<'a> TrackingReader<'a> {
        fn new(data: &'a [u8]) -> Self {
            Self { data, pos: 0 }
        }
    }

    impl AsyncRead for TrackingReader<'_> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let this = &mut *self;
            let remaining = &this.data[this.pos..];
            let n = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..n]);
            this.pos += n;
            Poll::Ready(Ok(()))
        }
    }

    /// The update head consumes only the 4-byte message header (type, padding,
    /// count) — never any rectangle payload. The session learns the rectangle
    /// count without the framebuffer lock and without buffering the update.
    #[tokio::test]
    async fn update_head_buffers_no_rectangle_payload() {
        let fmt = PixelFormat::rgb32(false);
        let bytes = update(&[
            rect(0, 0, 4, 4, ENC_RAW, &raw_body(RED, 4, 4)),
            rect(8, 0, 4, 4, ENC_RAW, &raw_body(GREEN, 4, 4)),
        ]);
        let mut decoder = Decoder::new(fmt);
        let mut rd = TrackingReader::new(&bytes);
        let head = decoder.read_message_head(&mut rd).await.unwrap();
        assert!(matches!(head, Head::Update { count: 2 }));
        // 1 byte (type) + 3 bytes (padding + count); no rectangle payload read.
        assert_eq!(rd.pos, 4, "the head must not read any rectangle payload");
    }

    /// `read_rect` bounds-checks the region against the live framebuffer
    /// **before** it reads any payload: a rectangle declaring a 5120x2880 Raw
    /// payload (a ~56 MiB allocation) outside a 64x16 desktop is refused as a
    /// validation error, not by reading (and allocating) the payload first. The
    /// reader stops at the 12-byte rectangle header — the payload is never read.
    #[tokio::test]
    async fn read_rect_validates_before_reading_the_payload() {
        let fmt = PixelFormat::rgb32(false);
        // The budget guard is scoped to the synchronous `Screen::new` and
        // dropped before the first await.
        let mut screen = {
            let _guard = guard_global_budget();
            Screen::new(64, 16).unwrap()
        };
        let mut decoder = Decoder::new(fmt);
        // Update header (count=1) + a Raw rectangle header declaring 5120x2880
        // but lying outside the 64x16 screen; no payload bytes follow.
        let mut bytes = vec![0, 0];
        bytes.extend_from_slice(&1u16.to_be_bytes());
        bytes.extend_from_slice(&rect(0, 0, 5120, 2880, ENC_RAW, &[]));
        let mut rd = TrackingReader::new(&bytes);
        let count = match decoder.read_message_head(&mut rd).await.unwrap() {
            Head::Update { count } => count,
            _ => panic!("expected an update"),
        };
        assert_eq!(count, 1);
        let err = decoder.read_rect(&mut rd, &mut screen).await.unwrap_err();
        // A validation error (region outside the framebuffer), NOT a connection
        // error from reading a missing payload: the region check ran first.
        let SessionError::Plugin { message, .. } = err else {
            panic!("expected a plugin validation error, got {err:?}");
        };
        assert!(message.contains("outside"), "{message}");
        // Only the 4-byte message header + 12-byte rectangle header were read;
        // the ~56 MiB payload was never touched.
        assert_eq!(
            rd.pos,
            4 + 12,
            "the payload must not be read before validation"
        );
    }

    /// A segmented multi-rectangle update (the normal production shape) decodes
    /// through the fused validate-first path and paints every rectangle exactly.
    #[tokio::test]
    async fn multi_rectangle_update_paints_each_rectangle() {
        let fmt = PixelFormat::rgb32(false);
        let bytes = update(&[
            rect(0, 0, 4, 4, ENC_RAW, &raw_body(RED, 4, 4)),
            rect(8, 0, 4, 4, ENC_RAW, &raw_body(GREEN, 4, 4)),
            rect(16, 0, 4, 4, ENC_RAW, &raw_body(BLUE, 4, 4)),
        ]);
        let mut screen = {
            let _guard = guard_global_budget();
            Screen::new(64, 16).unwrap()
        };
        let mut decoder = Decoder::new(fmt);
        let mut rd = &bytes[..];
        let msg = decoder.read_message(&mut rd, &mut screen).await.unwrap();
        assert!(matches!(msg, Message::Update { resized: false }));
        assert_eq!(screen.display.pixel(0, 0), Some([255, 0, 0, 255]));
        assert_eq!(screen.display.pixel(8, 0), Some([0, 255, 0, 255]));
        assert_eq!(screen.display.pixel(16, 0), Some([0, 0, 255, 255]));
        // A rectangle outside the framebuffer is still refused mid-update: the
        // first rectangle is valid, the second (60+8 > 64) lies outside.
        let bad = update(&[
            rect(0, 0, 4, 4, ENC_RAW, &raw_body(RED, 4, 4)),
            rect(60, 0, 8, 8, ENC_RAW, &raw_body(GREEN, 8, 8)),
        ]);
        let mut screen2 = {
            let _guard = guard_global_budget();
            Screen::new(64, 16).unwrap()
        };
        let mut decoder2 = Decoder::new(fmt);
        let mut rd2 = &bad[..];
        let err = decoder2
            .read_message(&mut rd2, &mut screen2)
            .await
            .unwrap_err();
        let SessionError::Plugin { message, .. } = err else {
            panic!("expected a plugin validation error, got {err:?}");
        };
        assert!(message.contains("outside"), "{message}");
    }
}
