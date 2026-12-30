#![cfg(test)]

use super::*;

#[test]
fn m5p2a_749_remote_shading_keeps_blank_template() {
    for case in ["remote", "row-edge", "col-edge", "row-style", "col-style"] {
        check_frame(case, 0, 0, true);
    }
}
#[test]
fn m5p2a_752_title_keeps_diagonally_adjacent_signature_box() {
    check_frame("offset", 1, 1, false);
}
fn check_frame(label: &str, first_r: u32, first_c: u32, far: bool) {
    let env = TestEnv::new("slim-frame");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut a = SheetApp::new_with_context(&ctx, None);
    let mut frame = CellStyle::default_dark();
    frame.set_all_borders(1, [0, 0, 0]);
    let sid = a.wb.styles.intern(frame);
    let shade = a.wb.styles.intern(CellStyle {
        fill: Some([240, 200, 110]),
        ..CellStyle::default_dark()
    });
    let sh = &mut a.wb.sheets[0];
    if first_r > 0 {
        sh.set(
            0,
            0,
            Cell {
                value: Value::text("Title"),
                formula: None,
            },
        );
    }
    sh.set_style_rect(first_r, first_c, 7, 3, sid);
    sh.rows.set(5, 37.);
    sh.layout_dirty = true;
    if far {
        sh.set_style(4999, 0, shade);
        match label {
            "row-edge" => sh.set_style(64, 0, shade),
            "col-edge" => sh.set_style(0, 16, shade),
            "row-style" => {
                sh.row_styles.set_range(5000, 5000, shade);
            }
            "col-style" => {
                sh.col_styles.set_range(50, 50, shade);
            }
            _ => {}
        }
    }
    let visible = |b: &sheetcore::Workbook| {
        b.styles
            .get(b.sheets[0].style_of(7, 3))
            .border
            .iter()
            .any(|e| !e.is_none())
    };
    let prior = env.path(&format!("before-{label}.xlsx"));
    sheetcore::xlsx::save_atomic(&prior, &a.wb).unwrap();
    a.wb = sheetcore::xlsx::load(&prior).unwrap();
    let initial = visible(&a.wb);
    let analysis = analyze_workbook_with_disk(&a.wb);
    let opts = SlimOptions::default();
    let plan = build_apply_plan_sync(&a.wb, &analysis, &opts, None, None).unwrap();
    let uid = a.doc_uid;
    let epoch = a.workspace.wb_epoch;
    let _summary = a.execute_workbook_slim_tx(plan.intent, uid, epoch).unwrap();
    let path = env.path(&format!("after-{label}.xlsx"));
    sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
    let b = sheetcore::xlsx::load(&path).unwrap();
    assert!(initial);
    assert!(visible(&b) && visible(&a.wb), "lost frame at D8 ({label})");
    assert_eq!(b.sheets[0].rows.size(5), 37.);
    if far {
        assert_eq!(b.sheets[0].style_of(4999, 0), 0);
    }
}
#[test]
fn m5p2a_751_dedup_prediction_only_counts_actionable_copies() {
    for mode in ["mixed", "protected", "floats"] {
        check_media(mode);
    }
}
#[test]
fn m5p2a_753_small_bmp_not_lossily_compressed_by_name_cleanup() {
    check_media("bmp");
}
fn check_media(mode: &str) {
    let env = TestEnv::new("slim-media");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut a = SheetApp::new_with_context(&ctx, None);
    let raw = match mode {
        "bmp" | "bmp-off" => {
            let mut b = std::io::Cursor::new(vec![]);
            image::load_from_memory(&make_gradient_png(40, 40, false))
                .unwrap()
                .into_rgb8()
                .write_to(&mut b, image::ImageFormat::Bmp)
                .unwrap();
            b.into_inner()
        }
        _ => make_gradient_png(144, 122, false),
    };
    let item = env.path(if mode.starts_with("bmp") {
        "pic.bmp"
    } else {
        "pic.png"
    });
    std::fs::write(&item, &raw).unwrap();
    let (prepared, ext, w, h) =
        crate::cell_images::worker::load_and_prepare_image(&item, Some(1440), true).unwrap();
    let value = Picture {
        rect: (0, 2, 4, 5),
        part: format!("xl/media/image1.{ext}"),
        data: Some(Arc::new(prepared.clone())),
        ext: ext.clone(),
        name: "Photo".into(),
        ..Default::default()
    };
    a.wb.sheets[0].pictures.push(value.clone());
    a.wb.sheets[0].pictures_dirty = true;
    let mut opts = SlimOptions::default();
    if mode.starts_with("bmp") {
        a.wb.names
            .push(("DeadName".into(), None, "Sheet1!#REF!".into()));
    }
    if mode == "mixed" {
        a.wb.cell_images.insert(
            "ID_SECOND".into(),
            CellImage {
                data: Arc::new(prepared.clone()),
                ext: ext.clone(),
                alt: "Embedded".into(),
                width: w,
                height: h,
            },
        );
        a.wb.cell_image_catalog.insert("ID_SECOND".into());
        a.wb.sheets[0].set(
            3,
            0,
            Cell {
                formula: Some("=DISPIMG(\"ID_SECOND\",1)".into()),
                value: Value::Empty,
            },
        );
    }
    if matches!(mode, "floats" | "protected") {
        let mut pic = value.clone();
        pic.part = "xl/media/image2.png".into();
        pic.rect = (6, 2, 10, 5);
        pic.name = "Second".into();
        let mut sh = Sheet::new("Other");
        if mode == "protected" {
            sh.protection = Some(SheetProtection::default());
        }
        sh.pictures.push(pic);
        sh.pictures_dirty = true;
        a.wb.sheets.push(sh);
    }
    if matches!(mode, "floats" | "protected" | "mixed") {
        opts.compress_images = false;
        opts.clean_styles = false;
        opts.clean_ghost_ranges = false;
        opts.clean_unreferenced_names = false;
        opts.clean_broken_names = false;
        opts.clean_orphan_cell_images = false;
    }
    let an = analyze_workbook_with_disk(&a.wb);
    let clickable = super::super::has_actionable_selection(&opts, &an);
    let plan = build_apply_plan_sync(&a.wb, &an, &opts, None, None).unwrap();
    let uid = a.doc_uid;
    let epoch = a.workspace.wb_epoch;
    let summary = a.execute_workbook_slim_tx(plan.intent, uid, epoch).unwrap();
    let next = analyze_workbook_with_disk(&a.wb);
    if mode == "bmp" {
        assert_eq!(an.compressible_image_count, 0);
        assert_eq!(summary.images_compressed, 0);
        assert_eq!(
            a.wb.read_picture_bytes(&a.wb.sheets[0].pictures[0])
                .unwrap(),
            raw
        );
        assert_eq!(summary.names_removed, 1);
    } else {
        assert_eq!(
            an.duplicate_media_items,
            usize::from(mode == "floats"),
            "{mode}"
        );
        assert_eq!(
            summary.images_deduplicated,
            if mode == "floats" { 2 } else { 0 },
            "{mode}"
        );
        assert_eq!(clickable, !summary.is_noop(), "{mode}");
        assert_eq!(next.duplicate_media_items, 0);
        if mode == "floats" {
            assert_eq!(
                a.wb.sheets[0].pictures[0].part,
                a.wb.sheets[1].pictures[0].part
            );
        }
    }
}
