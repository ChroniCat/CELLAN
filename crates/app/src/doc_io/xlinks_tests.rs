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
    assert_eq!(sync_xlinks_from_open_tabs_inline_with_filters(&mut *app, &filters).len(), 1);
    assert_eq!(app.wb.links[0].cache[&(0, 0, 0)], Value::Number(11.0));
    let (target, abs) = xlink_file_targets(app.wb.path.as_deref(), &second).unwrap();
    app.wb.links[0].target = target;
    app.wb.links[0].abs = Some(abs);
    assert_eq!(sync_xlinks_from_open_tabs_inline_with_filters(&mut *app, &filters).len(), 1);
    assert_eq!(app.wb.links[0].cache[&(0, 0, 0)], Value::Number(22.0));
    assert!(sync_xlinks_from_open_tabs_inline_with_filters(&mut *app, &filters).is_empty());
    let key = (app.doc_uid, 1);
    assert!(app.app.xlink_tab_gens.contains_key(&key));
    app.force_close_tab(1);
    assert!(!app.app.xlink_tab_gens.contains_key(&key));
    assert!(sync_xlinks_from_open_tabs_inline_with_filters(&mut *app, &filters).is_empty());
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
    let changed = sync_xlinks_from_open_tabs_inline_with_filters(&mut *app, &filters);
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

