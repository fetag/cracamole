use cracamole_desktop::display::Display;
use guac_display::{Display as ServerDisplay, Rect};
use guac_protocol::Instruction;

#[test]
fn renders_server_frames_and_preserves_untouched_pixels() {
    let mut server = ServerDisplay::new(16, 12);
    let mut client = Display::default();
    server.fill_rect(Rect::new(0, 0, 16, 12), [12, 34, 56, 255]);
    for instruction in server.flush() {
        client.apply(&instruction).unwrap();
    }
    assert_eq!(client.dimensions(), (16, 12));
    assert_eq!(client.pixels(), server.framebuffer());
    server.fill_rect(Rect::new(3, 4, 5, 2), [200, 100, 50, 255]);
    for instruction in server.flush() {
        client.apply(&instruction).unwrap();
    }
    assert_eq!(client.pixels(), server.framebuffer());
}

#[test]
fn rejects_oversized_frames_and_bad_streams() {
    let mut client = Display::default();
    assert!(client
        .apply(&Instruction::new("size", ["0", "4097", "2"]))
        .is_err());
    assert_eq!(client.dimensions(), (0, 0));
    client
        .apply(&Instruction::new("size", ["0", "2", "2"]))
        .unwrap();
    assert!(client
        .apply(&Instruction::new("blob", ["missing", "AAAA"]))
        .is_err());
    client
        .apply(&Instruction::new(
            "img",
            ["1", "14", "0", "image/png", "0", "0"],
        ))
        .unwrap();
    assert!(client
        .apply(&Instruction::new(
            "img",
            ["1", "14", "0", "image/png", "0", "0"]
        ))
        .is_err());
    assert!(client
        .apply(&Instruction::new("blob", ["1", "!!!"]))
        .is_err());
    assert!(client.apply(&Instruction::new("end", ["1"])).is_err());
    assert_eq!(client.pixels(), &[0; 16]);
}

#[test]
fn jpeg_bands_roundtrip_with_lossy_tolerance() {
    // A large fully-colourful band takes the server's JPEG path; the desktop
    // client must decode it. JPEG is lossy, so interior pixels only need to
    // approximate the source (sampled away from block boundaries).
    let mut server = ServerDisplay::new(128, 128);
    // The server-side gate: the desktop client announces image/jpeg in its
    // handshake (cracamole-desktop session), so the plugin enables JPEG.
    server.set_jpeg_enabled(true);
    server.fill_rect(Rect::new(0, 0, 128, 64), [200, 30, 30, 255]);
    server.fill_rect(Rect::new(0, 64, 128, 64), [30, 30, 200, 255]);
    let mut client = Display::default();
    let mut saw_jpeg = false;
    for instruction in server.flush() {
        if instruction.opcode == "img" {
            assert_eq!(instruction.args[3], "image/jpeg");
            saw_jpeg = true;
        }
        client.apply(&instruction).unwrap();
    }
    assert!(saw_jpeg, "large colourful band must use JPEG");
    assert_eq!(client.dimensions(), (128, 128));
    for (x, y, want) in [
        (16, 16, [200u8, 30, 30]),
        (96, 48, [200, 30, 30]),
        (16, 96, [30, 30, 200]),
        (96, 112, [30, 30, 200]),
    ] {
        let o = (y * 128 + x) * 4;
        let p = &client.pixels()[o..o + 4];
        for c in 0..3 {
            assert!(
                p[c].abs_diff(want[c]) <= 8,
                "channel {c} at ({x},{y}) drifted too far: {p:?} vs {want:?}"
            );
        }
        assert_eq!(p[3], 255);
    }
}

#[test]
fn rejects_unknown_image_mimetype() {
    let mut client = Display::default();
    client
        .apply(&Instruction::new("size", ["0", "8", "8"]))
        .unwrap();
    assert!(client
        .apply(&Instruction::new(
            "img",
            ["1", "14", "0", "image/webp", "0", "0"]
        ))
        .is_err());
}

