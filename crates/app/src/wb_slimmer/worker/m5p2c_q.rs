#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_754_slimming_never_flattens_two_frame_apng() {
    let _env = crate::test_env::TestEnv::new("q-apng");
    fn make_gradient_png(w: u32, h: u32, with_alpha: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if with_alpha {
            let mut raw = vec![0u8; (w * h * 4) as usize];
            for y in 0..h {
                for x in 0..w {
                    let idx = ((y * w + x) * 4) as usize;
                    // 混合梯度 + 确定性噪声以制造较大 PNG 体积
                    let n = ((x.wrapping_mul(73) ^ y.wrapping_mul(151)) & 0xFF) as u8;
                    raw[idx] = ((x * 255 / w.max(1)) as u8).wrapping_add(n / 3);
                    raw[idx + 1] = ((y * 255 / h.max(1)) as u8).wrapping_add(n / 2);
                    raw[idx + 2] = n;
                    raw[idx + 3] = if x < w / 3 { 128 } else { 255 };
                }
            }
            let enc = PngEncoder::new(&mut out);
            enc.write_image(&raw, w, h, ExtendedColorType::Rgba8)
                .expect("encode rgba png");
        } else {
            let mut raw = vec![0u8; (w * h * 3) as usize];
            for y in 0..h {
                for x in 0..w {
                    let idx = ((y * w + x) * 3) as usize;
                    let n = ((x.wrapping_mul(97) ^ y.wrapping_mul(193)) & 0xFF) as u8;
                    raw[idx] = ((x * 255 / w.max(1)) as u8).wrapping_add(n / 4);
                    raw[idx + 1] = ((y * 255 / h.max(1)) as u8).wrapping_add(n / 3);
                    raw[idx + 2] = n;
                }
            }
            let enc = PngEncoder::new(&mut out);
            enc.write_image(&raw, w, h, ExtendedColorType::Rgb8)
                .expect("encode rgb png");
        }
        out
    }
    fn qvslim_animated_png() -> Vec<u8> {
        fn chunk(buf: &mut Vec<u8>, k: &[u8; 4], body: &[u8]) {
            buf.extend_from_slice(&(body.len() as u32).to_be_bytes());
            buf.extend_from_slice(k);
            buf.extend_from_slice(body);
            let mut crc = u32::MAX;
            for v in k.iter().chain(body) {
                crc ^= *v as u32;
                for _ in 0..8 {
                    crc = if crc & 1 != 0 {
                        (crc >> 1) ^ 0xedb88320
                    } else {
                        crc >> 1
                    };
                }
            }
            buf.extend_from_slice(&(!crc).to_be_bytes());
        }
        let w = 128u32;
        let h = 120u32;
        let mut buf = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut seq = 0u32;
        for i in 0..2 {
            let mut raw = image::load_from_memory(&make_gradient_png(w, h, false))
                .unwrap()
                .into_rgba8();
            if i == 1 {
                for p in raw.pixels_mut() {
                    p[2] = 255 - p[2];
                    p[0] = 255 - p[0];
                }
            }
            let mut bytes = vec![];
            PngEncoder::new(&mut bytes)
                .write_image(&raw, w, h, ExtendedColorType::Rgba8)
                .unwrap();
            if i == 0 {
                buf.extend_from_slice(&bytes[8..33]);
                chunk(&mut buf, b"acTL", &[0, 0, 0, 2, 0, 0, 0, 0]);
            }
            let mut control = seq.to_be_bytes().to_vec();
            seq += 1;
            control.extend_from_slice(&w.to_be_bytes());
            control.extend_from_slice(&h.to_be_bytes());
            control.extend_from_slice(&[0u8; 8]);
            control.extend_from_slice(&[0, 1, 0, 2, 0, 0]);
            chunk(&mut buf, b"fcTL", &control);
            let mut j = 33;
            while j + 12 <= bytes.len() {
                let n = u32::from_be_bytes(bytes[j..j + 4].try_into().unwrap()) as usize;
                if &bytes[j + 4..j + 8] == b"IDAT" {
                    let data = &bytes[j + 8..j + 8 + n];
                    if i == 0 {
                        chunk(&mut buf, b"IDAT", data);
                    } else {
                        let mut tmp = seq.to_be_bytes().to_vec();
                        seq += 1;
                        tmp.extend_from_slice(data);
                        chunk(&mut buf, b"fdAT", &tmp);
                    }
                }
                j += n + 12;
            }
        }
        chunk(&mut buf, b"IEND", &[]);
        buf
    }
    use image::AnimationDecoder;
    let frames = |raw: &[u8]| {
        if raw.windows(4).any(|v| v == b"acTL") {
            let items = image::codecs::png::PngDecoder::new(std::io::Cursor::new(raw))
                .unwrap()
                .apng()
                .unwrap()
                .into_frames()
                .collect_frames()
                .unwrap();
            assert_ne!(items[0].buffer(), items[1].buffer());
            items.len()
        } else {
            image::load_from_memory(raw).unwrap();
            1
        }
    };
    let original = qvslim_animated_png();
    assert_eq!(frames(&original), 2);
    assert!(compress_single_image_bytes(&make_gradient_png(128, 120, false), "png", 64, 80).is_some());
    assert!(compress_single_image_bytes(&original, "png", 64, 80).is_none());
    assert!(!is_compressible_image_ext("png", Some(&original)));
    let ctx = eframe::egui::Context::default();
    let mut app = crate::SheetApp::new_with_context(&ctx, None);
    app.doc.collab.auto_share = false;
    let sh = app.wb.sheet_mut(0);
    sh.pictures.push(sheetcore::pic::Picture {
        rect: (0, 2, 4, 5),
        part: "xl/media/image1.png".into(),
        data: Some(std::sync::Arc::new(original.clone())),
        ext: "png".into(),
        name: "Photo".into(),
        ..Default::default()
    });
    sh.pictures_dirty = true;
    let analysis = analyze_workbook_with_disk(&app.wb);
    assert_eq!(analysis.compressible_image_count, 0);
    let plan = build_apply_plan_sync(
        &app.wb,
        &analysis,
        &sheetcore::workbook_slim::SlimOptions::default(),
        None,
        None,
    )
    .unwrap();
    let before = app.undo.depth();
    let summary = app
        .execute_workbook_slim_tx(plan.intent, app.doc_uid, app.workspace.wb_epoch)
        .unwrap();
    assert_eq!(summary.images_compressed, 0);
    assert_eq!(app.undo.depth(), before);
    let path = _env.path("animated.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let back = sheetcore::xlsx::load(&path).unwrap();
    let bytes = back.read_picture_bytes(&back.sheet(0).pictures[0]).unwrap();
    assert_eq!(bytes, original);
    assert_eq!(frames(&bytes), 2);
    assert_eq!(analyze_workbook_with_disk(&back).compressible_image_count, 0);
}
