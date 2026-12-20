use super::*;
use sheetcore::model::{Cell, Value};
use sheetcore::xlinks::{BookFilter, ExternalBook};

#[test]
fn open_link_repoint_same_named_workbooks_and_close_bound_source() {
    let env = crate::test_env::TestEnv::new("xlink-same-name");
    let mut app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    let first = env.path("a").join("data.xlsx");
    let second = env.path("b").join("data.xlsx");
    app.wb.path = Some(first.clone());
    app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(11.0), formula: None });
    app.open_in_new_tab(PathBuf::new());
    app.wb.path = Some(second.clone());
    app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(22.0), formula: None });
    app.open_in_new_tab(PathBuf::new());
    app.wb.path = Some(env.path("summary.xlsx"));
    let (target, abs) = xlink_file_targets(app.wb.path.as_deref(), &first).unwrap();
    app.wb.links.push(ExternalBook { index: 1, target, abs: Some(abs), ..Default::default() });
    let filters = [BookFilter { any_ref: true, fallback_all: true, ..Default::default() }];
    assert_eq!(sync_xlinks_from_open_tabs_inline_with_filters(&mut app, &filters).len(), 1);
    assert_eq!(app.wb.links[0].cache[&(0, 0, 0)], Value::Number(11.0));
    let (target, abs) = xlink_file_targets(app.wb.path.as_deref(), &second).unwrap();
    app.wb.links[0].target = target;
    app.wb.links[0].abs = Some(abs);
    assert_eq!(sync_xlinks_from_open_tabs_inline_with_filters(&mut app, &filters).len(), 1);
    assert_eq!(app.wb.links[0].cache[&(0, 0, 0)], Value::Number(22.0));
    assert!(sync_xlinks_from_open_tabs_inline_with_filters(&mut app, &filters).is_empty());
    let key = (app.doc_uid, 1);
    assert!(app.app.xlink_tab_gens.contains_key(&key));
    app.force_close_tab(1);
    assert!(!app.app.xlink_tab_gens.contains_key(&key));
    assert!(sync_xlinks_from_open_tabs_inline_with_filters(&mut app, &filters).is_empty());
    assert_eq!(app.wb.links[0].cache[&(0, 0, 0)], Value::Number(22.0));
}

#[test]
fn xlink_file_targets_emits_ooxml_iri_and_sync_preserves_imported_wps_target() {
    let env = crate::test_env::TestEnv::new("xlink-unicode-iri-preserve");
    let src_dir = env.path("居家").join("直销货柜");
    let rpt_dir = env.path("报表");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::create_dir_all(&rpt_dir).unwrap();

    let src_path = src_dir.join("货柜跟踪表.xlsx");
    let rpt_path = rpt_dir.join("应收账款明细.xlsx");
    let sub_src = rpt_dir.join("子目录").join("预算 100%20#1.xlsx");

    // 1. Cross-directory Chinese path emits raw UTF-8 IRI (no %E5/%E8 mojibake for WPS/Excel).
    let (target, abs) = xlink_file_targets(Some(&rpt_path), &src_path).unwrap();
    assert!(target.starts_with("file:///"), "target={target}");
    assert!(target.contains("居家/直销货柜/货柜跟踪表.xlsx"), "target={target}");
    assert!(!target.contains("%E5") && !target.contains("%E8"), "target={target}");
    assert_eq!(target, abs);

    // 2. Relative subdirectory path keeps raw UTF-8 Chinese and escapes ASCII space/%/#.
    let (rel_target, rel_abs) = xlink_file_targets(Some(&rpt_path), &sub_src).unwrap();
    assert_eq!(rel_target, "子目录/预算%20100%2520%231.xlsx");
    assert!(rel_abs.ends_with("/子目录/预算%20100%2520%231.xlsx"), "rel_abs={rel_abs}");

    // 3. Imported WPS link (with existing part & relative target, abs=None) must NOT have its
    //    target clobbered when syncing against the live open source tab, and must resolve %20/#/% too.
    let mut app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.wb.path = Some(src_path.clone());
    app.wb.sheets[0].name = "货柜跟踪表".into();
    app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(70344.0), formula: None });
    app.open_in_new_tab(PathBuf::new());
    app.wb.path = Some(sub_src.clone());
    app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(888.0), formula: None });
    app.open_in_new_tab(PathBuf::new());
    app.wb.path = Some(rpt_path.clone());

    let wps_imported_target = r"..\居家\直销货柜\货柜跟踪表.xlsx".to_string();
    app.wb.links.push(ExternalBook {
        index: 1,
        part: "xl/externalLinks/externalLink1.xml".into(),
        target: wps_imported_target.clone(),
        abs: None,
        sheets: vec!["货柜跟踪表".into()],
        ..Default::default()
    });
    app.wb.links.push(ExternalBook {
        index: 2,
        part: "xl/externalLinks/externalLink2.xml".into(),
        target: rel_target.clone(),
        abs: None,
        sheets: vec!["Sheet1".into()],
        ..Default::default()
    });

    let filters = [
        BookFilter { any_ref: true, fallback_all: true, ..Default::default() },
        BookFilter { any_ref: true, fallback_all: true, ..Default::default() },
    ];
    let changed = sync_xlinks_from_open_tabs_inline_with_filters(&mut app, &filters);
    assert_eq!(changed.len(), 2, "both open Chinese/special-char tabs must sync: {changed:?}");
    assert_eq!(app.wb.links[0].cache[&(0, 0, 0)], Value::Number(70344.0));
    assert_eq!(app.wb.links[1].cache[&(0, 0, 0)], Value::Number(888.0));
    assert_eq!(
        app.wb.links[0].target, wps_imported_target,
        "imported WPS relative target must not be overwritten by open-tab sync"
    );
    assert_eq!(app.wb.links[0].abs.as_deref(), Some(abs.as_str()));
    assert_eq!(app.wb.links[1].target, rel_target);
}
