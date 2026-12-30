#![cfg(test)]

use super::*;
#[test]
fn m5p2a_1564_single_export_bytes_follow_the_destination() {
    let env = crate::test_env::TestEnv::new("single-gif-bmp");
    let jpeg = crate::image_cache::make_exif_jpeg_for_test(96, 48, 1);
    let png = env.path("one.png");
    save_single_image_to_path(&jpeg, "jpg", &png).unwrap();
    for (from, bytes) in [("jpg", jpeg), ("png", std::fs::read(png).unwrap())] {
        for to in ["gif", "bmp"] {
            let f = env.path(&format!("{from}.{to}"));
            save_single_image_to_path(&bytes, from, &f).unwrap();
            let b = std::fs::read(f).unwrap();
            let wanted = image::ImageFormat::from_extension(to).unwrap();
            assert_eq!(image::guess_format(&b).unwrap(), wanted);
            assert_eq!(
                image::load_from_memory_with_format(&b, wanted)
                    .unwrap()
                    .width(),
                96
            );
        }
    }
}
#[test]
fn m5p2a_1358_svg_roundtrip_keeps_extension_and_bytes() {
    use sheetcore::{
        image_batch::{ExportOptions, plan_image_export},
        pic::Picture,
    };
    let env = crate::test_env::TestEnv::new("svg-original");
    let svg=br#"<svg xmlns="http://www.w3.org/2000/svg" width="70" height="30"><rect width="60" height="20" fill="red"/></svg>"#;
    let mut w = sheetcore::Workbook::new_blank();
    let sh = w.sheet_mut(0);
    sh.set(0, 0, sheetcore::wps_data::text_cell("row"));
    sh.pictures.push(Picture {
        rect: (1, 0, 3, 2),
        ext: "svg".into(),
        data: Some(std::sync::Arc::new(svg.to_vec())),
        ..Default::default()
    });
    sh.pictures_dirty = true;
    let src = env.path("with-vector.xlsx");
    sheetcore::xlsx::save_atomic(&src, &w).unwrap();
    let w = sheetcore::xlsx::load(&src).unwrap();
    let opts = ExportOptions {
        output_dir: env.path("export"),
        ..Default::default()
    };
    let plan = plan_image_export(&w, 0, &[], &Default::default(), &opts);
    let path = opts.output_dir.join(&plan.items[0].file_name);
    let report = worker::spawn_export_run_job(&w, plan, opts).wait().unwrap();
    assert_eq!(report.exported_count, 1);
    assert_eq!(std::fs::read(&path).unwrap(), svg);
    assert_eq!(path.extension().unwrap(), "svg");
    let mut unknown = sheetcore::Workbook::new_blank();
    unknown.sheet_mut(0).pictures.push(Picture {
        rect: (1, 0, 3, 2),
        ext: "unknown".into(),
        data: Some(std::sync::Arc::new(vec![0, 1])),
        ..Default::default()
    });
    let opts = ExportOptions {
        output_dir: env.path("unrecognized"),
        ..Default::default()
    };
    let plan = plan_image_export(&unknown, 0, &[], &Default::default(), &opts);
    let dest = opts.output_dir.join(&plan.items[0].file_name);
    let report = worker::spawn_export_run_job(&unknown, plan, opts).wait().unwrap();
    assert_eq!(report.exported_count, 0);
    assert!(!dest.exists());
}
