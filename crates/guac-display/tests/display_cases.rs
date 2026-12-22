use guac_display::{Display, FlushItem, Rect, MAX_BLOB_BYTES};
use guac_testkit::DisplayReplay;

// ---- DP-RECT ----
#[test]
fn rect_intersection_and_touching() {
    let a = Rect::new(0, 0, 10, 10);
    assert!(a.intersects(&Rect::new(5, 5, 10, 10)));
    assert_eq!(
        a.intersection(&Rect::new(5, 5, 10, 10)),
        Rect::new(5, 5, 5, 5)
    );
    // edge-touching rectangles do not intersect
    assert!(!a.intersects(&Rect::new(10, 0, 5, 5)));
    assert!(!a.intersects(&Rect::new(0, 10, 5, 5)));
}

#[test]
fn rect_empty_and_negative() {
    let a = Rect::new(0, 0, 10, 10);
    assert!(!a.intersects(&Rect::new(5, 5, 0, 5)));
    assert_eq!(
        a.intersection(&Rect::new(-5, -5, 10, 10)),
        Rect::new(0, 0, 5, 5)
    );
    assert_eq!(a.union(&Rect::new(0, 0, 0, 0)), a);
}

#[test]
fn rect_no_overflow_at_extremes() {
    let big = Rect::new(i32::MAX - 1, i32::MAX - 1, u32::MAX, u32::MAX);
    let _ = big.right();
    let _ = big.intersection(&Rect::new(0, 0, 10, 10));
    let _ = big.union(&Rect::new(i32::MIN, i32::MIN, u32::MAX, u32::MAX));
}

#[test]
fn rect_union() {
    let u = Rect::new(0, 0, 5, 5).union(&Rect::new(10, 10, 5, 5));
    assert_eq!(u, Rect::new(0, 0, 15, 15));
}

// ---- DP-DIRTY ----
fn clean(d: &mut Display) {
    d.flush();
}

#[test]
fn dirty_01_single_small_change() {
    let mut d = Display::new(100, 100);
    clean(&mut d);
    d.fill_rect(Rect::new(10, 20, 5, 3), [1, 2, 3, 255]);
    assert_eq!(d.dirty_bands(), vec![Rect::new(10, 20, 5, 3)]);
}

#[test]
fn dirty_02_adjacent_rows_merge() {
    let mut d = Display::new(100, 100);
    clean(&mut d);
    d.fill_rect(Rect::new(10, 10, 5, 2), [1, 1, 1, 255]);
    d.fill_rect(Rect::new(20, 12, 5, 2), [1, 1, 1, 255]);
    assert_eq!(d.dirty_bands(), vec![Rect::new(10, 10, 15, 4)]);
}

#[test]
fn dirty_03_separate_bands_stay_separate() {
    let mut d = Display::new(100, 100);
    clean(&mut d);
    d.fill_rect(Rect::new(0, 0, 100, 2), [1, 1, 1, 255]);
    d.fill_rect(Rect::new(0, 90, 100, 2), [1, 1, 1, 255]);
    assert_eq!(d.dirty_bands().len(), 2);
}

#[test]
fn dirty_04_flush_clears_and_second_flush_is_empty() {
    let mut d = Display::new(50, 50);
    assert!(!d.flush().is_empty());
    assert!(!d.is_dirty());
    assert!(d.flush().is_empty());
}

#[test]
fn dirty_05_resize_marks_all_and_sends_size_first() {
    let mut d = Display::new(50, 50);
    clean(&mut d);
    d.resize(80, 60);
    let out = d.flush();
    assert_eq!(out[0].opcode, "size");
    assert_eq!(out[0].args, vec!["0", "80", "60"]);
    assert_eq!(out[1].opcode, "img");
}

#[test]
fn dirty_out_of_bounds_is_clipped() {
    let mut d = Display::new(10, 10);
    clean(&mut d);
    d.fill_rect(Rect::new(-50, -50, 1000, 1000), [9, 9, 9, 255]);
    assert_eq!(d.dirty_bands(), vec![Rect::new(0, 0, 10, 10)]);
    d.flush();
    d.fill_rect(Rect::new(500, 500, 5, 5), [9, 9, 9, 255]);
    assert!(!d.is_dirty());
}

