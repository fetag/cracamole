//! Offline classic Guacamole text-path comparison.
//! Run `cargo bench --offline --locked -p guac-display --bench classic_display`.
//! Inputs are deterministic and synthetic; output is per-update means. Codec time
//! is synchronous elapsed time, not thread CPU time. Guac bytes include base64
//! and Guacamole framing, but not WebSocket headers or transport compression.

use guac_display::{Display, Rect};
use std::hint::black_box;
use std::time::{Duration, Instant};

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;
const WARMUP: u32 = 8;
const SAMPLES: u32 = 60;

fn main() {
    for (name, paint) in [
        ("sparse two-area", sparse as fn(&mut Display, u32)),
        ("text row", text),
        ("moving image", moving_image),
    ] {
        let mut display = Display::new(WIDTH, HEIGHT);
        display.set_jpeg_enabled(true);
        display.fill_rect(Rect::new(0, 0, WIDTH, HEIGHT), [25, 25, 25, 255]);
        black_box(display.flush()); // Exclude the initial framebuffer and resize.
        for frame in 0..WARMUP {
            paint(&mut display, frame);
            black_box(display.flush_measured());
        }
        let (mut pixels, mut codec_bytes, mut guac_bytes) = (0, 0, 0);
        let (mut png, mut jpeg) = (0, 0);
        let (mut codec, mut flush) = (Duration::ZERO, Duration::ZERO);
        for frame in WARMUP..WARMUP + SAMPLES {
            paint(&mut display, frame);
            let start = Instant::now();
            let (instructions, metrics) = display.flush_measured();
            flush += start.elapsed();
            codec += metrics.codec_elapsed;
            pixels += metrics.encoded_pixels;
            codec_bytes += metrics.encoded_bytes;
            png += metrics.png_bands;
            jpeg += metrics.jpeg_bands;
            guac_bytes += instructions.iter().map(|i| i.encode().len()).sum::<usize>();
        }
        let n = SAMPLES as usize;
        println!(
            "{name}: {} pixels, {} codec B, {} Guac B, {:.1} codec us, {:.1} flush us, {:.2} PNG + {:.2} JPEG bands/update",
            pixels / u64::from(SAMPLES),
            codec_bytes / n,
            guac_bytes / n,
            codec.as_secs_f64() * 1e6 / f64::from(SAMPLES),
            flush.as_secs_f64() * 1e6 / f64::from(SAMPLES),
            png as f64 / f64::from(SAMPLES),
            jpeg as f64 / f64::from(SAMPLES),
        );
    }
}

fn sparse(d: &mut Display, frame: u32) {
    let shade = if frame.is_multiple_of(2) { 90 } else { 160 };
    d.fill_rect(Rect::new(16, 300, 32, 32), [shade, 30, 30, 255]);
    d.fill_rect(Rect::new(1232, 300, 32, 32), [30, shade, 30, 255]);
}

fn text(d: &mut Display, frame: u32) {
    // Synthetic monochrome glyph strokes within a single updated row of text.
    let row = Rect::new(8, 100, 960, 18);
    for y in 0..row.h {
        for x in 0..row.w {
            let glyph = (x / 8 + frame) * 17;
            let ink = x % 8 < 6 && (2..14).contains(&y) && (glyph >> ((x + y) % 8)) & 1 != 0;
            let v = if ink { 215 } else { 25 };
            d.put_pixel_raw(row.x as u32 + x, row.y as u32 + y, [v, v, v, 255]);
        }
    }
    d.mark_dirty(row);
}

fn moving_image(d: &mut Display, frame: u32) {
    // Pan a colourful image-like pattern inside a fixed viewport (dense update).
    let rect = Rect::new(240, 135, 800, 450);
    for y in 0..rect.h {
        for x in 0..rect.w {
            let u = x + frame * 5;
            let v = y + frame * 3;
            let c = [(u ^ v) as u8, (v * 2 + u / 3) as u8, (u * 3 + v) as u8, 255];
            d.put_pixel_raw(rect.x as u32 + x, rect.y as u32 + y, c);
        }
    }
    d.mark_dirty(rect);
}
