//! Transport-scale bandwidth / encode benchmark (Phase 5).
//!
//! Measures, in-process and with no Xvnc/browser, the compressed image payload
//! and the synchronous resample + encode time of a fixed-content 5K desktop
//! flushed at the native resolution versus the capped Web outputs (1440p /
//! 1080p), plus a partial update.
//!
//! # Scope — read before quoting any number
//! * **Bytes** = the compressed image payload (JPEG/PNG codec data) that
//!   `flush_binary` emits for the frame bands. It EXCLUDES the guac wire
//!   framing (instruction headers, `size`, `sync`, `copy`) and the network.
//! * **Time** = the synchronous resample + encode on this machine. For the
//!   capped outputs the area resample runs first, then the encoder; the two are
//!   reported separately and summed. It is NOT end-to-end: it excludes the RFB
//!   fetch from the Mac, the WebSocket transport, and the browser's decode and
//!   paint.
//! * **Native** is an *internal baseline only* — a Web VNC session never
//!   receives it (the transport is hard-capped at the 2560x1440 class); it is
//!   the reference the capped outputs are compared against.
//!
//! Run: `cargo bench -p proto-vnc --bench transport_scale`
//!
//! Each configuration is measured `ITERS` times (the first discarded as a warm
//! run); the reported time is the mean of the rest. Content is a fixed
//! deterministic pattern so the comparison is synchronized (same pixels, same
//! encoder, same machine).

use guac_display::{Display, FlushItem, Rect};
use proto_vnc::scale::{output_size, ScaleMode, ScalePipeline};
use std::time::{Duration, Instant};

/// The 5K-class Retina framebuffer macOS Screen Sharing reports.
const FIVE_K: (u32, u32) = (5120, 2880);
/// Measurement iterations per configuration (the first is a warm run).
const ITERS: usize = 7;

/// A fixed, colourful, deterministic pattern: large colourful bands take the
/// JPEG path (the browser client announces `image/jpeg`), matching a real
/// desktop session, and every pixel is distinct enough to exercise the encoder.
fn paint_fixed(d: &mut Display, w: u32, h: u32) {
    for y in 0..h {
        for x in 0..w {
            let r = (x * 7 + y * 13) % 256;
            let g = (x * 3 + y * 29) % 256;
            let b = (x * 11 + y * 5) % 256;
            d.put_pixel_raw(x, y, [r as u8, g as u8, b as u8, 255]);
        }
    }
    d.mark_dirty(Rect::new(0, 0, w, h));
}

/// A fresh fixed-content 5K source display (JPEG enabled, like a browser client).
fn fixed_source() -> Display {
    let (w, h) = FIVE_K;
    let mut d = Display::new_with_max_dimension(w, h, 5120);
    d.set_jpeg_enabled(true);
    paint_fixed(&mut d, w, h);
    d
}

/// The compressed image payload of a flush: the sum of the frame bands' codec
/// data. Wire framing (`size` / `sync` / `copy` headers) is deliberately
/// excluded — this is the image data, not the whole instruction stream.
fn payload_of(items: &[FlushItem]) -> usize {
    items
        .iter()
        .map(|i| match i {
            FlushItem::Frame(f) => f.data.len(),
            FlushItem::Size(_, _) | FlushItem::Copy { .. } => 0,
        })
        .sum()
}

/// Run `one` `ITERS` times (the first discarded as a warm run). Each call
/// performs one full cycle and returns `(resample, flush, payload bytes)`. The
/// mean resample and encode times are printed and summed; the payload bytes are
/// returned for the savings summary.
fn benchmark<F>(label: &str, mut one: F) -> usize
where
    F: FnMut() -> (Duration, Duration, usize),
{
    let mut tr = Duration::ZERO;
    let mut tf = Duration::ZERO;
    let mut bytes = 0;
    for i in 0..ITERS {
        let (r, f, b) = one();
        if i > 0 {
            tr += r;
            tf += f;
            bytes = b;
        }
    }
    let n = (ITERS - 1) as f64;
    let r_ms = tr.as_secs_f64() * 1000.0 / n;
    let f_ms = tf.as_secs_f64() * 1000.0 / n;
    println!(
        "  {label:<24}{bytes:>9} B   resample {r_ms:>7.2} ms + encode {f_ms:>7.2} ms = {:>7.2} ms",
        r_ms + f_ms
    );
    bytes
}

