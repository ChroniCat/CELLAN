use super::*;
use crate::test_env::TestEnv;
use sheetcore::{Cell, Value, hyperlinks::Hyperlink};

fn set_text(sheet: &mut Sheet, r: u32, c: u32, value: String) {
    sheet.set(r, c, Cell { value: Value::Text(value.into()), formula: None });
}

#[cfg(test)]
fn wait_for_sort(app: &mut SheetApp) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while app.tasks.reorder.is_some() {
        assert!(std::time::Instant::now() < deadline);
        app.poll_reorder();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn sort_preserves_dynamic_formulas_and_outside_changes_across_worker_paths() {
    let env = TestEnv::new("sort-dynamic-declarations");
    let ctx = eframe::egui::Context::default();
    let boundary = (ASYNC_REORDER_CELLS / 4) as u32;
    // Small foreground plan, sparse worker plan, dense worker with compact history.
    for last in [1, boundary, 25_000] {
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        let sh = app.wb.sheet_mut(0);
        let same = Cell { value: Value::Number(2.), formula: Some("=1+1".into()) };
        for (row, key, formula) in [(0, 2., "=1+1"), (1, 1., "=1+0")] {
            sh.set(row, 0, Cell { value: Value::Number(key), formula: None });
            sh.set_with_dynamic_declaration(row, 1, same.clone(), row == 0);
            sh.set_with_dynamic_declaration(row, 2, Cell {
                value: Value::Number(key), formula: Some(formula.into()),
            }, true);
        }
        if last == 25_000 {
            for row in 2..=last {
                sh.set(row, 0, Cell { value: Value::Number(f64::from(row + 1)), formula: None });
            }
        }
        set_text(sh, last, 3, "Tail".into());
        sh.set(0, 5, same);
        app.sel = (0, 0);
        app.sel_end = (last, 3);
        if last == boundary {
            app.ribbon_action("SortAscending", &ctx);
            assert!(app.tasks.reorder.is_some(), "{}", app.status);
            let state = (app.undo.depth(), app.doc_gen, app.wb.dirty);
            // Flipping only the declaration inside the selection invalidates this worker.
            app.wb.sheet_mut(0).set_dynamic_formula_declaration(1, 1, true);
            wait_for_sort(&mut app);
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(2.));
            assert!(app.wb.sheet(0).is_declared_dynamic_formula(1, 1));
            assert_eq!((app.undo.depth(), app.doc_gen, app.wb.dirty), state);
            app.wb.sheet_mut(0).set_dynamic_formula_declaration(1, 1, false);
        }
        app.ribbon_action("SortAscending", &ctx);
        assert_eq!(app.tasks.reorder.is_some(), last >= boundary, "{}", app.status);
        app.wb.sheet_mut(0).set_dynamic_formula_declaration(0, 5, true);
        wait_for_sort(&mut app);
        let check = |sh: &Sheet, sorted| {
            let (a, b) = if sorted { (1, 0) } else { (0, 1) };
            assert_eq!(sh.value(a, 0), Value::Number(2.), "last={last}");
            assert_eq!(sh.value(b, 0), Value::Number(1.));
            assert!(sh.is_declared_dynamic_formula(a, 1), "last={last}");
            assert!(!sh.is_declared_dynamic_formula(b, 1), "last={last}");
            assert_eq!(sh.formula_of(a, 2).unwrap().trim_start_matches('='), "1+1");
            assert_eq!(sh.formula_of(b, 2).unwrap().trim_start_matches('='), "1+0");
            assert!(sh.is_declared_dynamic_formula(a, 2));
            assert!(sh.is_declared_dynamic_formula(b, 2));
            assert!(sh.is_declared_dynamic_formula(0, 5), "last={last}");
        };
        check(app.wb.sheet(0), true);
        assert_eq!(app.undo.depth().0, 1);
        app.ribbon_action("Undo", &ctx);
        check(app.wb.sheet(0), false);
        app.ribbon_action("Redo", &ctx);
        check(app.wb.sheet(0), true);
        let path = env.path(&format!("sort-dynamic-{last}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        check(sheetcore::xlsx::load(&path).unwrap().sheet(0), true);
    }
}

#[test]
fn filtered_text_sort_keeps_header_and_record_metadata_in_worker() {
    check_filtered_text_sort((ASYNC_REORDER_CELLS / 4) as u32, true);
}

#[test]
fn filtered_text_sort_keeps_header_and_record_metadata_on_foreground() {
    check_filtered_text_sort((ASYNC_REORDER_CELLS / 4) as u32 - 1, false);
}

#[cfg(test)]
fn check_filtered_text_sort(last: u32, worker: bool) {
    let env = TestEnv::new("filtered-text-sort");
    let ctx = eframe::egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    let mut style = sheetcore::style::CellStyle::default();
    style.bold = true;
    let bold = app.wb.styles.intern(style);
    let sh = app.wb.sheet_mut(0);
    for (col, title) in ["ZZZ-Key", "Voucher", "Reference", "Group"].into_iter().enumerate() {
        set_text(sh, 0, col as u32, title.into());
    }
    for (row, id, group) in [(1, "B", "hide"), (2, "A", "keep"), (last, "C", "keep")] {
        set_text(sh, row, 0, id.into());
        set_text(sh, row, 1, format!("invoice-{id}"));
        sh.set(row, 2, Cell {
            value: Value::Text(id.into()),
            formula: Some(format!("=A{}", row + 1).into()),
        });
        set_text(sh, row, 3, group.into());
        sh.hyperlinks.insert((row, 1), Hyperlink {
            target: format!("{id}.pdf"), external: true, ..Default::default()
        });
        sh.notes.insert(sheetcore::CellRef::new(row, 1), sheetcore::notes::Note {
            r: row, c: 1, text: format!("review-{id}"), author: "Finance".into(),
        });
    }
    sh.set_style(1, 1, bold);
    sh.hyperlinks_dirty = true;
    sh.notes_dirty = true;
    set_text(sh, 1, 5, "Outside".into());
    let mut filter = sheetcore::sort_filter::Filter::new(0, 0, last, 3);
    filter.allows.insert(3, ["keep".to_string()].into_iter().collect());
    sh.filter = Some(filter);
    app.recalc_filter_hidden_on(0);
    let check = |wb: &sheetcore::Workbook, sorted: bool, phase: &str| {
        let sheet = wb.sheet(0);
        assert_eq!(sheet.value(0, 0), Value::Text("ZZZ-Key".into()), "last={last}");
        assert_eq!(sheet.filter.as_ref().unwrap().range, (0, 0, last, 3));
        assert_eq!(sheet.value(1, 5), Value::Text("Outside".into()));
        let rows = if sorted { [(1, "A"), (2, "B"), (3, "C")] } else { [(1, "B"), (2, "A"), (last, "C")] };
        for (row, id) in rows {
            assert_eq!(sheet.value(row, 0), Value::Text(id.into()));
            assert_eq!(sheet.value(row, 1), Value::Text(format!("invoice-{id}").into()));
            assert_eq!(sheet.formula_of(row, 2).unwrap().trim_start_matches('='), format!("A{}", row + 1));
            assert_eq!(sheet.hyperlinks[&(row, 1)].target, format!("{id}.pdf"));
            assert_eq!(sheet.notes[&sheetcore::CellRef::new(row, 1)].text, format!("review-{id}"));
            assert_eq!(wb.styles.get(sheet.style_of(row, 1)).bold, id == "B");
            assert_eq!(sheet.hidden_rows.contains(&row), id == "B",
                "last={last} sorted={sorted} row={row} id={id} phase={phase}");
        }
    };
    check(&app.wb, false, "before");
    app.sel = (0, 0);
    app.sel_end = (last, 3);
    app.ribbon_action("SortAscending", &ctx);
    assert_eq!(app.tasks.reorder.is_some(), worker, "{}", app.status);
    wait_for_sort(&mut app);
    check(&app.wb, true, "sorted");
    assert_eq!(app.undo.depth().0, 1);
    app.ribbon_action("Undo", &ctx);
    check(&app.wb, false, "undo");
    app.ribbon_action("Redo", &ctx);
    check(&app.wb, true, "redo");
    let path = env.path(&format!("filtered-{last}.xlsx"));
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    check(&sheetcore::xlsx::load(&path).unwrap(), true, "reopened");
}

#[test]
fn filtered_text_sort_discards_worker_if_filter_header_added_while_pending() {
    let _env = TestEnv::new("sort-new-filter");
    let ctx = eframe::egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    let last = (ASYNC_REORDER_CELLS / 4) as u32;
    let sh = app.wb.sheet_mut(0);
    for (row, id) in [(0, "ZZZ-Key"), (1, "B"), (2, "A"), (last, "C")] {
        set_text(sh, row, 0, id.into());
        set_text(sh, row, 3, "Group".into());
    }
    app.sel = (0, 0);
    app.sel_end = (last, 3);
    app.ribbon_action("SortAscending", &ctx);
    assert!(app.tasks.reorder.is_some(), "{}", app.status);
    app.ribbon_action("Filter", &ctx);
    let range = app.wb.sheet(0).filter.as_ref().unwrap().range;
    assert_eq!(range.0, 0);
    let state = (app.undo.depth(), app.doc_gen, app.wb.dirty);
    wait_for_sort(&mut app);
    let sh = app.wb.sheet(0);
    assert_eq!(sh.value(0, 0), Value::Text("ZZZ-Key".into()));
    assert_eq!(sh.value(1, 0), Value::Text("B".into()));
    assert_eq!(sh.value(2, 0), Value::Text("A".into()));
    assert_eq!(sh.filter.as_ref().unwrap().range, range);
    assert_eq!((app.undo.depth(), app.doc_gen, app.wb.dirty), state);
}

#[test]
fn room_sort_rechecks_cross_sheet_color_threshold_after_guest_submission() {
    use sheetcore::cf::{CfBlock, CfKind, CfRule, Dxf};
    let env = TestEnv::new("room-color-sort-threshold");
    let red = [230, 10, 20];
    // A changed threshold invalidates the color sort only. Editing beside the
    // threshold and sorting by value on the same formatted range both remain valid.
    for (mode, edited_col, accepted) in [(4, 0, false), (5, 1, true), (0, 0, true)] {
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
            wb.sheets.push(Sheet::new("Limit"));
            wb.sheet_mut(1).set(0, 0, Cell { value: Value::Number(1.5), formula: None });
            let sh = wb.sheet_mut(0);
            sh.cf.dxfs.push(Dxf { fill: Some(red), color: Some(red), ..Default::default() });
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(0, 0, 1, 0)],
                rules: vec![CfRule {
                    priority: 1, stop: true,
                    kind: CfKind::Expr { formula: "A1<Limit!$A$1".into(), dxf: 0 },
                }],
                pivot: false,
            });
        });
        for app in [&mut host, &mut guest] {
            app.workspace.show_start = false;
            app.workspace.has_open_workbook = true;
            assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(1.5));
        }
        guest.sel = (0, 0);
        guest.sel_end = (1, 0);
        let depth = guest.undo.depth();
        guest.run_sort(&crate::DataDlg {
            keys: vec![(0, true, true)], sort_mode: mode, sort_color_rgb: Some(red),
            ..Default::default()
        });
        assert!(guest.net.as_ref().unwrap().pending_structure(), "{}", guest.status);
        // Deliberately keep the host's polling loop stopped until the edit commits.
        assert!(host.switch_sheet_view(1));
        host.sel = (0, edited_col);
        host.sel_end = host.sel;
        host.begin_edit(Some("0".into()));
        assert!(host.commit_edit(None), "{}", host.status);
        let state = (host.undo.depth(), host.doc_gen, host.wb.dirty);
        until(&mut host, &mut guest, |_, g| !g.net.as_ref().unwrap().pending_structure()
            && g.wb.sheet(1).value(0, edited_col) == Value::Number(0.));
        let matches = |app: &SheetApp, sorted: bool| {
            let sh = app.wb.sheet(0);
            let first = u32::from(sorted);
            sh.value(first, 0) == Value::Number(2.)
                && sh.value(1 - first, 0) == Value::Number(1.)
                && app.wb.styles.get(sh.style_of(first, 0)).bold
                && app.wb.sheet(1).value(0, edited_col) == Value::Number(0.)
        };
        for app in [&host, &guest] {
            assert!(matches(app, accepted), "mode={mode} col={edited_col} {}", app.status);
        }
        if accepted {
            assert_eq!(guest.undo.depth().0, depth.0 + 1);
            for redo in [false, true] {
                guest.do_undo(redo);
                until(&mut host, &mut guest, |h, g| matches(h, redo) && matches(g, redo));
            }
        } else {
            assert_eq!(guest.undo.depth(), depth);
            assert_eq!((host.undo.depth(), host.doc_gen, host.wb.dirty), state);
        }
    }
}

