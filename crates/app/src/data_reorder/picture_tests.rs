use super::{ASYNC_REORDER_CELLS, SheetApp};
use crate::{HEAD_H, HEAD_W, test_env::TestEnv};
use eframe::egui::{self, Event};
use sheetcore::{Cell, CellRef, Value, Workbook, fixups, xlsx};
use std::path::Path;

const COLORS: [[u8; 3]; 3] = [[255, 0, 0], [0, 255, 0], [0, 0, 255]];

fn number(n: u32) -> Cell {
    Cell { value: Value::Number(f64::from(n)), formula: None }
}

// Three native Place-in-Cell bindings share an error placeholder. Keep real
// media and relationships in the source so a round trip checks both layers.
fn picture_book(path: &Path) -> Workbook {
    let mut wb = Workbook::new_blank();
    for (row, col) in [(0, 0), (1, 0), (0, 3)] {
        wb.sheet_mut(0).set(row, col, Cell {
            value: Value::Error(sheetcore::formula::ErrKind::Value),
            formula: None,
        });
    }
    for (r, n) in [20, 10, 30].into_iter().enumerate() {
        wb.sheet_mut(0).set(r as u32, 1, number(n));
    }
    xlsx::save_atomic(path, &wb).unwrap();
    let part = |key| String::from_utf8(xlsx::read_part(path, key).unwrap()).unwrap();
    let mut sheet = part("xl/worksheets/sheet1.xml");
    let mut parts = Vec::new();
    let mut records = String::new();
    let mut values = String::new();
    let mut rels = String::new();
    let mut links = String::new();
    let mut types = String::new();
    for (i, pos) in ["A1", "A2", "D1"].into_iter().enumerate() {
        let id = i + 1;
        sheet = sheet.replace(&format!(r#"<c r="{pos}""#), &format!(r#"<c r="{pos}" vm="{id}""#));
        records.push_str(&format!(r#"<bk><extLst><ext uri="{{3e2802c4-a4d2-4d8b-9148-e3be6c30e623}}"><xlrd:rvb i="{i}"/></ext></extLst></bk>"#));
        values.push_str(&format!(r#"<rv s="0"><v>{i}</v><v>5</v></rv>"#));
        rels.push_str(&format!(r#"<rel r:id="rId{id}"/>"#));
        links.push_str(&format!(r#"<Relationship Id="rId{id}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image{id}.png"/>"#));
        types.push_str(&format!(r#"<Override PartName="/xl/media/image{id}.png" ContentType="image/png"/>"#));
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbImage::from_pixel(16, 16, image::Rgb(COLORS[i]))
            .write_to(&mut png, image::ImageFormat::Png).unwrap();
        parts.push((format!("xl/media/image{id}.png"), png.into_inner()));
    }
    let mut book_links = String::new();
    let rd = "http://schemas.microsoft.com/office/spreadsheetml/2017/richdata";
    let or = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
    let ms = "http://schemas.microsoft.com/office/2017/06/relationships";
    for (name, ty, rel, contents) in [
        ("metadata.xml", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheetMetadata+xml", format!("{or}/sheetMetadata"),
            format!(r#"<metadata xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:xlrd="{rd}"><metadataTypes count="1"><metadataType name="XLRICHVALUE" minSupportedVersion="120000" copy="1" pasteAll="1" pasteValues="1" merge="1" splitFirst="1" rowColShift="1" clearFormats="1" clearComments="1" assign="1" coerce="1"/></metadataTypes><futureMetadata name="XLRICHVALUE" count="3">{records}</futureMetadata><valueMetadata count="3"><bk><rc t="1" v="0"/></bk><bk><rc t="1" v="1"/></bk><bk><rc t="1" v="2"/></bk></valueMetadata></metadata>"#)),
        ("richData/rdrichvalue.xml", "application/vnd.ms-excel.rdrichvalue+xml", format!("{ms}/rdRichValue"),
            format!(r#"<rvData xmlns="{rd}" count="3">{values}</rvData>"#)),
        ("richData/rdrichvaluestructure.xml", "application/vnd.ms-excel.rdrichvaluestructure+xml", format!("{ms}/rdRichValueStructure"),
            format!(r#"<rvStructures xmlns="{rd}" count="1"><s t="_localImage"><k n="_rvRel:LocalImageIdentifier" t="i"/><k n="CalcOrigin" t="i"/></s></rvStructures>"#)),
        ("richData/rdRichValueTypes.xml", "application/vnd.ms-excel.rdrichvaluetypes+xml", format!("{ms}/rdRichValueTypes"),
            format!(r#"<rvTypesInfo xmlns="{rd}2"/>"#)),
        ("richData/richValueRel.xml", "application/vnd.ms-excel.richvaluerel+xml", "http://schemas.microsoft.com/office/2022/10/relationships/richValueRel".into(),
            format!(r#"<richValueRels xmlns="http://schemas.microsoft.com/office/spreadsheetml/2022/richvaluerel" xmlns:r="{or}">{rels}</richValueRels>"#)),
    ] {
        book_links.push_str(&format!(r#"<Relationship Id="rIdTest{}" Type="{rel}" Target="{name}"/>"#, parts.len()));
        types.push_str(&format!(r#"<Override PartName="/xl/{name}" ContentType="{ty}"/>"#));
        parts.push((format!("xl/{name}"), contents.into_bytes()));
    }
    parts.push(("xl/richData/_rels/richValueRel.xml.rels".into(),
        format!(r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{links}</Relationships>"#).into_bytes()));
    parts.push(("xl/worksheets/sheet1.xml".into(), sheet.into_bytes()));
    for (name, end, extra) in [
        ("xl/_rels/workbook.xml.rels", "</Relationships>", book_links),
        ("[Content_Types].xml", "</Types>", types),
    ] {
        parts.push((name.into(), part(name).replace(end, &(extra + end)).into_bytes()));
    }
    fixups::write_parts(path, &parts).unwrap();
    let wb = xlsx::load(path).unwrap();
    check(&wb, [1, 2, 3, 0], false);
    wb
}

fn check(wb: &Workbook, expected: [u32; 4], sorted: bool) {
    let sh = wb.sheet(0);
    assert_eq!([(0, 0), (1, 0), (0, 3), (0, 4)].map(|(r, c)| {
        sh.rich_vm.get(&CellRef::new(r, c)).copied().unwrap_or(0)
    }), expected);
    assert_eq!(sh.rich_vm.len(), expected.iter().filter(|&&id| id != 0).count());
    if expected[2] == 0 {
        assert_eq!(sh.value(0, 3), Value::Empty);
    }
    let keys = if sorted { [10, 20] } else { [20, 10] };
    assert_eq!([sh.value(0, 1), sh.value(1, 1)], keys.map(|key| number(key).value));
}

fn check_saved(wb: &Workbook, path: &Path, expected: [u32; 4], sorted: bool) {
    xlsx::save_atomic(path, wb).unwrap();
    check(&xlsx::load(path).unwrap(), expected, sorted);
    for (i, rgb) in COLORS.into_iter().enumerate() {
        let bytes = xlsx::read_part(path, &format!("xl/media/image{}.png", i + 1)).unwrap();
        assert_eq!(image::load_from_memory(&bytes).unwrap().to_rgb8().get_pixel(0, 0).0, rgb);
    }
}

fn drag_d1(app: &mut SheetApp, ctx: &egui::Context, dest_col: u32) {
    let frame = |app: &mut SheetApp, events| {
        let _ = ctx.run(egui::RawInput {
            events,
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800., 600.))),
            ..Default::default()
        }, |ctx| {
            app.handle_keys(ctx);
            egui::CentralPanel::default().frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
    };
    frame(app, vec![]);
    let (cols, rows) = app.view_axes();
    let center = |c| egui::pos2(HEAD_W + cols.pos(c) + cols.size(c) / 2., HEAD_H + rows.size(0) / 2.);
    let button = |pos, pressed| Event::PointerButton {
        pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::default(),
    };
    let src = center(3);
    let edge = egui::pos2(src.x, HEAD_H + rows.size(0) - 0.5);
    let to = center(dest_col);
    frame(app, vec![Event::PointerMoved(src), button(src, true)]);
    frame(app, vec![button(src, false)]);
    frame(app, vec![Event::PointerMoved(edge)]);
    frame(app, vec![button(edge, true)]);
    frame(app, vec![Event::PointerMoved(to)]);
    assert!(app.interaction.cell_move.is_some());
    frame(app, vec![Event::PointerMoved(to), button(to, false)]);
}

#[test]
fn sort_rejects_inflight_picture_replacement_and_rebases_outside_drag() {
    let env = TestEnv::new("picture-sort-guard");
    env.sc("SC_AUTO_SHARE", "0");
    let seed = env.path("pictures.xlsx");
    let start = picture_book(&seed);
    for (rows, dest, interposed, ordered) in [
        (180_000, 0, [3, 2, 0, 0], [2, 3, 0, 0]),
        (ASYNC_REORDER_CELLS as u32 / 2 + 1, 4, [1, 2, 0, 3], [2, 1, 0, 3]),
    ] {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.wb = start.clone();
        for r in 3..rows {
            app.wb.sheet_mut(0).set(r, 1, number(rows - r + 100));
        }
        let launch = |a: &mut SheetApp| {
            a.sel = (0, 1);
            a.sel_end = a.sel;
            crate::structural_ops::request_sort(a, 1, true);
            assert_eq!(a.tasks.reorder.as_ref().unwrap().rect, (0, 0, rows - 1, 1));
        };
        let finish = |a: &mut SheetApp| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while a.tasks.reorder.is_some() {
                a.poll_reorder();
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        };
        launch(&mut app);
        // No polling until the drag commits, independent of worker speed.
        drag_d1(&mut app, &ctx, dest);
        assert!(app.tasks.reorder.is_some());
        check(&app.wb, interposed, false);
        let state = (app.undo.depth(), app.doc_gen, app.doc.audit.rev.len(), app.wb.dirty);
        assert_eq!(state.0, (1, 0));
        finish(&mut app);
        if dest == 0 {
            assert_eq!((app.undo.depth(), app.doc_gen, app.doc.audit.rev.len(), app.wb.dirty), state);
            check(&app.wb, interposed, false);
            check_saved(&app.wb, &env.path("rejected.xlsx"), interposed, false);
            launch(&mut app);
            finish(&mut app);
        }
        check(&app.wb, ordered, true);
        assert_eq!(app.undo.depth(), (2, 0));
        assert!(app.apply_undo(false));
        check(&app.wb, interposed, false);
        assert!(app.apply_undo(true));
        check(&app.wb, ordered, true);
        check_saved(&app.wb, &env.path(&format!("sorted-{dest}.xlsx")), ordered, true);
    }
}

// #365 and #464. A #VALUE! placeholder alone never names an image.
fn image_edit_app(path: &Path) -> (egui::Context, Box<SheetApp>) {
    crate::clear_test_clipboard();
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.autosave = false;
    app.app.prefs.autorecover = false;
    app.app.prefs.backup_enabled = false;
    app.doc.collab.auto_share = false;
    app.wb = picture_book(path);
    app.sel = (0, 0);
    app.sel_end = app.sel;
    (ctx, app)
}

fn save_current_images(app: &mut SheetApp, file: &Path) -> Workbook {
    let receipt = xlsx::save_atomic_with_receipt(file, &app.wb).unwrap();
    receipt.adopt_document(&mut app.wb, file, true);
    let result = xlsx::load(file).unwrap();
    for (n, color) in COLORS.into_iter().enumerate() {
        let bytes = xlsx::read_part(file, &format!("xl/media/image{}.png", n + 1)).unwrap();
        assert_eq!(
            image::load_from_memory(&bytes)
                .unwrap()
                .to_rgb8()
                .get_pixel(0, 0)
                .0,
            color
        );
    }
    result
}

#[test]
fn undoing_clear_recovers_its_own_native_image_after_interleaved_changes() {
    use sheetcore::structural::Structural;
    let env = TestEnv::new("native-image-history");
    env.sc("SC_AUTO_SHARE", "0");
    for mid in [false, true] {
        for op in ["insert", "sort", "outside", "large", "outside-large"] {
            let path = env.path(&format!("undo-{mid}-{op}.xlsx"));
            let (_ctx, mut app) = image_edit_app(&path);
            app.clear_selection();
            check(&app.wb, [0, 2, 3, 0], false);
            if mid {
                check(&save_current_images(&mut app, &path), [0, 2, 3, 0], false);
            }
            if op == "insert" {
                app.structural(Structural::InsertRows { at: 3, n: 1 });
            } else {
                let left = u32::from(op.starts_with("outside"));
                let last = if op.ends_with("large") { 7000 } else { 1 };
                app.sort_region_data_only((0, left, 2, last), 1, true);
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(45);
                while app.tasks.reorder.is_some() {
                    app.poll_reorder();
                    std::thread::yield_now();
                    assert!(std::time::Instant::now() < deadline);
                }
                assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(10.));
            }
            assert_eq!(app.undo.depth(), (2, 0), "{mid} {op} {}", app.status);
            assert!(app.apply_undo(false));
            check(&app.wb, [0, 2, 3, 0], false);
            assert!(app.apply_undo(false));
            check(&app.wb, [1, 2, 3, 0], false);
            check(&save_current_images(&mut app, &path), [1, 2, 3, 0], false);
            assert!(app.apply_undo(true));
            check(&app.wb, [0, 2, 3, 0], false);
            assert!(app.apply_undo(true));
            assert!(app.apply_undo(false));
            assert!(app.apply_undo(false));
            check(&app.wb, [1, 2, 3, 0], false);
        }
    }
}

fn replace_native_cell_and_undo(mode: &str) {
    let env = TestEnv::new("native-image-edit");
    env.sc("SC_AUTO_SHARE", "0");
    let path = env.path(&format!("direct-{mode}.xlsx"));
    let (ctx, mut a) = image_edit_app(&path);
    check(&a.wb, [1, 2, 3, 0], false);
    let depth = a.undo.depth();
    if mode == "type" {
        a.begin_edit(Some("7".into()));
        assert!(a.commit_edit(None), "{}", a.status);
    } else {
        a.wb.sheet_mut(0).set(4, 4, number(7));
        a.sel = (4, 4);
        a.sel_end = a.sel;
        a.clip_copy(mode == "cut", &ctx);
        a.sel = (0, 0);
        a.sel_end = a.sel;
        if mode == "special" {
            a.dialogs.cell_sheet.ps_kind = 1;
            a.paste_special_apply_text(&ctx, None);
        } else {
            a.clip_paste(false, a.clipboard.clip_stamp.clone());
        }
    }
    assert_eq!(a.undo.depth().0, depth.0 + 1, "{mode} {}", a.status);
    assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(7.), "{mode} {}", a.status);
    check(&save_current_images(&mut a, &path), [0, 2, 3, 0], false);
    for round in 0..3 {
        let redo = round == 1;
        assert!(a.apply_undo(redo), "{mode} {}", a.status);
        let expected = [if redo { 0 } else { 1 }, 2, 3, 0];
        check(&a.wb, expected, false);
        check(&save_current_images(&mut a, &path), expected, false);
        if mode == "cut" {
            assert_eq!(a.wb.sheet(0).value(4, 4), if redo { Value::Empty } else { Value::Number(7.) });
        }
    }
}

#[test]
fn filling_over_native_cells_restores_each_bound_image_on_undo() {
    let env = TestEnv::new("native-image-fill");
    env.sc("SC_AUTO_SHARE", "0");
    let path = env.path("native-fill.xlsx");
    let (_ctx, mut a) = image_edit_app(&path);
    // D1 contains a third native image. Fill only D1 from a plain C1.
    a.wb.sheet_mut(0).set(0, 2, number(7));
    a.sel = (0, 2);
    a.sel_end = (0, 3);
    let before = a.undo.depth();
    a.fill_cmd(false);
    assert_eq!(a.undo.depth().0, before.0 + 1, "{}", a.status);
    for phase in 0..4 {
        let overwritten = phase % 2 == 0;
        if phase != 0 {
            assert!(a.apply_undo(overwritten), "{}", a.status);
        }
        let disk = save_current_images(&mut a, &path);
        for w in [&a.wb, &disk] {
            if overwritten {
                let sh = w.sheet(0);
                assert_eq!(sh.value(0, 3), Value::Number(7.));
                assert!(!sh.rich_vm.contains_key(&CellRef::new(0, 3)));
                assert_eq!(sh.rich_vm.len(), 2);
            } else {
                check(w, [1, 2, 3, 0], false);
            }
        }
    }
}

#[test]
fn typing_into_native_cell_restores_the_bound_image_on_undo() {
    replace_native_cell_and_undo("type");
}

#[test]
fn pasting_onto_native_cell_restores_the_bound_image_on_undo() {
    replace_native_cell_and_undo("paste");
}

#[test]
fn pasting_values_onto_native_cell_restores_the_bound_image_on_undo() {
    replace_native_cell_and_undo("special");
}

#[test]
fn cutting_over_native_cell_restores_the_bound_image_on_undo() {
    replace_native_cell_and_undo("cut");
}

#[test]
fn paste_values_cannot_resurrect_the_image_behind_an_old_error() {
    let env = TestEnv::new("native-image-error");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for phase in ["uncommitted", "adopted", "reopened"] {
        let path = env.path(&format!("error-{phase}.xlsx"));
        let (_ctx, mut a) = image_edit_app(&path);
        a.clear_selection();
        if phase != "uncommitted" {
            let disk = save_current_images(&mut a, &path);
            check(&disk, [0, 2, 3, 0], false);
            if phase == "reopened" {
                a.wb = disk;
            }
        }
        let input = Cell {
            value: Value::Error(sheetcore::formula::ErrKind::Value),
            formula: Some("=VALUE(\"Sales\")".into()),
        };
        a.wb.sheet_mut(0).set(4, 4, input.clone());
        a.clipboard.clip = Some(crate::Clip {
            deferred: None,
            source_rows: None,
            source_cols: None,
            merges: vec![],
            sheet: 0,
            rect: (4, 4, 4, 4),
            cells: vec![vec![(input.clone(), 0)]],
            cut: false,
        });
        a.dialogs.cell_sheet.ps_kind = 1;
        a.paste_special_apply_text(&ctx, None);
        assert_eq!(a.wb.sheet(0).value(0, 0), input.value);
        assert!(a.wb.sheet(0).get(0, 0).unwrap().formula.is_none());
        check(&a.wb, [0, 2, 3, 0], false);
        check(&save_current_images(&mut a, &path), [0, 2, 3, 0], false);
        assert!(a.apply_undo(false));
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::Empty);
        check(&a.wb, [0, 2, 3, 0], false);
        if phase != "reopened" {
            assert!(a.apply_undo(false));
            check(&save_current_images(&mut a, &path), [1, 2, 3, 0], false);
            assert!(a.apply_undo(true));
            assert!(a.apply_undo(true));
            check(&a.wb, [0, 2, 3, 0], false);
            check(&save_current_images(&mut a, &path), [0, 2, 3, 0], false);
        }
    }
}

#[test]
fn replace_all_keeps_native_bindings_in_history_across_the_worker_threshold() {
    let env = TestEnv::new("native-image-replace");
    env.sc("SC_AUTO_SHARE", "0");
    let error = Value::Error(sheetcore::formula::ErrKind::Value);
    for n in [3_u32, 1023, 1024, 1025, 16_384, 16_385] {
        let path = env.path(&format!("replace-{n}.xlsx"));
        let (_ctx, mut app) = image_edit_app(&path);
        for r in 3..n {
            app.wb.sheet_mut(0).set(
                r,
                0,
                Cell {
                    value: error.clone(),
                    formula: None,
                },
            );
        }
        app.find.find = "#VALUE!".into();
        app.find.replace = "note".into();
        app.replace_all();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(45);
        while app.find_jobs.find_scan.is_some() {
            app.poll_find_scan();
            std::thread::yield_now();
            assert!(std::time::Instant::now() < deadline);
        }
        assert_eq!(app.undo.depth(), (1, 0), "{n} {}", app.status);
        let replaced = |w: &Workbook| {
            let s = w.sheet(0);
            assert!(s.rich_vm.is_empty());
            for (r, c) in [(0, 0), (1, 0), (0, 3)]
                .into_iter()
                .chain((3..n).map(|r| (r, 0)))
            {
                assert_eq!(s.value(r, c), Value::text("note"), "{n} {r} {c}");
            }
        };
        replaced(&app.wb);
        replaced(&save_current_images(&mut app, &path));
        assert!(app.apply_undo(false), "{n} {}", app.status);
        check(&app.wb, [1, 2, 3, 0], false);
        let disk = save_current_images(&mut app, &path);
        check(&disk, [1, 2, 3, 0], false);
        if n > 3 {
            assert_eq!(disk.sheet(0).value(n - 1, 0), error);
        }
        assert!(app.apply_undo(true));
        replaced(&app.wb);
        assert!(app.apply_undo(false));
        check(&app.wb, [1, 2, 3, 0], false);
    }
}
#[test]
fn replacement_honors_inflight_image_identity_even_when_error_text_is_unchanged() {
    let env = TestEnv::new("vm-replace-pending");
    env.sc("SC_AUTO_SHARE", "0");
    for n in [1024u32, 16_385] {
        for dest in [0, 4] {
            let path = env.path(&format!("pending-{n}-{dest}.xlsx"));
            let (ctx, mut app) = image_edit_app(&path);
            let error = Cell {
                value: Value::Error(sheetcore::formula::ErrKind::Value),
                formula: None,
            };
            for r in 2..n {
                app.wb.sheet_mut(0).set(r, 0, error.clone());
            }
            app.sel = (0, 0);
            app.sel_end = (n - 1, 0);
            app.find.scope = 2;
            app.find.find = "#VALUE!".into();
            app.find.replace = "replaced".into();
            app.replace_all();
            let begin = std::time::Instant::now();
            while !app
                .find_jobs
                .find_scan
                .as_ref()
                .expect("pending replacement")
                .is_worker_started()
            {
                app.poll_find_scan();
                assert!(begin.elapsed().as_secs() < 45, "{}", app.status);
                std::thread::yield_now();
            }
            // Hold the prepared replacement until after the real drag has committed.
            drag_d1(&mut app, &ctx, dest);
            let during = if dest == 0 {
                [3, 2, 0, 0]
            } else {
                [1, 2, 0, 3]
            };
            let after = if dest == 0 {
                [3, 0, 0, 0]
            } else {
                [0, 0, 0, 3]
            };
            check(&app.wb, during, false);
            assert_eq!(app.undo.depth(), (1, 0));
            let finish = std::time::Instant::now();
            while app.find_jobs.find_scan.is_some() {
                app.poll_find_scan();
                assert!(finish.elapsed().as_secs() < 45, "{}", app.status);
                std::thread::yield_now();
            }
            assert_eq!(app.undo.depth(), (2, 0), "{dest} {}", app.status);
            assert_eq!(
                app.wb.sheet(0).value(0, 0),
                if dest == 0 {
                    error.value
                } else {
                    Value::text("replaced")
                }
            );
            assert_eq!(app.wb.sheet(0).value(n - 1, 0), Value::text("replaced"));
            check(&app.wb, after, false);
            check(&save_current_images(&mut app, &path), after, false);
            assert!(app.apply_undo(false));
            check(&app.wb, during, false);
            assert!(app.apply_undo(true));
            check(&app.wb, after, false);
        }
    }
}

#[test]
fn same_error_different_native_binding_survives_a_late_receipt_and_an_incremental_save() {
    let env = TestEnv::new("vm-receipt");
    env.sc("SC_AUTO_SHARE", "0");
    for detach in [true, false] {
        let path = env.path(&format!("same-error-{detach}.xlsx"));
        let mut w = picture_book(&path);
        let first = xlsx::save_atomic_with_receipt(&path, &w).unwrap();
        let version = w.sheet(0).cell_version().clone();
        // Native Place-in-Cell writes can move only the binding of a #VALUE! placeholder.
        let s = w.sheet_mut(0);
        if detach {
            s.rich_vm.remove(&CellRef::new(0, 0));
        } else {
            s.rich_vm.insert(CellRef::new(0, 0), 2);
            s.rich_vm.insert(CellRef::new(1, 0), 1);
        }
        s.edited = true;
        let expected = if detach { [0, 2, 3, 0] } else { [2, 1, 3, 0] };
        assert_eq!(&version, s.cell_version());
        w.dirty = false;
        first.adopt_document(&mut w, &path, true);
        check(&w, expected, false);
        check(&xlsx::load(&path).unwrap(), [1, 2, 3, 0], false);
        assert!(w.dirty && w.sheet(0).edited);
        let done = xlsx::save_atomic_with_receipt(&path, &w).unwrap();
        done.adopt_document(&mut w, &path, true);
        check(&xlsx::load(&path).unwrap(), expected, false);
        assert!(!w.sheet(0).edited);
    }
}
