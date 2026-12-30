#![cfg(test)]
use super::*;
fn report(name: &str) -> Vec<u8> {
    let mut d = sheetcore::pdf::Doc::new(
        sheetcore::pdf::Font::parse_static(include_bytes!(
            "../../../../../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf"
        ))
        .unwrap(),
    );
    d.add_page(595., 842.);
    for y in [760., 740., 720.] {
        d.page_mut().line(50., y, 350., y, 0.8, [80; 3]);
    }
    for x in [50., 190., 350.] {
        d.page_mut().line(x, 720., x, 760., 0.8, [80; 3]);
    }
    for (x, y, t) in [
        (60., 745., "部门"),
        (210., 745., "金额"),
        (60., 725., name),
        (210., 725., "150"),
    ] {
        d.draw_text_auto(x, y, 10., t, [0; 3], false, false, 0., 1.);
    }
    let f = std::env::temp_dir().join("k-department.pdf");
    d.write(&f).unwrap();
    std::fs::read(f).unwrap()
}

#[test]
fn m5p2a_1387_import_job_preserves_the_six_character_department_in_preview() {
    let _iso = crate::test_env::TestEnv::new("k1387");
    let w = Workbook::new_blank();
    let v = SplitView {
        book: &w,
        room: false,
        recalc: false,
    };
    for (name, smart) in [
        ("财务管理部", true),
        ("财务管理中心", false),
        ("财务管理中心", true),
    ] {
        let mut p = panel(report(name));
        p.options.smart_typing = smart;
        p.settle(&v);
        assert_eq!(
            p.preview_result().unwrap().as_ref().unwrap().preview_rows[1][0],
            name
        );
        assert!(p.blocker(&v).is_ok());
        p.start(&v).unwrap();
        let PdfImportOutput::Sheets { sheets, .. } = p.wait_exec().unwrap() else {
            panic!("未得到表格")
        };
        assert_eq!(sheets[0].value(1, 0), sheetcore::Value::text(name));
    }
}