#[test]
fn room_sort_rejects_unrepresentable_dynamic_changes_but_allows_independent_sort() {
    let env = TestEnv::new("room-sort-dynamic");
    let ctx = eframe::egui::Context::default();
    for both_declared in [false, true] {
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |book| {
            let sh = book.sheet_mut(0);
            for row in 0..2 {
                let formula = if both_declared && row == 1 { "=2+0" } else { "=1+1" };
                sh.set_with_dynamic_declaration(row, 1, Cell {
                    value: Value::Number(2.), formula: Some(formula.into()),
                }, row == 0 || both_declared);
                sh.set(row, 3, Cell { value: Value::Number(2. - f64::from(row)), formula: None });
            }
        });
        guest.net.as_ref().unwrap().set_protocol_negotiation_for_test(Some(
            sheetcore::sync::negotiate_with_current(6, 5),
        ));
        guest.workspace.show_start = false;
        guest.workspace.has_open_workbook = true;
        guest.sel = (0, 0);
        guest.sel_end = (1, 1);
        let before = (guest.undo.depth(), guest.doc_gen, guest.wb.dirty);
        guest.ribbon_action("SortAscending", &ctx);
        assert!(guest.status.contains("动态数组"), "{}", guest.status);
        assert!(!guest.net.as_ref().unwrap().pending_structure());
        assert_eq!((guest.undo.depth(), guest.doc_gen, guest.wb.dirty), before);
        guest.sel = (0, 3);
        guest.sel_end = (1, 3);
        guest.ribbon_action("SortAscending", &ctx);
        until(&mut host, &mut guest, |h, g| [h, g].iter().all(|a| {
            a.wb.sheet(0).value(0, 3) == Value::Number(1.)
        }));
        for app in [&host, &guest] {
            let sh = app.wb.sheet(0);
            assert_eq!(sh.value(0, 0), Value::Number(2.));
            assert_eq!(sh.formula_of(0, 1), Some("=1+1"));
        }
        assert!(host.wb.sheet(0).is_declared_dynamic_formula(0, 1));
        assert_eq!(host.wb.sheet(0).is_declared_dynamic_formula(1, 1), both_declared);
    }
}

