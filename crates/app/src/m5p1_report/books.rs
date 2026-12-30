#![cfg(test)]
use super::*;
use sheetcore::consolidate::ConsFn;

#[test]
fn m5p1_841_a_csv_with_an_awkward_file_name_can_be_saved_and_reopened() {
    let env = TestEnv::new("m5p1-841-csv-name");
    let ctx = egui::Context::default();
    let cut = format!("{}'季度", "a".repeat(30));
    for (i, (stem, want)) in [
        ("book [2]", None),
        ("'year'", Some("year")),
        ("'year", Some("year")),
        ("year'", Some("year")),
        ("[report]", None),
        (cut.as_str(), Some(&cut[..30])),
        ("Year's Expenses", Some("Year's Expenses")),
        ("二〇二六年度", Some("二〇二六年度")),
    ]
    .into_iter()
    .enumerate()
    {
        let source = env.path(&format!("{stem}.csv"));
        std::fs::write(&source, "item,Amount\nabc,123\n").unwrap();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.autosave = false;
        app.app.prefs.autorecover = false;
        app.doc.collab.auto_share = false;
        crate::doc_io::open::open_any(&mut *app, source);
        let mut dlg = app.dialogs.data.csv_dlg.take().expect("导入选项");
        dlg.wait_preview();
        app.confirm_csv(dlg);
        app.finish_csv_probe();
        assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(123.0), "{stem}: {}", app.status);

        let saved = env.path(&format!("saved{i}.xlsx"));
        sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
        let back = sheetcore::xlsx::load(&saved).unwrap();
        assert_eq!(back.sheet(0).value(1, 1), Value::Number(123.0), "{stem}");

        let xml = part(&saved, "xl/workbook.xml");
        let name = xml.split_once("<sheet ").unwrap().1.split_once("name=\"").unwrap().1;
        let name = name.split_once('"').unwrap().0.replace("&apos;", "'").replace("&#39;", "'");
        assert!(!name.contains(['[', ']', ':', '*', '?', '/', '\\']), "{stem} -> {name}");
        assert!(!name.starts_with('\'') && !name.ends_with('\''), "{stem} -> {name}");
        assert!((1..=31).contains(&name.encode_utf16().count()), "{stem} -> {name}");
        if let Some(want) = want {
            assert_eq!(name, want);
        }
    }
}

/// 八个非线性样本，各档置信度的中心值相同，区间随档位变宽。
#[test]
fn m5p1_1109_the_forecast_sheet_shows_the_interval_it_names() {
    let _env = TestEnv::new("m5p1-1109-forecast");
    let ctx = egui::Context::default();
    let mut last: Option<(f64, f64)> = None;
    for level in [50, 80, 89, 90, 95, 98, 99] {
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.doc.collab.auto_share = false;
        for (r, y) in [1.0, 4.0, 2.0, 7.0, 3.0, 4.0, 11.0, 6.0].into_iter().enumerate() {
            app.wb.sheet_mut(0).set(r as u32, 0, number(y));
        }
        app.forecast_run_opts("A1:A8", 6, 0, level).unwrap();
        let sheet = app.wb.sheets.last().unwrap();
        assert_eq!(sheet.value(0, 4), Value::Text(format!("{level}%置信下界").into()));
        assert_eq!(sheet.value(0, 5), Value::Text(format!("{level}%置信上界").into()));
        let at = |c| match sheet.value(9, c) {
            Value::Number(n) => n,
            other => panic!("{level}% 第 {c} 列：{other:?}"),
        };
        let (center, low, high) = (at(3), at(4), at(5));
        assert!((high - center - (center - low)).abs() < 1e-9);
        if let Some((old_center, old_width)) = last {
            assert!((center - old_center).abs() < 1e-9, "中心值不随置信度变化");
            assert!(high - low > old_width + 1e-6, "{level}%: {} <= {old_width}", high - low);
        }
        last = Some((center, high - low));
    }
}

/// 目标表 B2=7100、B3=900、D2=SUM(B2:B3)，来源表 B2=40。
fn ledger(env: &TestEnv, ctx: &egui::Context) -> Box<SheetApp> {
    let path = env.path("ledger.xlsx");
    let text = |s: &str| Cell { value: Value::Text(s.into()), formula: None };
    let mut wb = Workbook::new_blank();
    let sheet = wb.sheet_mut(0);
    sheet.set(1, 1, number(7100.0));
    sheet.set(2, 1, number(900.0));
    sheet.set(1, 3, Cell { value: Value::Empty, formula: Some("SUM(B2:B3)".into()) });
    let mut other = sheetcore::Sheet::new("Other");
    other.set(0, 1, text("金额"));
    other.set(1, 0, text("甲"));
    other.set(1, 1, number(40.0));
    wb.sheets.push(other);
    sheetcore::formula::recalc_all_force(&mut wb);
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    open(&path, ctx)
}