#[test]
fn dirty_06_wide_horizontal_gap_splits_without_changing_replayed_pixels() {
    let mut d = Display::new(400, 64);
    d.fill_rect(Rect::new(0, 0, 400, 64), [25, 25, 25, 255]);
    let mut replay = DisplayReplay::new();
    for i in d.flush() {
        replay.apply(&i);
    }
    // The islands need not have identical heights. The update on the right
    // is marked first, but the bands have stable left-to-right order.
    let left = Rect::new(8, 10, 32, 24);
    let right = Rect::new(352, 18, 32, 30);
    d.fill_rect(right, [30, 100, 60, 255]);
    d.fill_rect(left, [100, 10, 60, 255]);
    assert_eq!(d.dirty_bands(), [left, right]);
    for i in d.flush() {
        replay.apply(&i);
    }
    assert!(replay.unsupported.is_empty());
    for y in 0..64 {
        for x in 0..400 {
            assert_eq!(replay.pixel(0, x, y), d.pixel(x as u32, y as u32));
        }
    }
}

#[test]
fn dirty_07_small_gap_or_a_bridge_keeps_one_band() {
    let mut d = Display::new(400, 64);
    clean(&mut d);
    d.mark_dirty(Rect::new(8, 10, 32, 24));
    d.mark_dirty(Rect::new(42, 10, 32, 24));
    assert_eq!(d.dirty_bands(), [Rect::new(8, 10, 66, 24)]);
    clean(&mut d);
    d.mark_dirty(Rect::new(8, 10, 32, 24));
    d.mark_dirty(Rect::new(352, 10, 32, 24));
    d.mark_dirty(Rect::new(32, 22, 340, 1));
    assert_eq!(d.dirty_bands(), [Rect::new(8, 10, 376, 24)]);
}

#[test]
fn dirty_08_split_budget_bounds_extra_bands() {
    let mut d = Display::new(1024, 256);
    clean(&mut d);
    for y in (0..256).step_by(8) {
        d.mark_dirty(Rect::new(0, y, 8, 6));
        d.mark_dirty(Rect::new(1016, y, 8, 6));
    }
    let bands = d.dirty_bands();
    assert_eq!(bands.len(), 32 + 8); // 32 preexisting row runs and at most 8 splits.
    for y in (0..256).step_by(8) {
        for dirty in [Rect::new(0, y, 8, 6), Rect::new(1016, y, 8, 6)] {
            assert!(bands.iter().any(|band| band.intersection(&dirty) == dirty));
        }
    }
}

// ---- DP-FLUSH: round-trip through the replay client ----
#[test]
fn flush_02_png_roundtrip_pixels() {
    let mut d = Display::new(64, 32);
    d.fill_rect(Rect::new(0, 0, 64, 32), [10, 20, 30, 255]);
    d.fill_rect(Rect::new(5, 6, 7, 8), [200, 100, 50, 255]);
    let mut rp = DisplayReplay::new();
    for i in d.flush() {
        rp.apply(&i);
    }
    assert!(rp.unsupported.is_empty(), "{:?}", rp.unsupported);
    assert_eq!(rp.size(0), (64, 32));
    assert_eq!(rp.pixel(0, 0, 0), Some([10, 20, 30, 255]));
    assert_eq!(rp.pixel(0, 5, 6), Some([200, 100, 50, 255]));
    assert_eq!(rp.pixel(0, 11, 13), Some([200, 100, 50, 255]));
    assert_eq!(rp.pixel(0, 12, 14), Some([10, 20, 30, 255]));
}

#[test]
fn flush_03_incremental_updates_only_changed_region() {
    let mut d = Display::new(64, 64);
    d.fill_rect(Rect::new(0, 0, 64, 64), [1, 1, 1, 255]);
    let mut rp = DisplayReplay::new();
    for i in d.flush() {
        rp.apply(&i);
    }
    d.fill_rect(Rect::new(10, 10, 4, 4), [255, 0, 0, 255]);
    let out = d.flush();
    assert!(
        out.iter().all(|i| i.opcode != "size"),
        "no size without resize"
    );
    let img = out.iter().find(|i| i.opcode == "img").unwrap();
    assert_eq!(&img.args[4..], ["10", "10"]);
    for i in &out {
        rp.apply(i);
    }
    assert_eq!(rp.pixel(0, 10, 10), Some([255, 0, 0, 255]));
    assert_eq!(rp.pixel(0, 9, 9), Some([1, 1, 1, 255]));
}