#[test]
fn room_sort_dynamic_inputs_survive_guest_history_late_join_and_save() {
    let env = TestEnv::new("room-sort-gen7");
    let ctx = eframe::egui::Context::default();
    for both in [false, true] {
        let baseline = |book: &mut sheetcore::Workbook| {
            for row in 0..2 {
                let formula = if both && row == 1 { "=2+0" } else { "=1+1" };
                book.sheet_mut(0).set_with_dynamic_declaration(
                    row, 1, Cell { value: Value::Number(2.), formula: Some(formula.into()) },
                    row == 0 || both,
                );
            }
        };
        let (mut host, mut guest) = sort_apps_with_baseline(&env, baseline);
        let matches = |wb: &sheetcore::Workbook, sorted: bool| {
            let sh = wb.sheet(0);
            (0..2).all(|row| {
                let original = if sorted { 1 - row } else { row };
                let expected = if both && original == 1 { "2+0" } else { "1+1" };
                sh.value(row, 0) == Value::Number(2. - f64::from(original))
                    && sh.is_declared_dynamic_formula(row, 1) == (both || original == 0)
                    && sh.formula_of(row, 1).is_some_and(|f| f.trim_start_matches('=') == expected)
            })
        };
        guest.workspace.show_start = false;
        guest.workspace.has_open_workbook = true;
        guest.sel = (0, 0);
        guest.sel_end = (1, 1);
        guest.ribbon_action("SortAscending", &ctx);
        until(&mut host, &mut guest, |h, g| matches(&h.wb, true) && matches(&g.wb, true));
        for redo in [false, true] {
            guest.do_undo(redo);
            until(&mut host, &mut guest, |h, g| matches(&h.wb, redo) && matches(&g.wb, redo));
        }
        let mut late = SheetApp::new_with_context(&ctx, None);
        baseline(&mut late.wb);
        late.wb.path = Some(env.path("late-gen7.xlsx"));
        let port = host.net.as_ref().unwrap().addr.rsplit(':').next().unwrap();
        late.net = Some(crate::net::join(
            3, "late".into(), "doc".into(), &format!("127.0.0.1:{port}"), "sort".into(),
        ).unwrap());
        late.doc.collab.peer = Some(sheetcore::sync::Peer::new(3));
        late.undo.set_site(3);
        until(&mut host, &mut late, |_, l| l.doc.collab.joined_doc && !l.doc.collab.in_snapshot && matches(&l.wb, true));
        let path = env.path("room-sort-gen7.xlsx");
        sheetcore::xlsx::save_atomic(&path, &host.wb).unwrap();
        assert!(matches(&sheetcore::xlsx::load(&path).unwrap(), true));
    }
}

#[test]
fn filtered_text_sort_in_room_rechecks_new_header_and_replays_visibility() {
    let env = TestEnv::new("room-filtered-text-sort");
    let ctx = eframe::egui::Context::default();
    let last = (ASYNC_REORDER_CELLS / 4) as u32;
    // Use D:G so the room fixture's A1:A2 stays outside the sorted records.
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        let sh = wb.sheet_mut(0);
        for (row, id, group) in [(0, "ZZZ-Key", "Group"), (1, "B", "hide"),
            (2, "A", "keep"), (last, "C", "keep")] {
            set_text(sh, row, 3, id.into());
            set_text(sh, row, 4, format!("voucher-{id}"));
            set_text(sh, row, 5, format!("memo-{id}"));
            set_text(sh, row, 6, group.into());
        }
    });
    for app in [&mut host, &mut guest] {
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.sel = (0, 3);
        app.sel_end = (last, 6);
    }
    guest.ribbon_action("SortAscending", &ctx);
    assert!(guest.tasks.reorder.is_some(), "{}", guest.status);
    host.ribbon_action("Filter", &ctx);
    until(&mut host, &mut guest, |h, g| [h, g].iter().all(|a| {
        a.wb.sheet(0).ordinary_filter().is_some_and(|f| f.range == (0, 3, last, 6))
    }));
    let state = (guest.undo.depth(), guest.doc_gen, guest.wb.dirty);
    wait_for_sort(&mut guest);
    assert!(!guest.net.as_ref().unwrap().pending_structure());
    assert_eq!((guest.undo.depth(), guest.doc_gen, guest.wb.dirty), state);
    for app in [&host, &guest] {
        assert_eq!(app.wb.sheet(0).value(0, 3), Value::Text("ZZZ-Key".into()));
        assert_eq!(app.wb.sheet(0).value(1, 3), Value::Text("B".into()));
    }

    host.sel = (2, 6);
    host.sel_end = host.sel;
    host.filter_by_cell_value();
    let matches = |a: &SheetApp, sorted: bool| {
        let sh = a.wb.sheet(0);
        let (keep, hide) = if sorted { (1, 2) } else { (2, 1) };
        sh.value(0, 0) == Value::Number(2.)
            && sh.value(0, 3) == Value::Text("ZZZ-Key".into())
            && sh.value(keep, 3) == Value::Text("A".into())
            && sh.value(hide, 3) == Value::Text("B".into())
            && !sh.hidden_rows.contains(&keep) && sh.hidden_rows.contains(&hide)
    };
    until(&mut host, &mut guest, |h, g| matches(h, false) && matches(g, false));
    guest.ribbon_action("SortAscending", &ctx);
    assert!(guest.tasks.reorder.is_some(), "{}", guest.status);
    wait_for_sort(&mut guest);
    until(&mut host, &mut guest, |h, g| matches(h, true) && matches(g, true));
    guest.do_undo(false);
    until(&mut host, &mut guest, |h, g| matches(h, false) && matches(g, false));
    guest.do_undo(true);
    until(&mut host, &mut guest, |h, g| matches(h, true) && matches(g, true));
}

