#![cfg(test)]
use super::*;
fn qv_invoke(
    b: &mut WorkbookBridge,
    name: &str,
    args: Vec<JsonValue>,
    kw: Vec<(&str, JsonValue)>,
) -> JsonValue {
    let r = b.handle_call(HostRequest {
        name: name.into(),
        args,
        kwargs: kw.into_iter().map(|(k, v)| (k.into(), v)).collect(),
    });
    match r {
        HostResponse::Ok { value } => value,
        HostResponse::RangeData(d) => d.into_json(),
        HostResponse::Err { exc_type, .. } => {
            println!("call={name} refused={exc_type:?}");
            JsonValue::Null
        }
    }
}
fn qv_picture() -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(40, 30, image::Rgba([40, 120, 220, 255]));
    let mut out = std::io::Cursor::new(vec![]);
    img.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

#[test]
fn m5p2d_912_last_row_and_column_keep_positive_picture_extent_after_reopen() {
    let env = crate::test_env::TestEnv::new("m5p2d-912");
    let root = env.path("input");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("image.png"), qv_picture()).unwrap();
    let mounts = crate::ai_sandbox::fs_guard::mount_specs_from_paths(&[root]);
    for fit in ["stretch", "original", "contain"] {
        let ctx = eframe::egui::Context::default();
        let mut a = crate::SheetApp::new_with_context(&ctx, None);
        let mut b = WorkbookBridge::from_workbook(&a.wb, 0, &mounts, None).unwrap();
        for (row, col) in [(1, "XFC"), (1, "XFD"), (1048576, "A"), (1048576, "XFD")] {
            let v = qv_invoke(
                &mut b,
                "wb_insert_image",
                vec![json!(row), json!(col), json!("/input/image.png")],
                vec![("fit", json!(fit))],
            );
            assert!(!v.is_null());
        }
        let committed = b.into_patch().commit_to_app(&mut a).is_ok();
        let path = env.path(&format!("{fit}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
        let loaded = sheetcore::xlsx::load(&path).unwrap();
        assert!(committed);
        for wb in [&a.wb, &loaded] {
            assert_eq!(wb.sheet(0).pictures.len(), 4);
            for pic in &wb.sheet(0).pictures {
                let (r, c, r2, c2) = pic.rect;
                let off = pic.off;

                assert!(
                    c < c2 || off[2] > off[0],
                    "zero width {fit}, {:?}, {off:?}",
                    pic.rect
                );
                assert!(
                    r < r2 || off[3] > off[1],
                    "zero height {fit}, {:?}, {off:?}",
                    pic.rect
                );
                assert!(r2 < 1048576 && c2 < 16384);
            }
        }
    }
}