#[test]
fn flush_measured_reports_raw_codec_bytes_and_preserves_text_output() {
    use base64::Engine;
    use guac_display::FlushMetrics;

    let mut measured = Display::new(256, 256);
    let mut normal = Display::new(256, 256);
    for d in [&mut measured, &mut normal] {
        d.set_jpeg_enabled(true);
        d.flush();
        d.fill_rect(Rect::new(8, 10, 16, 16), [25, 25, 25, 255]);
        d.fill_rect(Rect::new(8, 40, 128, 128), [220, 20, 40, 255]);
    }
    let (instructions, metrics) = measured.flush_measured();
    assert_eq!(instructions, normal.flush());
    let raw_bytes: usize = instructions
        .iter()
        .filter(|i| i.opcode == "blob")
        .map(|i| {
            base64::engine::general_purpose::STANDARD
                .decode(&i.args[1])
                .unwrap()
                .len()
        })
        .sum();
    assert_eq!(metrics.encoded_pixels, 16 * 16 + 128 * 128);
    assert_eq!(metrics.encoded_bytes, raw_bytes);
    assert_eq!((metrics.png_bands, metrics.jpeg_bands), (1, 1));
    let (instructions, metrics) = measured.flush_measured();
    assert!(instructions.is_empty());
    assert_eq!(metrics, FlushMetrics::default());
}

#[test]
fn flush_blob_chunking_respects_limit() {
    use base64::Engine;
    let mut d = Display::new(300, 300);
    // Opt into the JPEG path so the chunking assertions below exercise the
    // lossy encoder's output (the pre-gate behaviour for colourful bands).
    d.set_jpeg_enabled(true);
    // noisy content defeats PNG compression, forcing several blobs
    let mut x = 12345u32;
    for y in 0..300 {
        for xx in 0..300 {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            d.put_pixel_raw(
                xx,
                y,
                [(x >> 8) as u8, (x >> 16) as u8, (x >> 24) as u8, 255],
            );
        }
    }
    d.mark_dirty(Rect::new(0, 0, 300, 300));
    let out = d.flush();
    let blobs: Vec<_> = out.iter().filter(|i| i.opcode == "blob").collect();
    assert!(blobs.len() > 1);
    for b in &blobs {
        let n = base64::engine::general_purpose::STANDARD
            .decode(&b.args[1])
            .unwrap()
            .len();
        assert!(n <= MAX_BLOB_BYTES);
        // The base64 payload is one protocol element: it must fit the element
        // cap our own parser enforces (cracamole owns both ends of the
        // protocol, so the cap is ours to set).
        assert!(b.args[1].chars().count() <= guac_protocol::MAX_ELEMENT_LEN);
    }
    // guacamole.js appends blob payloads verbatim, so only the last may be padded
    for b in &blobs[..blobs.len() - 1] {
        assert!(
            !b.args[1].contains('='),
            "padding inside a multi-blob image"
        );
    }
    // every img has a matching end
    let imgs = out.iter().filter(|i| i.opcode == "img").count();
    assert_eq!(imgs, out.iter().filter(|i| i.opcode == "end").count());
    // The whole instruction stream must survive a real Guacamole parse: an
    // over-long element would fail here with ElementTooLong.
    let wire: Vec<u8> = out.iter().flat_map(|i| i.encode()).collect();
    let mut parser = guac_protocol::Parser::new();
    parser.feed(&wire).unwrap();
    let mut parsed = vec![];
    while let Some(i) = parser.next_instruction() {
        parsed.push(i);
    }
    assert_eq!(
        parsed, out,
        "flush output must round-trip through the parser"
    );
}

#[test]
fn copy_rect_pure_scroll_emits_copy_without_img() {
    let mut d = Display::new(10, 10);
    for y in 0..10u32 {
        d.fill_rect(Rect::new(0, y as i32, 10, 1), [y as u8, 0, 0, 255]);
    }
    d.flush();
    // scroll up by 2 rows: source rows 2..9 land at rows 0..7
    d.copy_rect(Rect::new(0, 2, 10, 8), 0, 0);
    assert_eq!(d.pixel(0, 0), Some([2, 0, 0, 255]));
    assert_eq!(d.pixel(0, 7), Some([9, 0, 0, 255]));
    // the move itself marks nothing dirty: it is replayed as a copy
    assert!(d.dirty_bands().is_empty());
    let out = d.flush();
    let copies: Vec<_> = out.iter().filter(|i| i.opcode == "copy").collect();
    assert_eq!(copies.len(), 1);
    assert_eq!(
        copies[0].args,
        vec!["0", "0", "2", "10", "8", "14", "0", "0", "0"]
    );
    assert!(
        !out.iter().any(|i| i.opcode == "img"),
        "a pure scroll must not re-encode any band"
    );
}