#[test]
fn conditional_color_and_icon_sort_keeps_visible_order_across_worker_threshold() {
    use sheetcore::cf::{CfBlock, CfKind, CfRule, Cfvo, CfvoKind, Dxf};
    let _env = TestEnv::new("sort-conditional-color-icon");
    let ctx = eframe::egui::Context::default();
    let boundary = (ASYNC_REORDER_CELLS / 4) as u32;
    let number = |n| Cell { value: Value::Number(n), formula: None };
    for last in [boundary - 1, boundary] {
        for mode in [4, 5, 6] {
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.workspace.show_start = false;
            app.workspace.has_open_workbook = true;
            app.wb.sheets.push(Sheet::new("Limit"));
            app.wb.sheet_mut(1).set(0, 0, number(8.));
            let sh = app.wb.sheet_mut(0);
            for (row, amount) in [2., 9., 5.].into_iter().enumerate() {
                sh.set(row as u32, 0, number(amount));
                set_text(sh, row as u32, 1, format!("invoice-{amount}"));
            }
            set_text(sh, last, 3, "Tail".into());
            let red = [230, 10, 20];
            let kind = if mode == 6 {
                CfKind::IconSet {
                    set: "3Arrows".into(), reverse: true, show_value: true,
                    thresholds: vec![Cfvo::min(), Cfvo::new(CfvoKind::Num, 4.), Cfvo::new(CfvoKind::Num, 8.)],
                }
            } else {
                sh.cf.dxfs.push(Dxf { fill: Some(red), color: Some(red), ..Default::default() });
                CfKind::Expr { formula: "A1>Limit!$A$1".into(), dxf: 0 }
            };
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(0, 0, 2, 0)],
                rules: vec![CfRule { priority: 1, stop: true, kind }],
                pivot: false,
            });
            app.sel = (0, 0);
            app.sel_end = (last, 3);
            app.run_sort(&crate::DataDlg {
                keys: vec![(0, true, true)],
                sort_mode: mode,
                sort_color_rgb: Some(red),
                sort_icon: Some(("3Arrows".into(), 0)),
                ..Default::default()
            });
            assert_eq!(app.tasks.reorder.is_some(), last == boundary, "{}", app.status);
            wait_for_sort(&mut app);
            let check = |sh: &Sheet, amounts: [f64; 3]| {
                for (row, amount) in amounts.into_iter().enumerate() {
                    assert_eq!(sh.value(row as u32, 0), Value::Number(amount), "last={last} mode={mode}");
                    assert_eq!(sh.value(row as u32, 1), Value::Text(format!("invoice-{amount}").into()));
                }
                assert_eq!(sh.value(last, 3), Value::Text("Tail".into()));
                assert_eq!(sh.cf.blocks.len(), 1);
            };
            check(app.wb.sheet(0), [9., 2., 5.]);
            app.ribbon_action("Undo", &ctx);
            check(app.wb.sheet(0), [2., 9., 5.]);
            app.ribbon_action("Redo", &ctx);
            check(app.wb.sheet(0), [9., 2., 5.]);
        }
    }
}

#[test]
fn conditional_color_sort_rejects_first_rule_added_while_pending() {
    let _env = TestEnv::new("sort-add-first-rule");
    let ctx = eframe::egui::Context::default();
    for mode in [4, 5] {
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        let last = (ASYNC_REORDER_CELLS / 4) as u32;
        let red = [230, 10, 20];
        let mut style = sheetcore::style::CellStyle::default();
        style.fill = Some(red);
        style.color = red;
        let red_id = app.wb.styles.intern(style);
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Number(2.), formula: None });
        sh.set(1, 0, Cell { value: Value::Number(9.), formula: None });
        sh.set_style(1, 0, red_id);
        set_text(sh, last, 3, "Tail".into());
        assert!(sh.cf.blocks.is_empty());
        app.sel = (0, 0);
        app.sel_end = (last, 3);
        app.run_sort(&crate::DataDlg {
            keys: vec![(0, true, true)], sort_mode: mode, sort_color_rgb: Some(red),
            ..Default::default()
        });
        assert!(app.tasks.reorder.is_some(), "{}", app.status);
        // The first rule masks both the red fill and the red font of A2.
        app.sel_end = (1, 0);
        app.ribbon_action("CfAboveAvg", &ctx);
        assert_eq!(app.wb.sheet(0).cf.blocks.len(), 1, "{}", app.status);
        let state = (app.undo.depth(), app.doc_gen, app.wb.dirty);
        wait_for_sort(&mut app);
        let sh = app.wb.sheet(0);
        assert_eq!(sh.value(0, 0), Value::Number(2.), "mode={mode}");
        assert_eq!(sh.value(1, 0), Value::Number(9.));
        assert_eq!(sh.style_of(1, 0), red_id);
        assert_eq!(sh.cf.blocks.len(), 1);
        assert_eq!((app.undo.depth(), app.doc_gen, app.wb.dirty), state);
        app.ribbon_action("Undo", &ctx);
        assert!(app.wb.sheet(0).cf.blocks.is_empty());
    }
}