#[cfg(test)]
fn drain_silent_recalc(app: &mut crate::SheetApp) {
    let egui_ctx = egui::Context::default();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        crate::recalc_sched::start_silent_recalc(app, &egui_ctx);
        crate::recalc_sched::poll_silent_recalc(app);
        if app.doc.calc.bg_recalc_rx.is_none() && !app.tasks.needs_full {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for background recalc (needs_full={}, rx_some={})",
            app.tasks.needs_full,
            app.doc.calc.bg_recalc_rx.is_some()
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[cfg(test)]
fn setup_container_tracking_tabs(
    env: &crate::test_env::TestEnv,
    src_file: &str,
    encoded_target: bool,
) -> (Box<crate::SheetApp>, PathBuf, PathBuf) {
    let mut app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;

    let src_path = env.path(src_file);
    let rep_path = env.path("报表.xlsx");

    // Tab 0: source workbook (`货柜追踪`) with keys in col C (2) and values in col T (19)
    app.wb.path = Some(src_path.clone());
    let src_uid = app.doc_uid;
    app.wb.sheets[0].name = "货柜追踪".into();
    app.wb.sheets[0].set(0, 2, Cell { value: Value::Text("单号".into()), formula: None });
    app.wb.sheets[0].set(0, 19, Cell { value: Value::Text("状态".into()), formula: None });
    app.wb.sheets[0].set(3, 2, Cell { value: Value::Text("CNT-001".into()), formula: None });
    app.wb.sheets[0].set(3, 19, Cell { value: Value::Text("已放行".into()), formula: None });
    app.wb.sheets[0].set(4, 2, Cell { value: Value::Text("CNT-002".into()), formula: None });
    app.wb.sheets[0].set(4, 19, Cell { value: Value::Text("在途".into()), formula: None });

    // Tab 1: dependent report workbook referencing Tab 0
    app.open_in_new_tab(PathBuf::new());
    app.wb.path = Some(rep_path.clone());
    let (target, abs) = if encoded_target {
        let enc: String = src_file
            .as_bytes()
            .iter()
            .map(|&b| {
                if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_') {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        (enc, None)
    } else {
        let (t, a) = xlink_file_targets(Some(&rep_path), &src_path).unwrap();
        (t, Some(a))
    };
    app.wb.links.push(ExternalBook {
        index: 1,
        target,
        abs,
        sheets: vec!["货柜追踪".into()],
        ..Default::default()
    });
    app.wb.sheets[0].set(3, 2, Cell { value: Value::Text("CNT-001".into()), formula: None });
    app.wb.sheets[0].set(4, 2, Cell { value: Value::Text("CNT-002".into()), formula: None });
    app.wb.sheets[0].set(
        3,
        3,
        Cell {
            value: Value::Empty,
            formula: Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)".into()),
        },
    );
    app.wb.sheets[0].set(
        3,
        4,
        Cell {
            value: Value::Empty,
            formula: Some(
                format!(
                    "=XLOOKUP(C4,[{src_file}]货柜追踪!$C:$C,[{src_file}]货柜追踪!$T:$T)"
                )
                .into(),
            ),
        },
    );
    app.sel = (3, 3);
    app.sel_end = (14, 3);
    crate::fill_ops::fill_down(&mut *app);

    let _ = sync_xlinks_from_open_tabs(&mut *app, None);
    assert_eq!(
        app.app.xlink_tab_uids.get(&(app.doc_uid, 1)).copied(),
        Some(src_uid),
        "open-tab link sync must bind link [1] to Tab 0"
    );
    crate::recalc_sched::request_silent_bg_recalc(&mut *app);
    drain_silent_recalc(&mut app);
    assert_eq!(app.wb.sheets[0].value(3, 3), Value::Text("已放行".into()));
    assert_eq!(app.wb.sheets[0].value(4, 3), Value::Text("在途".into()));
    assert_eq!(app.wb.sheets[0].value(3, 4), Value::Text("已放行".into()));
    app.wb.dirty = false;
    (app, src_path, rep_path)
}

#[test]
fn cross_book_insert_col_updates_xlookup_shared_formulas_recalcs_and_roundtrips_xlsx() {
    use sheetcore::structural::Structural;
    use sheetcore::transform::CoordTransform;
    use sheetcore::tx::TxIntent;

    let env = crate::test_env::TestEnv::new("xlink-insert-col-xlookup");
    let src_file = "货柜追踪_20261218_2217.xlsx";
    let (mut app, _src_path, rep_path) = setup_container_tracking_tabs(&env, src_file, false);

    // Switch to Tab 0 (source) and insert 1 column at col F (index 5), pushing T -> U.
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    app.execute_local_tx(
        TxIntent::Transform(CoordTransform::from_structural(
            0,
            &Structural::InsertCols { at: 5, n: 1 },
        )),
        Some("插入列".into()),
        (0, 0, 5),
    )
    .expect("insert col in source workbook");
    assert_eq!(app.wb.sheets[0].value(3, 20), Value::Text("已放行".into()));

    // Switch back to Tab 1 (report): formulas must have shifted to `$U:$U` and values must still resolve!
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert!(app.wb.dirty, "dependent workbook must be marked dirty after ref propagation");
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$U:$U)")
    );
    assert_eq!(
        app.wb.sheets[0].formula_of(4, 3).as_deref(),
        Some("=XLOOKUP(C5,[1]货柜追踪!$C:$C,[1]货柜追踪!$U:$U)")
    );
    assert_eq!(
        app.wb.sheets[0].formula_of(14, 3).as_deref(),
        Some("=XLOOKUP(C15,[1]货柜追踪!$C:$C,[1]货柜追踪!$U:$U)")
    );
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 4).as_deref(),
        Some(format!("=XLOOKUP(C4,[{src_file}]货柜追踪!$C:$C,[{src_file}]货柜追踪!$U:$U)").as_str())
    );
    assert_eq!(app.wb.sheets[0].value(3, 3), Value::Text("已放行".into()));
    assert_eq!(app.wb.sheets[0].value(4, 3), Value::Text("在途".into()));
    assert_eq!(app.wb.sheets[0].value(3, 4), Value::Text("已放行".into()));

    // Mutate col U in source workbook -> report picks up new value from col U immediately on switch.
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    app.wb.sheets[0].set(3, 20, Cell { value: Value::Text("已提柜".into()), formula: None });
    app.doc_gen = app.doc_gen.wrapping_add(1);
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(app.wb.sheets[0].value(3, 3), Value::Text("已提柜".into()));

    // Roundtrip dependent report through `.xlsx` on disk.
    sheetcore::xlsx::save(&rep_path, &app.wb).expect("save report xlsx");
    let reopened = sheetcore::xlsx::load(&rep_path).expect("reopen report xlsx");
    assert_eq!(
        reopened.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$U:$U)")
    );
    assert_eq!(
        reopened.sheets[0].formula_of(14, 3).as_deref(),
        Some("=XLOOKUP(C15,[1]货柜追踪!$C:$C,[1]货柜追踪!$U:$U)")
    );
    assert_eq!(reopened.sheets[0].value(3, 3), Value::Text("已提柜".into()));
}

