use super::*;
use crate::test_env::TestEnv;
use sheetcore::{Cell, Value, hyperlinks::Hyperlink};

fn set_text(sheet: &mut Sheet, r: u32, c: u32, value: String) {
    sheet.set(r, c, Cell { value: Value::Text(value.into()), formula: None });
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