#[test]
fn conditional_color_sort_rebases_independent_edits_and_preserves_them_on_undo() {
    use sheetcore::cf::{CfBlock, CfKind, CfRule, Dxf};
    let _env = TestEnv::new("sort-independent-color-edits");
    let ctx = eframe::egui::Context::default();
    let last = (ASYNC_REORDER_CELLS / 4) as u32;
    let red = [230, 10, 20];
    let number = |n| Cell { value: Value::Number(n), formula: None };
    for mode in [4, 5] {
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.wb.sheets.push(Sheet::new("Limit"));
        app.wb.sheet_mut(1).set(0, 0, number(8.));
        let mut style = sheetcore::style::CellStyle::default();
        style.fill = Some(red);
        let id = app.wb.styles.intern(style);
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, number(2.));
        sh.set(1, 0, number(9.));
        set_text(sh, last, 3, "Tail".into());
        if mode == 4 {
            sh.set_style(1, 0, id);
        } else {
            sh.cf.dxfs.push(Dxf { color: Some(red), ..Default::default() });
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(0, 0, 1, 0)],
                rules: vec![CfRule {
                    priority: 1, stop: true,
                    kind: CfKind::Expr { formula: "A1>Limit!$A$1".into(), dxf: 0 },
                }],
                pivot: false,
            });
        }
        app.sel = (0, 0);
        app.sel_end = (last, 3);
        app.run_sort(&crate::DataDlg {
            keys: vec![(0, true, true)], sort_mode: mode, sort_color_rgb: Some(red),
            ..Default::default()
        });
        assert!(app.tasks.reorder.is_some(), "{}", app.status);
        // Both edits share a row with the key or threshold but neither is read by the rule.
        for (sheet, col) in [(0, 5), (1, 1)] {
            assert!(app.switch_sheet_view(sheet));
            app.sel = (0, col);
            app.sel_end = app.sel;
            app.begin_edit(Some("44".into()));
            assert!(app.commit_edit(None));
        }
        let edits = app.undo.depth().0;
        wait_for_sort(&mut app);
        let verify = |app: &SheetApp, first: f64| {
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(first), "mode={mode} {}", app.status);
            assert_eq!(app.wb.sheet(0).value(0, 5), Value::Number(44.));
            assert_eq!(app.wb.sheet(1).value(0, 1), Value::Number(44.));
            assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(8.));
        };
        verify(&app, 9.);
        assert_eq!(app.undo.depth().0, edits + 1);
        app.ribbon_action("Undo", &ctx);
        verify(&app, 2.);
        app.ribbon_action("Redo", &ctx);
        verify(&app, 9.);
    }
}

#[test]
fn conditional_icon_sort_distinguishes_recalculated_stats_from_unrelated_edits() {
    use sheetcore::cf::{CfBlock, CfKind, CfRule, Cfvo, CfvoKind};
    let _env = TestEnv::new("sort-icon-stats");
    let ctx = eframe::egui::Context::default();
    let last = (ASYNC_REORDER_CELLS / 4) as u32;
    for recalculate in [true, false] {
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        let sh = app.wb.sheet_mut(0);
        for (row, value) in [(0, 2.), (1, 9.)] {
            sh.set(row, 0, Cell { value: Value::Number(value), formula: None });
        }
        set_text(sh, last, 3, "Tail".into());
        // F1 belongs to the same icon scale, but lies outside the sort rectangle.
        sh.set(0, 5, Cell {
            value: Value::Number(3.), formula: recalculate.then(|| "=100".into()),
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 1, 0), (0, 5, 0, 5)],
            rules: vec![CfRule {
                priority: 1, stop: false,
                kind: CfKind::IconSet {
                    set: "3Arrows".into(), reverse: false, show_value: true,
                    thresholds: vec![Cfvo::min(), Cfvo::new(CfvoKind::Percent, 40.), Cfvo::new(CfvoKind::Percent, 80.)],
                },
            }],
            pivot: false,
        });
        app.sel = (0, 0);
        app.sel_end = (last, 3);
        app.run_sort(&crate::DataDlg {
            keys: vec![(0, true, true)], sort_mode: 6, sort_icon: Some(("3Arrows".into(), 2)),
            ..Default::default()
        });
        assert!(app.tasks.reorder.is_some(), "{}", app.status);
        if recalculate {
            // Cache-only recalculation can change the icon without an authored edit.
            sheetcore::formula::recalc_all(&mut app.wb);
            assert_eq!(app.wb.sheet(0).value(0, 5), Value::Number(100.));
        } else {
            app.sel = (0, 6);
            app.sel_end = app.sel;
            app.begin_edit(Some("100".into()));
            assert!(app.commit_edit(None));
        }
        let state = (app.undo.depth(), app.doc_gen, app.wb.dirty);
        wait_for_sort(&mut app);
        if recalculate {
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(2.));
            assert_eq!(app.wb.sheet(0).value(0, 5), Value::Number(100.));
            assert_eq!((app.undo.depth(), app.doc_gen, app.wb.dirty), state);
        } else {
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(9.));
            assert_eq!(app.wb.sheet(0).value(0, 6), Value::Number(100.));
            assert_eq!(app.undo.depth().0, state.0.0 + 1);
        }
    }
}

#[test]
fn conditional_color_sort_rejects_changed_cross_sheet_threshold() {
    use sheetcore::cf::{CfBlock, CfKind, CfRule, Dxf};
    let _env = TestEnv::new("sort-cross-sheet-threshold");
    let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    let last = (ASYNC_REORDER_CELLS / 4) as u32;
    let number = |n| Cell { value: Value::Number(n), formula: None };
    app.wb.sheets.push(Sheet::new("Limit"));
    app.wb.sheet_mut(1).set(0, 0, number(8.));
    let red = [230, 10, 20];
    let mut style = sheetcore::style::CellStyle::default();
    style.fill = Some(red);
    let red_id = app.wb.styles.intern(style);
    let sh = app.wb.sheet_mut(0);
    sh.set(0, 0, number(2.));
    sh.set(1, 0, number(9.));
    sh.set_style(1, 0, red_id);
    set_text(sh, last, 3, "Tail".into());
    // Raising the limit from 8 to 10 hides the only red cell under a blue fill.
    sh.cf.dxfs.push(Dxf { fill: Some([0, 50, 200]), ..Default::default() });
    sh.cf.blocks.push(CfBlock {
        ranges: vec![(0, 0, 1, 0)],
        rules: vec![CfRule {
            priority: 1, stop: true,
            kind: CfKind::Expr { formula: "A1<Limit!$A$1".into(), dxf: 0 },
        }],
        pivot: false,
    });
    app.sel = (0, 0);
    app.sel_end = (last, 3);
    app.run_sort(&crate::DataDlg {
        keys: vec![(0, true, true)], sort_mode: 4, sort_color_rgb: Some(red),
        ..Default::default()
    });
    assert!(app.tasks.reorder.is_some(), "{}", app.status);
    assert!(app.switch_sheet_view(1));
    app.sel = (0, 0);
    app.sel_end = app.sel;
    app.begin_edit(Some("10".into()));
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(10.));
    let state = (app.undo.depth(), app.doc_gen, app.wb.dirty);
    wait_for_sort(&mut app);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(2.));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(9.));
    assert_eq!(app.wb.sheet(0).style_of(1, 0), red_id);
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(10.));
    assert_eq!((app.undo.depth(), app.doc_gen, app.wb.dirty), state);
}

