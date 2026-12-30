#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_893_mounted_portrait_scales_and_exports_in_display_orientation() {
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
    let env = crate::test_env::TestEnv::new("qv-pic-rotate");
    let root = env.path("input");
    let out = env.path("out");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&out).unwrap();
    let mounts = crate::ai_sandbox::fs_guard::mount_specs_from_paths(&[root.clone()]);
    for o in [1, 6] {
        let bytes = crate::image_cache::make_exif_jpeg_for_test(40, 20, o);
        std::fs::write(root.join("portrait.jpg"), &bytes).unwrap();
        for cap in [16, 1200] {
            let mut b = WorkbookBridge::from_workbook(
                &Workbook::new_blank(),
                0,
                &mounts,
                Some(OutputDirSpec::new(out.clone())),
            )
            .unwrap();
            let file = format!("image-{o}-{cap}.png");
            let v = qv_invoke(
                &mut b,
                "wb_insert_image",
                vec![json!(1), json!("A"), json!("/input/portrait.jpg")],
                vec![("fit", json!("contain")), ("max_dim_px", json!(cap))],
            );
            let e = qv_invoke(
                &mut b,
                "export_sheet_image",
                vec![json!(file), json!("A1")],
                vec![],
            );
            let pic = &b.pictures[&0][0];
            let payload = pic.picture.data.as_ref().unwrap();
            let raster = std::fs::read(out.join(&file)).unwrap();
            assert!(!v.is_null() && !e.is_null());
            let expected = match (o, cap) {
                (1, 16) => (16, 8),
                (1, _) => (40, 20),
                (_, 16) => (8, 16),
                _ => (20, 40),
            };
            assert_eq!(crate::image_cache::oriented_dimensions(payload), Some(expected));
            assert_eq!(crate::image_cache::oriented_dimensions(&raster), Some(expected));
            let pixels = image::load_from_memory(&raster).unwrap().to_rgb8();
            let x = pixels.width() * if o == 6 { 3 } else { 1 } / 4;
            let [red, _, blue] = pixels.get_pixel(x, pixels.height() / 4).0;
            assert!(red > blue);
            if cap == 1200 {
                assert_eq!(payload.as_slice(), bytes.as_slice());
            }
        }
    }
}