#[test]
fn binary_frames_render_the_same_pixels_as_the_text_channel() {
    use guac_display::FlushItem;
    use guac_protocol::BinaryFrame;

    let mut server = ServerDisplay::new(32, 24);
    server.fill_rect(Rect::new(0, 0, 32, 24), [10, 20, 30, 255]);
    server.fill_rect(Rect::new(4, 6, 8, 8), [200, 100, 50, 255]);

    // Text channel reference.
    let mut text_client = Display::default();
    for instruction in {
        let mut s = ServerDisplay::new(32, 24);
        s.fill_rect(Rect::new(0, 0, 32, 24), [10, 20, 30, 255]);
        s.fill_rect(Rect::new(4, 6, 8, 8), [200, 100, 50, 255]);
        s.flush()
    } {
        text_client.apply(&instruction).unwrap();
    }

    // Binary channel: the same bands as frames.
    let mut binary_client = Display::default();
    let mut last_frame: Option<BinaryFrame> = None;
    for item in server.flush_binary() {
        match item {
            FlushItem::Size(w, h) => {
                binary_client
                    .apply(&Instruction::new(
                        "size",
                        ["0".to_string(), w.to_string(), h.to_string()],
                    ))
                    .unwrap();
            }
            FlushItem::Frame(frame) => {
                binary_client.apply_frame(&frame).unwrap();
                last_frame = Some(frame);
            }
            FlushItem::Copy {
                src_x,
                src_y,
                w,
                h,
                dst_x,
                dst_y,
            } => {
                // Control instructions stay textual even for binary clients
                // (same mapping guac-session's flush_display applies).
                binary_client
                    .apply(&Instruction::new(
                        "copy",
                        [
                            "0".to_string(),
                            src_x.to_string(),
                            src_y.to_string(),
                            w.to_string(),
                            h.to_string(),
                            "14".to_string(),
                            "0".to_string(),
                            dst_x.to_string(),
                            dst_y.to_string(),
                        ],
                    ))
                    .unwrap();
            }
        }
    }
    assert_eq!(binary_client.dimensions(), (32, 24));
    assert_eq!(binary_client.pixels(), text_client.pixels());

    // The same band moved past the right edge is rejected, not clipped away.
    let mut bad = last_frame.unwrap();
    bad.x = 30;
    assert!(binary_client.apply_frame(&bad).is_err());
}

#[test]
fn copy_moves_pixels_exactly_like_the_server_memmove() {
    let mut server = ServerDisplay::new(16, 12);
    for y in 0..12u32 {
        server.fill_rect(Rect::new(0, y as i32, 16, 1), [y as u8, 0, 0, 255]);
    }
    let mut client = Display::default();
    for instruction in server.flush() {
        client.apply(&instruction).unwrap();
    }
    // Scroll up by 2 rows: rows 2..11 land at 0..9 (an overlapping memmove).
    server.copy_rect(Rect::new(0, 2, 16, 10), 0, 0);
    let out = server.flush();
    assert!(
        out.iter().any(|i| i.opcode == "copy"),
        "a pure scroll flushes as a copy: {out:?}"
    );
    for instruction in out {
        client.apply(&instruction).unwrap();
    }
    assert_eq!(client.pixels(), server.framebuffer());
    // Row 0 now holds what row 2 held before the move.
    assert_eq!(&client.pixels()[0..4], &[2, 0, 0, 255]);
}

#[test]
fn copy_rejects_out_of_bounds_and_bad_layers() {
    let mut client = Display::default();
    client
        .apply(&Instruction::new("size", ["0", "8", "8"]))
        .unwrap();
    assert!(
        client
            .apply(&Instruction::new(
                "copy",
                ["1", "0", "0", "4", "4", "14", "0", "0", "0"]
            ))
            .is_err(),
        "non-zero source layer"
    );
    assert!(
        client
            .apply(&Instruction::new(
                "copy",
                ["0", "0", "0", "4", "4", "12", "0", "0", "0"]
            ))
            .is_err(),
        "non-OVER channel mask"
    );
    assert!(
        client
            .apply(&Instruction::new(
                "copy",
                ["0", "6", "0", "4", "4", "14", "0", "0", "0"]
            ))
            .is_err(),
        "source out of bounds"
    );
    assert!(
        client
            .apply(&Instruction::new(
                "copy",
                ["0", "0", "0", "4", "4", "14", "0", "6", "0"]
            ))
            .is_err(),
        "destination out of bounds"
    );
    assert!(
        client
            .apply(&Instruction::new(
                "copy",
                ["0", "0", "0", "0", "4", "14", "0", "0", "0"]
            ))
            .is_err(),
        "empty copy"
    );
    assert!(
        client
            .apply(&Instruction::new(
                "copy",
                ["0", "0", "0", "4", "4", "14", "0", "2", "2"]
            ))
            .unwrap(),
        "in-bounds copy applies"
    );
}