#[test]
fn copy_rect_overlapping_dirty_band_falls_back_to_img() {
    let mut d = Display::new(10, 10);
    d.flush();
    // The source row is itself dirty: the copy cannot be proven safe, so the
    // call-time gate in `copy_rect` drops it and marks its destination dirty
    // for re-encoding as an ordinary band.
    d.fill_rect(Rect::new(0, 2, 10, 1), [1, 2, 3, 255]);
    d.copy_rect(Rect::new(0, 2, 10, 4), 0, 0);
    let out = d.flush();
    assert!(
        !out.iter().any(|i| i.opcode == "copy"),
        "an unsafe copy must not be replayed"
    );
    // destination (rows 0..3) merged with the dirty source row 2: one band
    // covering rows 0..3, re-encoded as an img.
    let imgs: Vec<_> = out.iter().filter(|i| i.opcode == "img").collect();
    assert_eq!(imgs.len(), 1);
    assert_eq!(imgs[0].args[4], "0"); // x
    assert_eq!(imgs[0].args[5], "0"); // y
                                      // the dirty state is fully cleared afterwards
    assert!(d.dirty_bands().is_empty());
}

#[test]
fn copy_rect_before_drawing_src_row_still_replays_the_copy() {
    // The terminal-scroll shape: the move is recorded while the source is
    // clean, then the renderer paints a row inside the source. The copy must
    // still be replayed (the client applies it before the band, reading the
    // same pre-paint bytes the server's snapshot read), and the replayed
    // frame must be pixel-identical to the server's.
    let mut d = Display::new(10, 10);
    for y in 0..10u32 {
        d.fill_rect(Rect::new(0, y as i32, 10, 1), [y as u8, 0, 0, 255]);
    }
    let mut rp = DisplayReplay::new();
    for i in d.flush() {
        rp.apply(&i);
    }
    // scroll up by 2 rows, then paint the new bottom row (inside the source)
    d.copy_rect(Rect::new(0, 2, 10, 8), 0, 0);
    d.fill_rect(Rect::new(0, 9, 10, 1), [77, 88, 99, 255]);
    let out = d.flush();
    let copies: Vec<_> = out.iter().filter(|i| i.opcode == "copy").collect();
    assert_eq!(copies.len(), 1, "the recorded copy must be replayed");
    let imgs: Vec<_> = out.iter().filter(|i| i.opcode == "img").collect();
    assert_eq!(imgs.len(), 1, "only the painted row re-encodes");
    assert_eq!(imgs[0].args[5], "9", "the band is the bottom row");
    for i in &out {
        rp.apply(i);
    }
    for y in 0..10u32 {
        for x in 0..10u32 {
            assert_eq!(
                d.pixel(x, y),
                rp.pixel(0, x as usize, y as usize),
                "pixel ({x},{y}) diverged"
            );
        }
    }
}

#[test]
fn copy_rect_replay_matches_memmove_pixel_for_pixel() {
    // A replaying client must end up pixel-identical to the server after a
    // sequence of overlapping copies (some replayed, some re-encoded).
    let mut d = Display::new(16, 16);
    for y in 0..16u32 {
        for x in 0..16u32 {
            d.fill_rect(
                Rect::new(x as i32, y as i32, 1, 1),
                [(x * 7 + y * 13) as u8, y as u8, (x ^ y) as u8, 255],
            );
        }
    }
    let mut replay = DisplayReplay::new();
    for i in d.flush() {
        replay.apply(&i);
    }
    // scroll up 3, back down 2 (overlaps the first copy), then a horizontal
    // shift that overlaps both previous destinations
    d.copy_rect(Rect::new(0, 3, 16, 10), 0, 0);
    d.copy_rect(Rect::new(0, 0, 16, 12), 0, 2);
    d.copy_rect(Rect::new(2, 0, 14, 16), 0, 0);
    for i in d.flush() {
        replay.apply(&i);
    }
    for y in 0..16usize {
        for x in 0..16usize {
            assert_eq!(
                d.pixel(x as u32, y as u32),
                replay.pixel(0, x, y),
                "pixel ({x},{y}) diverged after copy replay"
            );
        }
    }
}