#[test]
fn sort_invoice_links_save_and_history() {
    let env = TestEnv::new("invoice-sort-links");
    let ctx = eframe::egui::Context::default();
    for last_row in [1, 10_000] {
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        let sheet = app.wb.sheet_mut(0);
        for (row, invoice) in [(0, "200"), (1, "100")] {
            set_text(sheet, row, 0, format!("INV-{invoice}"));
            set_text(sheet, row, 1, "Voucher".into());
            let link = Hyperlink { target: format!("invoice{invoice}.pdf"), external: true,
                tooltip: format!("Receipt {invoice}"), ..Default::default() };
            sheet.hyperlinks.insert((row, 1), link);
            sheet.rich.insert((row,0),vec![
                sheetcore::richtext::RichRun::plain("INV-"),
                sheetcore::richtext::RichRun { bold: true, ..sheetcore::richtext::RichRun::plain(invoice) },
            ]);
            sheet.rich_dirty = true;
        }
        sheet.hyperlinks_dirty = true;
        let path = env.path(&format!("invoices-{last_row}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        app.wb = sheetcore::xlsx::load(&path).unwrap();
        let assert_pair = |sheet: &Sheet, ids: [&str; 2]| {
            for (row, id) in ids.into_iter().enumerate() {
                assert_eq!(sheet.value(row as u32, 0), Value::Text(format!("INV-{id}").into()));
                let link = &sheet.hyperlinks[&(row as u32, 1)];
                assert_eq!(link.target, format!("invoice{id}.pdf"));
                assert_eq!(link.tooltip, format!("Receipt {id}"));
                let runs = &sheet.rich[&(row as u32,0)];
                assert_eq!(runs[1].text,id);
                assert!(runs[1].bold);
            }
        };
        let original = ["200", "100"];
        let sorted = ["100", "200"];
        assert_pair(app.wb.sheet(0), original);
        app.sort_region((0, 0, last_row, 1), 0, true);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while app.tasks.reorder.is_some() && std::time::Instant::now() < deadline {
            app.poll_reorder();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_pair(app.wb.sheet(0), sorted);
        app.ribbon_action("Undo", &ctx);
        assert_pair(app.wb.sheet(0), original);
        app.ribbon_action("Redo", &ctx);
        assert_pair(app.wb.sheet(0), sorted);
        app.save(false);
        while app.has_pending_save() && std::time::Instant::now() < deadline {
            app.poll_save();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!app.has_pending_save());
        assert_pair(sheetcore::xlsx::load(&path).unwrap().sheet(0), sorted);
    }
}

#[test]
fn sort_rectangular_links_preserve_coverage() {
    let _env = TestEnv::new("rectangular-sort-links");
    let mut sh = Sheet::new("Voucher");
    for (c, invoice) in ["C", "A", "B"].into_iter().enumerate() {
        set_text(&mut sh, 1, c as u32, invoice.into());
    }
    let link = Hyperlink { target: "receipt.pdf".into(), external: true, span: (2, 1),
        attributes: vec![("display".into(), "Voucher".into())], ..Default::default() };
    sh.hyperlinks.insert((0, 0), link.clone());
    // The link covers A1:B3. Only row 2 is sorted left to right.
    let changes = sheetcore::sort_filter::plan_sort_axis(&sh, 0, (1, 0, 1, 2), 1, true, true).unwrap();
    changes.apply(&mut sh);
    for r in 0..3 { for c in 0..3 {
        let covered = sh.hyperlinks.iter().find(|(pos, link)| {
            let (a,b,z,y) = link.rect(**pos); a <= r && r <= z && b <= c && c <= y
        });
        assert_eq!(covered.is_some(), if r == 1 { c == 0 || c == 2 } else { c < 2 });
        if let Some((_, part)) = covered { assert_eq!(part.attributes, link.attributes); }
    } }
    changes.notes.apply_on_sheet(&mut sh, false);
    assert_eq!(sh.hyperlinks.len(), 1);
    assert_eq!(sh.hyperlinks[&(0, 0)], link);
}
#[test]
fn room_cut_and_drag_keep_source_when_a_dynamic_dependent_cannot_be_rewritten() {
    let env = TestEnv::new("room-move-dynamic");
    for cut in [true, false] {
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
            wb.sheets.push(Sheet::new("Summary"));
            wb.sheet_mut(1).set_with_dynamic_declaration(
                0, 0, Cell { value: Value::Number(1.), formula: Some("=Sheet1!A2".into()) }, true,
            );
        });
        guest.net.as_ref().unwrap().set_protocol_negotiation_for_test(Some(
            sheetcore::sync::negotiate_with_current(6, 5),
        ));
        guest.sel = (1, 0);
        guest.sel_end = guest.sel;
        let before = (guest.undo.depth(), guest.doc_gen, guest.wb.dirty);
        if cut {
            crate::clear_test_clipboard();
            guest.clip_copy(true, &eframe::egui::Context::default());
            let stamp = guest.clipboard.clip_stamp.clone();
            guest.sel = (2, 1);
            guest.sel_end = guest.sel;
            guest.clip_paste(false, stamp);
            crate::clear_test_clipboard();
        } else {
            guest.move_selection_by(1, 1);
        }
        assert!(guest.status.contains("动态数组"), "cut={cut}, {}", guest.status);
        assert!(!guest.net.as_ref().unwrap().pending_structure());
        assert_eq!((guest.undo.depth(), guest.doc_gen, guest.wb.dirty), before);
        host.poll_net();
        for app in [&host, &guest] {
            assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(1.));
            assert_eq!(app.wb.sheet(0).value(2, 1), Value::Empty);
            assert_eq!(app.wb.sheet(1).formula_of(0, 0), Some("=Sheet1!A2"));
        }
        assert!(host.wb.sheet(1).is_declared_dynamic_formula(0, 0));
    }
}