#[test]
fn cross_book_undo_redo_including_destructive_delete_and_cas_preservation() {
    use sheetcore::formula::ErrKind;
    use sheetcore::structural::Structural;
    use sheetcore::transform::CoordTransform;
    use sheetcore::tx::TxIntent;

    let env = crate::test_env::TestEnv::new("xlink-undo-redo-cas");
    let (mut app, _, _) = setup_container_tracking_tabs(&env, "货柜追踪.xlsx", false);

    // 1. Insert col in Tab 0 -> Undo -> Redo
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    app.execute_local_tx(
        TxIntent::Transform(CoordTransform::from_structural(
            0,
            &Structural::InsertCols { at: 5, n: 1 },
        )),
        Some("插入列".into()),
        (0, 0, 5),
    )
    .expect("insert col");
    assert!(crate::structural_ops::apply_undo(&mut *app, false));
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)")
    );
    assert_eq!(app.wb.sheets[0].value(3, 3), Value::Text("已放行".into()));

    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    assert!(crate::structural_ops::apply_undo(&mut *app, true));
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$U:$U)")
    );
    assert_eq!(app.wb.sheets[0].value(3, 3), Value::Text("已放行".into()));

    // 2. Destructive DeleteCols on col U (index 20) -> `#REF!` recalculates on switch -> Undo restores `$U:$U`!
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    app.execute_local_tx(
        TxIntent::Transform(CoordTransform::from_structural(
            0,
            &Structural::DeleteCols { at: 20, n: 1 },
        )),
        Some("删除列".into()),
        (0, 0, 20),
    )
    .expect("delete col U");
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!#REF!)")
    );
    assert_eq!(app.wb.sheets[0].value(3, 3), Value::Error(ErrKind::Ref));

    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    assert!(crate::structural_ops::apply_undo(&mut *app, false));
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$U:$U)")
    );
    assert_eq!(app.wb.sheets[0].value(3, 3), Value::Text("已放行".into()));

    // 3. Independent edit in dependent workbook (A1 = 777 & D4 manually changed) survives source Undo (CAS).
    app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(777.0), formula: None });
    app.wb.sheets[0].set(
        3,
        3,
        Cell {
            value: Value::Empty,
            formula: Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$Z:$Z)".into()),
        },
    );
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    assert!(crate::structural_ops::apply_undo(&mut *app, false));
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(777.0));
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$Z:$Z)")
    );
    assert_eq!(
        app.wb.sheets[0].formula_of(4, 3).as_deref(),
        Some("=XLOOKUP(C5,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)")
    );
    assert_eq!(app.wb.sheets[0].value(4, 3), Value::Text("在途".into()));
}

#[test]
fn cross_book_sheet_rename_delete_permute_move_percent_encoded_and_tab_close_cleanup() {
    use sheetcore::refs::Axis;
    use sheetcore::transform::CoordTransform;
    use sheetcore::tx::{SheetTabIntent, TxIntent};

    let env = crate::test_env::TestEnv::new("xlink-sheet-permute-move-cleanup");
    // Use percent-encoded Chinese relative `target` with `abs = None` to exercise lexical percent-decoding!
    let (mut app, _, _) = setup_container_tracking_tabs(&env, "货柜追踪.xlsx", true);
    // Add single-cell external formula for drag-move verification
    app.wb.sheets[0].set(
        5,
        3,
        Cell {
            value: Value::Empty,
            formula: Some("=[1]货柜追踪!$T$4".into()),
        },
    );

    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    // 1. Sheet rename with space -> auto-quoted qualifier + `link.sheets` sync + Undo
    app.execute_local_tx(
        TxIntent::SheetTab(SheetTabIntent::Rename {
            index: 0,
            name: "货柜 明细".into(),
        }),
        Some("重命名工作表".into()),
        (0, 0, 0),
    )
    .expect("rename source sheet");
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(app.wb.links[0].sheets, vec!["货柜 明细".to_string()]);
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,'[1]货柜 明细'!$C:$C,'[1]货柜 明细'!$T:$T)")
    );
    assert_eq!(app.wb.sheets[0].value(3, 3), Value::Text("已放行".into()));

    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    assert!(crate::structural_ops::apply_undo(&mut *app, false));
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(app.wb.links[0].sheets, vec!["货柜追踪".to_string()]);
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)")
    );

    // 2. AxisPermute (drag column T -> column F) + Undo
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    app.execute_local_tx(
        TxIntent::Transform(
            CoordTransform::from_axis_permute(0, Axis::Col, 19, 1, 5).expect("permute"),
        ),
        Some("移动列".into()),
        (0, 0, 5),
    )
    .expect("permute col");
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$F:$F)")
    );
    assert_eq!(app.wb.sheets[0].value(3, 3), Value::Text("已放行".into()));
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    assert!(crate::structural_ops::apply_undo(&mut *app, false));

    // 3. Drag-move single cell T4 -> U6 via `fill_ops::move_selection_with_history` + Undo
    app.sel = (3, 19);
    app.sel_end = (3, 19);
    assert!(crate::fill_ops::move_selection_with_history(&mut *app, 2, 1, true));
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(
        app.wb.sheets[0].formula_of(5, 3).as_deref(),
        Some("=[1]货柜追踪!$U$6")
    );
    assert_eq!(app.wb.sheets[0].value(5, 3), Value::Text("已放行".into()));
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    assert!(crate::structural_ops::apply_undo(&mut *app, false));
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    assert_eq!(
        app.wb.sheets[0].formula_of(5, 3).as_deref(),
        Some("=[1]货柜追踪!$T$4")
    );

    // 4. Delete source sheet -> `#REF!` -> Undo restores!
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    app.wb.sheets.push(sheetcore::model::Sheet::new("备用表"));
    app.execute_local_tx(
        TxIntent::SheetTab(SheetTabIntent::Delete { index: 0 }),
        Some("删除工作表".into()),
        (0, 0, 0),
    )
    .expect("delete source sheet");
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,#REF!,#REF!)")
    );
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    assert!(crate::structural_ops::apply_undo(&mut *app, false));
    crate::doc_io::tabs::switch_tab(&mut *app, 1);
    drain_silent_recalc(&mut app);
    assert_eq!(
        app.wb.sheets[0].formula_of(3, 3).as_deref(),
        Some("=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)")
    );
    assert_eq!(app.wb.sheets[0].value(3, 3), Value::Text("已放行".into()));

    // 5. M9 resource cleanup: closing source tab purges `xlink_ref_history` entries completely.
    assert!(!app.app.xlink_ref_history.is_empty());
    app.force_close_tab(0);
    assert!(
        app.app.xlink_ref_history.is_empty(),
        "closing source workbook tab must release its xlink_ref_history"
    );
}