#[test]
fn flush_binary_emits_copy_item_for_safe_scroll() {
    let mut d = Display::new(10, 10);
    for y in 0..10u32 {
        d.fill_rect(Rect::new(0, y as i32, 10, 1), [y as u8, 0, 0, 255]);
    }
    d.flush();
    d.copy_rect(Rect::new(0, 2, 10, 8), 0, 0);
    let out = d.flush_binary();
    assert!(out.iter().any(|i| matches!(
        i,
        FlushItem::Copy {
            src_x: 0,
            src_y: 2,
            w: 10,
            h: 8,
            dst_x: 0,
            dst_y: 0
        }
    )));
    assert!(
        !out.iter().any(|i| matches!(i, FlushItem::Frame(_))),
        "a pure scroll must not encode any binary frame"
    );
}

#[test]
fn copy_rect_records_only_the_moved_subrectangle_when_clipped() {
    let mut d = Display::new(10, 10);
    for y in 0..10u32 {
        d.fill_rect(Rect::new(0, y as i32, 10, 1), [y as u8, 0, 0, 255]);
    }
    d.flush();
    // source hangs off the right edge (5..15 clipped to 5..10); destination
    // hangs off the bottom (3..13 clipped to 3..10)
    d.copy_rect(Rect::new(5, 5, 10, 10), 3, 3);
    let out = d.flush();
    let copies: Vec<_> = out.iter().filter(|i| i.opcode == "copy").collect();
    assert_eq!(copies.len(), 1);
    // recorded op equals the exact sub-rectangle the memmove touched
    assert_eq!(
        copies[0].args,
        vec!["0", "5", "5", "5", "5", "14", "0", "3", "3"]
    );
}

#[test]
fn resize_drops_pending_copies() {
    let mut d = Display::new(10, 10);
    for y in 0..10u32 {
        d.fill_rect(Rect::new(0, y as i32, 10, 1), [y as u8, 0, 0, 255]);
    }
    d.flush();
    d.copy_rect(Rect::new(0, 2, 10, 8), 0, 0);
    assert!(d.is_dirty());
    // a resize re-encodes everything; the stale copy must not be replayed
    d.resize(12, 12);
    let out = d.flush();
    assert!(!out.iter().any(|i| i.opcode == "copy"));
    assert!(out.iter().any(|i| i.opcode == "size"));
}

#[test]
fn stream_ids_are_unique_within_flush() {
    let mut d = Display::new(20, 20);
    d.flush();
    d.fill_rect(Rect::new(0, 0, 20, 2), [1, 1, 1, 255]);
    d.fill_rect(Rect::new(0, 10, 20, 2), [1, 1, 1, 255]);
    let ids: Vec<_> = d
        .flush()
        .into_iter()
        .filter(|i| i.opcode == "img")
        .map(|i| i.args[0].clone())
        .collect();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
}

// ---- Adaptive JPEG/PNG encoding ----

/// Fill the whole display with saturated primaries in 8x8 blocks so the
/// colourfulness probe sees a high fraction of colourful pixels.
fn fill_colourful_display(d: &mut Display, w: u32, h: u32) {
    let primaries = [
        [255u8, 0, 0, 255],
        [0, 255, 0, 255],
        [0, 0, 255, 255],
        [255, 255, 0, 255],
    ];
    for by in (0..h).step_by(8) {
        for bx in (0..w).step_by(8) {
            let c = primaries[((bx / 8 + by / 8) % primaries.len() as u32) as usize];
            d.fill_rect(Rect::new(bx as i32, by as i32, 8, 8), c);
        }
    }
}

#[test]
fn adaptive_encoding_picks_jpeg_for_large_colourful_bands() {
    let mut d = Display::new(256, 256);
    // The plugin gate: a client that announced image/jpeg (see
    // ClientCaps::supports_jpeg wiring in the protocol plugins).
    d.set_jpeg_enabled(true);
    fill_colourful_display(&mut d, 256, 256);
    let mimes: Vec<_> = d
        .flush()
        .into_iter()
        .filter(|i| i.opcode == "img")
        .map(|i| i.args[3].clone())
        .collect();
    assert_eq!(mimes, vec!["image/jpeg".to_string()]);
}