fn main() {
    let (nw, nh) = FIVE_K;
    let full = Rect::new(0, 0, nw, nh);
    // A partial update: a 640x360 block (1/40th of the desktop) repaints, the
    // way a cursor block or a small window change does.
    let part = Rect::new(1024, 512, 640, 360);

    println!("Transport-scale benchmark — fixed-content {nw}x{nh} desktop, JPEG path");
    println!("bytes = compressed image payload (excl. wire framing);");
    println!(
        "time  = synchronous resample + encode (NOT end-to-end: no network, no browser decode)."
    );
    println!("native is an internal baseline only; a Web VNC session never receives it.\n");

    // --- Native baseline (5K flushed directly; there is no resample) ---
    let mut native = fixed_source();
    let native_bytes = benchmark("native 5120x2880 (base)", || {
        native.mark_dirty(full);
        let f = Instant::now();
        let items = native.flush_binary();
        let flush = f.elapsed();
        (Duration::ZERO, flush, payload_of(&items))
    });

    // --- 1440p (Qhd) full frame: resample 5K -> capped output, then encode ---
    let qhd_out = output_size(FIVE_K, ScaleMode::Qhd, (0, 0));
    let mut src = fixed_source();
    let mut qhd = ScalePipeline::new(FIVE_K, ScaleMode::Qhd, (0, 0), true).unwrap();
    let qhd_bytes = benchmark(&format!("1440p {}x{}", qhd_out.0, qhd_out.1), || {
        let r = Instant::now();
        qhd.resample_full(&mut src);
        let resample = r.elapsed();
        let f = Instant::now();
        let items = qhd.output_mut().flush_binary();
        let flush = f.elapsed();
        (resample, flush, payload_of(&items))
    });
    drop(qhd);

    // --- 1080p (Fhd) full frame ---
    let fhd_out = output_size(FIVE_K, ScaleMode::Fhd, (0, 0));
    let mut src2 = fixed_source();
    let mut fhd = ScalePipeline::new(FIVE_K, ScaleMode::Fhd, (0, 0), true).unwrap();
    let fhd_bytes = benchmark(&format!("1080p {}x{}", fhd_out.0, fhd_out.1), || {
        let r = Instant::now();
        fhd.resample_full(&mut src2);
        let resample = r.elapsed();
        let f = Instant::now();
        let items = fhd.output_mut().flush_binary();
        let flush = f.elapsed();
        (resample, flush, payload_of(&items))
    });
    drop(fhd);

    // --- Partial update at 1440p: repaint a block, project (resample the band),
    // then encode the band ---
    let mut src3 = fixed_source();
    let mut pipe = ScalePipeline::new(FIVE_K, ScaleMode::Qhd, (0, 0), true).unwrap();
    pipe.resample_full(&mut src3);
    // Warm the output once so the partial projection has a baseline, then
    // measure the projected band only (the dirty region the block covers).
    pipe.output_mut()
        .mark_dirty(Rect::new(0, 0, qhd_out.0, qhd_out.1));
    let _ = pipe.output_mut().flush_binary();
    let part_bytes = benchmark("1440p partial 640x360", || {
        let r = Instant::now();
        src3.mark_dirty(part);
        pipe.project(&mut src3);
        let resample = r.elapsed();
        let f = Instant::now();
        let items = pipe.output_mut().flush_binary();
        let flush = f.elapsed();
        (resample, flush, payload_of(&items))
    });
    drop(pipe);

    // --- Payload savings summary (vs the native baseline) ---
    let pct = |b: usize| -> String {
        if native_bytes == 0 {
            "n/a".to_string()
        } else {
            format!(
                "{:.1}% less than native",
                (1.0 - b as f64 / native_bytes as f64) * 100.0
            )
        }
    };
    println!();
    println!("Compressed-payload savings vs the native baseline:");
    println!(
        "  1440p full:              {} ({})",
        qhd_bytes,
        pct(qhd_bytes)
    );
    println!(
        "  1080p full:              {} ({})",
        fhd_bytes,
        pct(fhd_bytes)
    );
    println!("  1440p partial 640x360:   {}", part_bytes);
}