#[test]
fn room_cut_and_drag_rewrite_foreign_dynamic_formula_with_history_and_reopen() {
    let env = TestEnv::new("room-move-gen7");
    for cut in [true, false] {
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
            wb.sheets.push(Sheet::new("Summary"));
            wb.sheet_mut(1).set_with_dynamic_declaration(
                0, 0, Cell { value: Value::Number(1.), formula: Some("=Sheet1!A2".into()) }, true,
            );
        });
        let matches = |wb: &sheetcore::Workbook, moved: bool| {
            let (r, c, input) = if moved { (2, 1, "Sheet1!B3") } else { (1, 0, "Sheet1!A2") };
            wb.sheet(0).value(r, c) == Value::Number(1.)
                && wb.sheet(0).value(3 - r, 1 - c) == Value::Empty
                && wb.sheet(1).is_declared_dynamic_formula(0, 0)
                && wb.sheet(1).formula_of(0, 0).is_some_and(|f| f.trim_start_matches('=') == input)
        };
        guest.sel = (1, 0);
        guest.sel_end = guest.sel;
        if cut {
            crate::clear_test_clipboard();
            guest.clip_copy(true, &eframe::egui::Context::default());
            let stamp = guest.clipboard.clip_stamp.clone();
            guest.sel = (2, 1);
            guest.sel_end = guest.sel;
            guest.clip_paste(false, stamp);
            crate::clear_test_clipboard();
        } else {
            guest.move_selection_by(1, 1);
        }
        until(&mut host, &mut guest, |h, g| matches(&h.wb, true) && matches(&g.wb, true));
        for redo in [false, true] {
            guest.do_undo(redo);
            until(&mut host, &mut guest, |h, g| matches(&h.wb, redo) && matches(&g.wb, redo));
        }
        let path = env.path("room-move-gen7.xlsx");
        sheetcore::xlsx::save_atomic(&path, &host.wb).unwrap();
        assert!(matches(&sheetcore::xlsx::load(&path).unwrap(), true));
    }
}

#[test]
fn room_drag_dynamic_spill_moves_only_authored_inputs_through_undo_and_redo() {
    let env = TestEnv::new("room-drag-spill");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        wb.sheet_mut(0).set_with_dynamic_declaration(
            0, 1, Cell { value: Value::Empty, formula: Some("=SEQUENCE(3,1)".into()) }, true,
        );
        sheetcore::formula::recalc_all_force(wb);
    });
    let complete = |app: &SheetApp, col: u32| {
        let sh = app.wb.sheet(0);
        sh.is_declared_dynamic_formula(0, col)
            && (0..3).all(|row| {
                sh.value(row, col) == Value::Number(f64::from(row) + 1.)
                    && sh.value(row, 5 - col) == Value::Empty
                    && (row == 0 || (sh.authored_input(row, col).is_none()
                        && sh.spilled.contains(&sheetcore::CellRef::new(row, col))))
            })
    };
    guest.sel = (0, 1);
    guest.sel_end = (2, 1);
    guest.move_selection_by(0, 3);
    until(&mut host, &mut guest, |h, g| complete(h, 4) && complete(g, 4));
    for (redo, col) in [(false, 1), (true, 4)] {
        guest.do_undo(redo);
        until(&mut host, &mut guest, |h, g| complete(h, col) && complete(g, col));
    }
}

#[test]
fn room_record_drag_commits_links_foreign_formula_and_history_together() {
    let env = TestEnv::new("room-record-drag");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        wb.sheets.push(Sheet::new("Summary"));
        wb.sheet_mut(1).set(0, 0, Cell { value: Value::Number(1.), formula: Some("=Sheet1!A2".into()) });
        wb.sheet_mut(0).hyperlinks.insert((1,0), Hyperlink { target:"inv.pdf".into(), external:true, ..Default::default() });
    });
    let state = |app: &SheetApp, moved: bool| {
        let (r,c) = if moved { (2,1) } else { (1,0) };
        app.wb.sheet(0).value(r,c) == Value::Number(1.)
            && app.wb.sheet(0).hyperlinks.get(&(r,c)).is_some_and(|l| l.target == "inv.pdf")
            && app.wb.sheet(1).formula_of(0,0) == Some(if moved {"=Sheet1!B3"} else {"=Sheet1!A2"})
    };
    guest.sel = (1,0); guest.sel_end=guest.sel;
    guest.shift_insert_by(1,1);
    assert!(guest.status.contains("不能原子提交"));
    assert!(state(&host,false) && state(&guest,false));
    // A lease acquired before submission, but not yet observed by the guest.
    host.sel=(2,1); host.sel_end=host.sel; host.begin_edit(None); host.poll_net();
    guest.move_selection_by(1,1);
    until(&mut host,&mut guest,|_,g| !g.net.as_ref().unwrap().pending_structure());
    assert!(state(&host,false) && state(&guest,false));
    assert_eq!(guest.undo.depth().0,0);
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        wb.sheets.push(Sheet::new("Summary"));
        wb.sheet_mut(1).set(0, 0, Cell { value: Value::Number(1.), formula: Some("=Sheet1!A2".into()) });
        wb.sheet_mut(0).hyperlinks.insert((1,0), Hyperlink { target:"inv.pdf".into(), external:true, ..Default::default() });
    });
    guest.sel=(1,0); guest.sel_end=guest.sel;
    guest.move_selection_by(1,1);
    until(&mut host,&mut guest,|h,g| state(h,true) && state(g,true));
    guest.do_undo(false);
    until(&mut host,&mut guest,|h,g| state(h,false) && state(g,false));
    guest.do_undo(true);
    until(&mut host,&mut guest,|h,g| state(h,true) && state(g,true));
    let path = env.path("room-drag.xlsx");
    sheetcore::xlsx::save_atomic(&path,&host.wb).unwrap();
    let saved = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(saved.sheet(0).hyperlinks[&(2,1)].target,"inv.pdf");
    assert_eq!(saved.sheet(1).formula_of(0,0).unwrap().trim_start_matches('='),"Sheet1!B3");
}