#[test]
fn adaptive_encoding_keeps_png_for_small_or_monochrome_bands() {
    // Large but monochrome: the colourfulness gate keeps it lossless.
    let mut d = Display::new(256, 256);
    d.fill_rect(Rect::new(0, 0, 256, 256), [120, 120, 120, 255]);
    let mimes: Vec<_> = d
        .flush()
        .into_iter()
        .filter(|i| i.opcode == "img")
        .map(|i| i.args[3].clone())
        .collect();
    assert_eq!(mimes, vec!["image/png".to_string()]);

    // Small colourful band (below the area gate): stays lossless PNG.
    let mut d = Display::new(256, 256);
    fill_colourful_display(&mut d, 256, 256);
    d.flush();
    d.fill_rect(Rect::new(0, 0, 32, 32), [255, 0, 0, 255]);
    let mimes: Vec<_> = d
        .flush()
        .into_iter()
        .filter(|i| i.opcode == "img")
        .map(|i| i.args[3].clone())
        .collect();
    assert_eq!(mimes, vec!["image/png".to_string()]);
}

#[test]
fn jpeg_band_roundtrips_through_the_replay_client() {
    let mut d = Display::new(128, 128);
    d.set_jpeg_enabled(true);
    // Solid blocks well away from the band edges: chroma subsampling must not
    // blur them, so the decoded pixels stay close to the source.
    d.fill_rect(Rect::new(0, 0, 128, 64), [200, 30, 30, 255]);
    d.fill_rect(Rect::new(0, 64, 128, 64), [30, 30, 200, 255]);
    let mut rp = DisplayReplay::new();
    for i in d.flush() {
        rp.apply(&i);
    }
    assert!(rp.unsupported.is_empty(), "{:?}", rp.unsupported);
    for (x, y, want) in [
        (16, 16, [200u8, 30, 30]),
        (64, 32, [200, 30, 30]),
        (16, 96, [30, 30, 200]),
        (100, 110, [30, 30, 200]),
    ] {
        let p = rp.pixel(0, x, y).unwrap_or([0, 0, 0, 0]);
        for c in 0..3 {
            assert!(
                p[c].abs_diff(want[c]) <= 8,
                "channel {c} at ({x},{y}) drifted too far: {:?} vs {want:?}",
                &p[..3]
            );
        }
        assert_eq!(p[3], 255);
    }
}

#[test]
fn size_is_bounded_so_a_client_cannot_exhaust_memory() {
    use guac_display::MAX_DIMENSION;
    let d = Display::new(u32::MAX, 1);
    assert_eq!(d.size(), (MAX_DIMENSION, 1));
    let mut d = Display::new(10, 10);
    d.resize(0, u32::MAX / 2);
    assert_eq!(d.size(), (1, MAX_DIMENSION));
    d.fill_rect(
        Rect::new(i32::MIN, i32::MIN, u32::MAX, u32::MAX),
        [1, 2, 3, 255],
    );
    let _ = d.flush();
}

#[test]
fn img_uses_over_not_src_so_partial_updates_cannot_clear_the_layer() {
    // SRC (12) maps to canvas "copy", which clears the whole layer outside the drawn
    // rect in browsers. OVER (14) is identical for opaque pixels and clips to the image.
    let mut d = Display::new(40, 40);
    d.flush();
    d.fill_rect(Rect::new(0, 30, 40, 5), [9, 9, 9, 255]);
    let out = d.flush();
    let img = out.iter().find(|i| i.opcode == "img").unwrap();
    assert_eq!(img.args[1], "14");
}

// ---- DP-5K (Phase 3: VNC native 5K support) ----

#[test]
fn display_with_a_caller_cap_keeps_5k_and_the_default_stays_at_4096() {
    // The default constructor is the RDP/terminal/SSH backstop and must not
    // move: 5120-wide sizes still clamp to 4096 per side.
    let d = Display::new(5120, 2880);
    assert_eq!(d.size(), (4096, 2880), "the default clamp is unchanged");
    let d = Display::new(6016, 3384);
    assert_eq!(d.size(), (4096, 3384));
    // A caller-specific cap (proto-vnc's screen budget) reaches 5K unclipped.
    let d = Display::new_with_max_dimension(5120, 2880, 5120);
    assert_eq!(d.size(), (5120, 2880));
    // The stored cap clamps resize too — a mechanical backstop; the caller's
    // policy rejects oversized geometries before they ever get here.
    let mut d = Display::new_with_max_dimension(64, 48, 5120);
    d.resize(6000, 100);
    assert_eq!(d.size(), (5120, 100));
    let mut d = Display::new(64, 48);
    d.resize(6000, 100);
    assert_eq!(d.size(), (4096, 100));
}