#[test]
fn cross_book_unsaved_binding_and_parked_collab_structural_propagation() {
    use sheetcore::structural::Structural;
    use sheetcore::transform::CoordTransform;
    use sheetcore::tx::TxIntent;

    let env = crate::test_env::TestEnv::new("xlink-unsaved-and-parked-collab");
    let mut app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;

    // Tab 0: unsaved workbook (path = None)
    app.wb.path = None;
    app.wb.draft_title = Some("未保存货柜".into());
    app.wb.sheets[0].name = "货柜追踪".into();
    app.wb.sheets[0].set(3, 19, Cell { value: Value::Text("OK".into()), formula: None });
    let src_uid = app.doc_uid;

    // Tab 1: dependent report explicitly bound to unsaved Tab 0 via `xlink_tab_uids`
    app.open_in_new_tab(PathBuf::new());
    app.wb.path = Some(env.path("report.xlsx"));
    app.wb.links.push(ExternalBook {
        index: 1,
        target: "未保存货柜.xlsx".into(),
        sheets: vec!["货柜追踪".into()],
        ..Default::default()
    });
    app.app.xlink_tab_uids.insert((app.doc_uid, 1), src_uid);
    app.wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Empty,
            formula: Some("=[1]货柜追踪!$T$4".into()),
        },
    );

    // Simulate background parked-collab structural commit on Tab 0 while Tab 1 stays active!
    app.doc.calc.last_seen_coord_epoch = app.wb.coord_epoch();
    let prev_polling = app.workspace.polling_parked_collab;
    app.workspace.polling_parked_collab = true;
    let _ = app.with_parked_doc_shielded(0, |src_app| {
        src_app
            .execute_local_tx(
                TxIntent::Transform(CoordTransform::from_structural(
                    0,
                    &Structural::InsertCols { at: 5, n: 1 },
                )),
                Some("远端插列".into()),
                (0, 0, 5),
            )
            .expect("parked source insert col");
    });
    app.workspace.polling_parked_collab = prev_polling;

    assert_eq!(
        app.wb.sheets[0].formula_of(0, 0).as_deref(),
        Some("=[1]货柜追踪!$U$4"),
        "parked source structural edit must propagate to active foreground dependent tab"
    );
    assert_ne!(
        app.doc.calc.last_seen_coord_epoch,
        app.wb.coord_epoch(),
        "foreground dependent tab must have stale last_seen_coord_epoch so UI caches invalidate"
    );
    let synced = sync_xlinks_from_open_tabs(&mut *app, None);
    assert_eq!(synced.len(), 1);
    drain_silent_recalc(&mut app);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Text("OK".into()));
}