#[test]
fn cut_invoice_link_across_sheets_preserves_source_and_destination_on_undo() {
    let env = TestEnv::new("cut-voucher-links");
    let ctx=eframe::egui::Context::default();
    let mut app=SheetApp::new_with_context(&ctx,None);
    app.wb.sheets.push(Sheet::new("Archive"));
    for (sheet, invoice) in [(0,"100"),(1,"200")] {
        set_text(app.wb.sheet_mut(sheet),0,0,format!("INV-{invoice}"));
        app.wb.sheet_mut(sheet).hyperlinks.insert((0,0),Hyperlink{target:format!("{invoice}.pdf"),
            external:true, ..Default::default()});
    }
    crate::clear_test_clipboard();
    app.sel=(0,0); app.sel_end=app.sel; app.clip_copy(true,&ctx);
    let stamp=app.clipboard.clip_stamp.clone();
    app.switch_sheet_view(1);
    app.clip_paste(false,stamp);
    assert!(app.wb.sheet(0).hyperlinks.is_empty());
    assert_eq!(app.wb.sheet(1).hyperlinks[&(0,0)].target,"100.pdf");
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).hyperlinks[&(0,0)].target,"100.pdf");
    assert_eq!(app.wb.sheet(1).hyperlinks[&(0,0)].target,"200.pdf");
    app.do_undo(true);
    let path=env.path("cut.xlsx"); sheetcore::xlsx::save_atomic(&path,&app.wb).unwrap();
    let saved=sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(saved.sheet(1).hyperlinks[&(0,0)].target,"100.pdf");
}


#[test]
fn room_insert_drag_reports_only_conflicting_leases() {
    let _env = TestEnv::new("insert-drag-locks");
    let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    app.net = Some(crate::net::host_for_test(1, "Host", "doc", "insert-drag").0);
    app.wb.sheets.push(Sheet::new("Other"));
    set_text(app.wb.sheet_mut(0), 1, 1, "invoice".into());
    app.sel = (1, 1);
    app.sel_end = (2, 2);
    let initial = (app.wb.dirty, app.doc_gen, app.undo.depth());
    let last_row = sheetcore::sync::MAX_ROWS - 1;

    // Dragging B2:C3 by three rows inserts at row 5. By three columns it inserts at column E.
    // A lease on an otherwise empty cell can be affected even outside the dragged columns or rows.
    for (delta, sheet, row, col, owner, conflicts) in [
        ((3, 0), 0, 4, 9, 2, true),
        ((0, 3), 0, 9, 4, 2, true),
        ((3, 0), 0, 3, 9, 2, false),
        ((0, 3), 0, 9, 3, 2, false),
        ((3, 0), 1, 4, 9, 2, false),
        ((3, 0), 0, 4, 9, 1, false),
        ((1, 0), 0, 9, 9, 2, false), // The insertion would split the source rows.
        ((i64::from(last_row), 0), 0, last_row, 9, 2, false), // Destination starts outside the sheet.
        ((i64::from(last_row) - 1, 0), 0, last_row, 9, 2, false), // Two rows cannot fit.
    ] {
        let now = app.lock_now();
        app.doc.collab.locks.request(sheet, row, col, owner, "编辑者", now);
        app.shift_insert_by(delta.0, delta.1);
        if conflicts {
            assert!(app.status.contains("编辑者"), "{}", app.status);
            assert!(app.status.contains(&sheetcore::model::cell_name(row, col)), "{}", app.status);
        } else {
            assert!(app.status.contains("不能原子提交"), "{}", app.status);
        }
        assert_eq!(app.wb.sheet(0).value(1, 1), Value::Text("invoice".into()));
        assert_eq!((app.wb.dirty, app.doc_gen, app.undo.depth()), initial);
        assert!(app.doc.collab.locks.release(sheet, row, col, owner));
    }
}

#[test]
fn insert_drag_keeps_record_and_foreign_references_in_one_undo() {
    let env = TestEnv::new("insert-drag-record");
    let ctx = eframe::egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets.push(Sheet::new("Summary"));
    let name = app.wb.sheet(0).name.clone();
    let sheet = app.wb.sheet_mut(0);
    set_text(sheet, 0, 0, "INV-100".into());
    sheet.hyperlinks.insert((0, 0), Hyperlink {
        target: "invoice100.pdf".into(), external: true, ..Default::default()
    });
    sheet.rich.insert((0, 0), vec![
        sheetcore::richtext::RichRun::plain("INV-"),
        sheetcore::richtext::RichRun { bold: true, ..sheetcore::richtext::RichRun::plain("100") },
    ]);
    sheet.notes.insert(sheetcore::CellRef::new(0, 0), sheetcore::notes::Note {
        r: 0, c: 0, text: "Reviewed".into(), author: "Finance".into()
    });
    app.wb.sheet_mut(1).set(0, 0, Cell {
        value: Value::Text("INV-100".into()), formula: Some(format!("={name}!A1").into()),
    });
    let verify = |wb: &sheetcore::Workbook, row: u32| {
        let sheet = wb.sheet(0);
        assert_eq!(sheet.value(row, 0), Value::Text("INV-100".into()));
        assert_eq!(sheet.hyperlinks[&(row, 0)].target, "invoice100.pdf");
        assert!(sheet.rich[&(row, 0)][1].bold);
        assert_eq!(sheet.notes[&sheetcore::CellRef::new(row, 0)].r, row);
        assert_eq!(wb.sheet(1).formula_of(0, 0).unwrap().trim_start_matches('='),
            format!("{name}!A{}", row+1));
        let vacant = if row == 0 { 3 } else { 0 };
        assert!(sheet.get(vacant, 0).is_none());
        assert!(!sheet.hyperlinks.contains_key(&(vacant, 0)));
        assert!(!sheet.notes.contains_key(&sheetcore::CellRef::new(vacant, 0)));
    };
    app.sel = (0, 0);
    app.sel_end = app.sel;
    let initial_generation = app.doc_gen;
    app.shift_insert_by(3, 0);
    verify(&app.wb, 3);
    assert_eq!(app.undo.depth(), (1,0));
    assert_eq!(app.doc_gen, initial_generation.wrapping_add(1));
    app.do_undo(false);
    verify(&app.wb, 0);
    app.do_undo(true);
    verify(&app.wb, 3);
    let path = env.path("insert-drag.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    verify(&sheetcore::xlsx::load(&path).unwrap(), 3);
}