#[test]
fn display_5k_corners_survive_a_rotation_resize() {
    // Rotating a 5K desktop (5120x2880 -> 2880x5120, same pixel count): the
    // overlapping region keeps its content, everything else reads black.
    let mut d = Display::new_with_max_dimension(5120, 2880, 5120);
    d.fill_rect(Rect::new(0, 0, 64, 64), [255, 0, 0, 255]);
    d.fill_rect(Rect::new(5056, 2816, 64, 64), [0, 255, 0, 255]);
    d.resize(2880, 5120);
    assert_eq!(d.size(), (2880, 5120));
    let fb = d.framebuffer();
    let px = |x: u32, y: u32| {
        let o = ((y * 2880 + x) * 4) as usize;
        [fb[o], fb[o + 1], fb[o + 2], fb[o + 3]]
    };
    assert_eq!(px(0, 0), [255, 0, 0, 255], "the overlapping corner is kept");
    assert_eq!(px(63, 63), [255, 0, 0, 255]);
    assert_eq!(px(100, 100), [0, 0, 0, 0], "untouched overlap reads black");
    // The old bottom-right corner falls outside the 2880x2880 overlap.
    assert_eq!(px(2879, 2879), [0, 0, 0, 0]);
    // The new region (rows >= 2880) starts black.
    assert_eq!(px(0, 3000), [0, 0, 0, 0]);
}

#[test]
fn display_5k_full_desktop_band_stays_under_the_wire_limit() {
    // guac-protocol's MAX_BINARY_FRAME_BYTES (68 MiB) was sized for the
    // historical 4096x4096 = 2^24-pixel worst-case band. VNC's 5K policy
    // keeps every band inside 2^24 pixels, so the invariant must hold
    // unchanged at 5120x2880: flush a full desktop of per-pixel noise (the
    // worst case for a lossless encoder) on the binary channel and check the
    // wire size.
    let mut d = Display::new_with_max_dimension(5120, 2880, 5120);
    // Per-pixel splitmix64 noise — the worst case for a lossless encoder
    // (the png crate's adaptive filter cannot help on uniform-random data,
    // and a constant-per-row pattern would compress away under the None
    // filter and prove nothing).
    let mut state = 0x1234_5678_9ABC_DEFEu64;
    let mut row = vec![0u8; 5120 * 4];
    for y in 0..2880 {
        for chunk in row.as_chunks_mut::<4>().0 {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^= z >> 31;
            chunk[0] = ((z >> 24) & 0xff) as u8;
            chunk[1] = ((z >> 16) & 0xff) as u8;
            chunk[2] = ((z >> 8) & 0xff) as u8;
        }
        // put_row_raw forces alpha to 255 (the framebuffer is opaque).
        d.put_row_raw(0, y, &row);
    }
    d.mark_dirty(Rect::new(0, 0, 5120, 2880));
    let items = d.flush_binary();
    let frames: Vec<_> = items
        .iter()
        .filter_map(|i| match i {
            FlushItem::Frame(f) => Some(f),
            _ => None,
        })
        .collect();
    assert_eq!(
        frames.len(),
        1,
        "the fully dirty desktop merges into one band"
    );
    let f = frames[0];
    assert_eq!((f.x, f.y), (0, 0));
    assert_eq!(f.mime, guac_protocol::Mime::Png, "lossless by default");
    assert!(
        f.data.len() < guac_protocol::MAX_BINARY_FRAME_BYTES,
        "the 5K full-desktop band is {} bytes, over the {}-byte wire limit",
        f.data.len(),
        guac_protocol::MAX_BINARY_FRAME_BYTES
    );
    // The pattern must actually be near-incompressible, or this test would
    // prove nothing: raw RGBA is 5120*2880*4 = 56.25 MiB, so a PNG that
    // compressed far below that would not exercise the bound.
    assert!(
        f.data.len() > 30 * 1024 * 1024,
        "the noise band compressed to {} bytes — the pattern is not a worst case",
        f.data.len()
    );
}