#[test]
fn m5p1_1341_consolidated_values_start_at_the_cell_the_dialog_names() {
    let env = TestEnv::new("m5p1-1341-consolidate");
    let ctx = egui::Context::default();
    for (range, top, side, first) in [
        ("Other!B2:B2", false, false, (0, 0)),
        ("Other!B1:B2", true, false, (1, 0)),
        ("Other!A2:B2", false, true, (0, 1)),
        ("Other!A1:B2", true, true, (1, 1)),
    ] {
        let mut app = ledger(&env, &ctx);
        app.sel = (0, 0);
        app.sel_end = app.sel;
        app.consolidate_run(range, ConsFn::Sum, top, side).unwrap();
        let sheet = app.wb.sheet(0);
        assert_eq!(sheet.value(first.0, first.1), Value::Number(40.0), "{range}: {}", app.status);
        if first != (1, 1) {
            assert_eq!(sheet.value(1, 1), Value::Number(7100.0), "{range} 不碰 B2");
        }
        let back = save(&mut app);
        let mut fresh = back.clone();
        sheetcore::formula::recalc_all_force(&mut fresh);
        let total = if first == (1, 1) { 940.0 } else { 8000.0 };
        for wb in [&app.wb, &back, &fresh] {
            assert_eq!(wb.sheet(0).value(1, 3), Value::Number(total), "{range}");
        }
        assert!(app.apply_undo(false));
        let back = save(&mut app);
        assert_eq!(back.sheet(0).value(1, 1), Value::Number(7100.0));
        assert_eq!(back.sheet(0).value(1, 3), Value::Number(8000.0));
        assert_eq!(back.sheet(0).value(0, 0), Value::Empty);
    }
    // 最后一格也能放下不带标签的结果。
    let mut app = ledger(&env, &ctx);
    app.sel = (0, sheetcore::sync::MAX_COLS - 1);
    app.sel_end = app.sel;
    app.consolidate_run("Other!B2:B2", ConsFn::Sum, false, false).unwrap();
    assert_eq!(app.wb.sheet(0).value(0, sheetcore::sync::MAX_COLS - 1), Value::Number(40.0));
}

/// 图片的说明和链接写在绘图部件里，画布上裁剪、旋转后保存都不能丢。
#[test]
fn m5p1_1391_turning_a_linked_picture_on_the_canvas_keeps_its_note_and_link() {
    const PNG: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2,
        0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 8, 215, 99, 248, 207, 192, 0, 0,
        3, 1, 1, 0, 24, 221, 141, 176, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    let env = TestEnv::new("m5p1-1391-canvas");
    let ctx = egui::Context::default();
    let path = env.path("linked.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).pictures.push(sheetcore::pic::Picture {
        name: "合成图片".into(),
        rect: (10, 4, 14, 7),
        part: sheetcore::pic_write::memory_part(PNG, "png"),
        data: Some(std::sync::Arc::new(PNG.to_vec())),
        ext: "png".into(),
        ..Default::default()
    });
    wb.sheet_mut(0).pictures_dirty = true;
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    sheetcore::patch::rewrite_zip(&path, |name, body| {
        let text = |body: Vec<u8>| String::from_utf8(body).unwrap();
        match name {
            "xl/drawings/drawing1.xml" => {
                let xml = text(body);
                let start = xml.find("<xdr:cNvPr ").unwrap();
                let end = start + xml[start..].find("/>").unwrap();
                format!(
                    "{} descr=\"Maker Note\"><a:hlinkClick r:id=\"rIdLink\"/></xdr:cNvPr>{}",
                    &xml[..end],
                    &xml[end + 2..]
                )
                .into_bytes()
            }
            "xl/drawings/_rels/drawing1.xml.rels" => text(body)
                .replace(
                    "</Relationships>",
                    "<Relationship Id=\"rIdLink\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink\" Target=\"#Sheet1!A2\"/></Relationships>",
                )
                .into_bytes(),
            _ => body,
        }
    })
    .unwrap();
    let check = |what: &str| {
        let xml = part(&path, "xl/drawings/drawing1.xml");
        assert!(xml.contains("descr=\"Maker Note\""), "{what}: {xml}");
        assert!(xml.contains("<a:hlinkClick r:id=\"rIdLink\"/>"), "{what}: {xml}");
        let rels = part(&path, "xl/drawings/_rels/drawing1.xml.rels");
        assert!(rels.contains("Target=\"#Sheet1!A2\""), "{what}: {rels}");
    };
    check("原件");

    let mut app = open(&path, &ctx);
    app.pic_rotate_90(0);
    let back = save(&mut app);
    assert_eq!(back.sheet(0).pictures[0].rot_deg, 90.0);
    check("旋转");

    let before = app.wb.sheet(0).pictures.clone();
    app.wb.sheet_mut(0).pictures[0].crop = [0.1, 0.0, 0.0, 0.0];
    app.pic_commit("裁剪与旋转图片", before);
    let back = save(&mut app);
    assert!((back.sheet(0).pictures[0].crop[0] - 0.1).abs() < 1e-4);
    check("裁剪");

    assert!(app.apply_undo(false));
    assert!(app.apply_undo(false));
    let back = save(&mut app);
    assert_eq!((back.sheet(0).pictures[0].rot_deg, back.sheet(0).pictures[0].crop), (0.0, [0.0; 4]));
    check("撤销后再保存");
}
