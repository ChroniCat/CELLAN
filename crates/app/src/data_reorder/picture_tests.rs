#[path = "native_duplicate_tests.rs"]
mod native_duplicate_tests;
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

pub(crate) mod vm05 {
    use super::{
        COLORS, CellRef, Path, SheetApp, Value, Workbook, egui, fixups, picture_book, xlsx,
    };
    use quick_xml::{Reader, events::Event};

    #[derive(Clone, Copy, Debug)]
    pub(crate) enum Seed {
        Rows,
        Band,
        Merge,
        Existing,
        Repeat,
        Staff,
        Split,
    }

    // Reuse the actual three image relationships, metadata and package created by picture_book.
    // Inline strings avoid a dependency on an SST from another workbook.
    pub(crate) fn source(path: &Path, kind: Seed) -> Workbook {
        drop(picture_book(path));
        let mut rows = String::new();
        if matches!(kind, Seed::Merge | Seed::Existing | Seed::Repeat) {
            rows.push_str(r#"<row r="1"><c r="A1" t="inlineStr"><is><t>照片</t></is></c><c r="B1" t="inlineStr"><is><t>姓名</t></is></c></row>"#);
        } else if matches!(kind, Seed::Staff) {
            rows.push_str(r#"<row r="1"><c r="A1" t="inlineStr"><is><t>姓名</t></is></c><c r="B1" t="inlineStr"><is><t>照片</t></is></c><c r="C1" t="inlineStr"><is><t>金额</t></is></c></row>"#);
        }
        let first = if rows.is_empty() { 1 } else { 2 };
        let mut parts = vec![];
        for (i, name) in ["A", "B", "C"].into_iter().enumerate() {
            let r = first + i;
            let id = if matches!(kind, Seed::Repeat) && i == 2 {
                1
            } else {
                i + 1
            };
            let col = if matches!(kind, Seed::Staff | Seed::Split) {
                "B"
            } else {
                "A"
            };
            let vm = format!(r#"<c r="{col}{r}" t="e" vm="{id}"><v>#VALUE!</v></c>"#);
            let cells = match kind {
                Seed::Rows | Seed::Band => format!(r#"{vm}<c r="B{r}"><v>{}</v></c>"#, [20, 10, 30][i]),
                Seed::Merge | Seed::Existing | Seed::Repeat => {
                    format!(r#"{vm}<c r="B{r}" t="inlineStr"><is><t>A</t></is></c>"#)
                }
                Seed::Split => format!(
                    r#"<c r="A{r}" t="inlineStr"><is><t>甲,乙</t></is></c>{vm}"#
                ),
                Seed::Staff => format!(
                    r#"<c r="A{r}" t="inlineStr"><is><t>{name}</t></is></c>{vm}<c r="C{r}"><v>{id}</v></c>"#
                ),
            };
            rows.push_str(&format!(r#"<row r="{r}">{cells}</row>"#));
            if matches!(kind, Seed::Existing | Seed::Split) {
                let channel = if matches!(kind, Seed::Split) { 70 + id as u8 } else { id as u8 * 32 };
                let mut png = std::io::Cursor::new(Vec::new());
                image::RgbImage::from_pixel(16, 16, image::Rgb([channel; 3]))
                    .write_to(&mut png, image::ImageFormat::Png)
                    .unwrap();
                parts.push((format!("xl/media/image{id}.png"), png.into_inner()));
            }
        }
        if matches!(kind, Seed::Band) {
            rows.push_str(r#"<row r="4"><c r="A4"><v>88</v></c></row>"#);
        }
        let xml = format!(
            r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>{rows}</sheetData></worksheet>"#
        );
        parts.push(("xl/worksheets/sheet1.xml".into(), xml.into_bytes()));
        fixups::write_parts(path, &parts).unwrap();
        let book = xlsx::load(path).unwrap();
        assert_eq!(book.sheet(0).rich_vm.len(), 3);
        for i in 0..3 {
            let r = (first + i - 1) as u32;
            let c = u32::from(matches!(kind, Seed::Staff | Seed::Split));
            let expected = if matches!(kind, Seed::Existing) {
                [(i + 1) as u8 * 32; 3]
            } else if matches!(kind, Seed::Split) {
                [71 + i as u8; 3]
            } else if matches!(kind, Seed::Repeat) && i == 2 {
                COLORS[0]
            } else {
                COLORS[i]
            };
            assert_eq!(rgb(path, &book, 0, r, c), expected);
        }
        book
    }

    pub(crate) fn app(path: &Path, kind: Seed) -> (egui::Context, Box<SheetApp>) {
        crate::clear_test_clipboard();
        let ctx = egui::Context::default();
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.workspace.detached_canvas = false;
        a.app.autosave = false;
        a.app.prefs.autorecover = false;
        a.app.prefs.backup_enabled = false;
        a.doc.collab.auto_share = false;
        a.wb = source(path, kind);
        a.wb.shared_disk_digest_for_current_path()
            .expect("opened OOXML package");
        a.sel = (0, 0);
        a.sel_end = a.sel;
        (ctx, a)
    }

    pub(crate) fn rgb_for(i: usize) -> [u8; 3] {
        COLORS[i]
    }

    // Oracle only for the small canonical local-image fixtures above. Do not infer
    // the media file from vm, a relationship number, or a matching filename.
    fn fields(xml: &str, tag: &str, attr: &str) -> Vec<String> {
        let mut reader = Reader::from_str(xml);
        let mut out = Vec::new();
        loop {
            match reader.read_event().unwrap() {
                Event::Start(e) | Event::Empty(e) if e.local_name().as_ref() == tag => {
                    out.push(
                        e.attributes()
                            .flatten()
                            .find(|a| a.key.as_ref() == attr)
                            .map(|a| a.value.into_owned())
                            .unwrap_or_default(),
                    );
                }
                Event::Eof => return out,
                _ => {}
            }
        }
    }

    pub(crate) fn rgb(path: &Path, wb: &Workbook, si: usize, row: u32, col: u32) -> [u8; 3] {
        let s = wb.sheet(si);
        assert_eq!(
            s.value(row, col),
            Value::Error(sheetcore::formula::ErrKind::Value)
        );
        assert!(s.formula_of(row, col).is_none());
        let vm = *s
            .rich_vm
            .get(&CellRef::new(row, col))
            .expect("native vm missing");
        let read =
            |file: &str| String::from_utf8(xlsx::read_part(path, file).expect(file)).unwrap();
        let meta = read("xl/metadata.xml");
        let idx = |v: &str| v.parse::<usize>().unwrap();
        let blocks = meta
            .split_once("<valueMetadata")
            .unwrap()
            .1
            .split_once("</valueMetadata>")
            .unwrap()
            .0;
        let blocks = format!("<valueMetadata{blocks}</valueMetadata>");
        let v = idx(&fields(&blocks, "rc", "v")[vm as usize - 1]);
        let rv = idx(&fields(&meta, "rvb", "i")[v]);
        let structure = read("xl/richData/rdrichvaluestructure.xml");
        let values = read("xl/richData/rdrichvalue.xml");
        let s_index = idx(&fields(&values, "rv", "s")[rv]);
        assert_eq!(fields(&structure, "s", "t")[s_index], "_localImage");
        let mut schema = Reader::from_str(&structure);
        let mut seen = 0;
        let keys = loop {
            match schema.read_event().unwrap() {
                Event::Start(n) if n.local_name().as_ref() == "s" => {
                    if seen == s_index {
                        break schema.read_text(n.name()).unwrap().into_owned();
                    }
                    seen += 1;
                }
                Event::Eof => panic!("local image schema not present"),
                _ => {}
            }
        };
        assert_eq!(fields(&keys, "k", "n")[0], "_rvRel:LocalImageIdentifier");
        let mut xml = Reader::from_str(&values);
        let mut ids = vec![];
        let mut first = false;
        loop {
            match xml.read_event().unwrap() {
                Event::Start(e) if e.local_name().as_ref() == "rv" => first = true,
                Event::Start(e) if first && e.local_name().as_ref() == "v" => {
                    ids.push(xml.read_text(e.name()).unwrap().parse::<usize>().unwrap());
                    first = false;
                }
                Event::Eof => break,
                _ => {}
            }
        }
        let rels = fields(&read("xl/richData/richValueRel.xml"), "rel", "r:id");
        let links = read("xl/richData/_rels/richValueRel.xml.rels");
        let pos = fields(&links, "Relationship", "Id")
            .iter()
            .position(|id| id == &rels[ids[rv]])
            .expect("missing media relationship");
        let targets = fields(&links, "Relationship", "Target");
        let media = targets[pos]
            .strip_prefix("../media/")
            .or_else(|| targets[pos].strip_prefix("/xl/media/"))
            .expect("expected a local image");
        let data = xlsx::read_part(path, &format!("xl/media/{media}")).expect("missing media");
        let image = image::load_from_memory(&data).unwrap().to_rgb8();
        assert_eq!(image.dimensions(), (16, 16));
        let color = image.get_pixel(0, 0).0;
        assert!(image.pixels().all(|p| p.0 == color));
        color
    }
}

#[test]
fn advanced_copy_selected_array_rows_must_not_expand_into_the_unselected_photo_row() {
    use crate::test_env::FixtureSheets as _;
    use sheetcore::{formula::recalc_all_force as recalc, sort_filter as sf};
    let env = TestEnv::new("vm05-advanced-map");
    for (file, rows) in [("head", vec![1]), ("tail", vec![2]), ("full", vec![1, 2])] {
        let mut w = vm05::source(&env.path(&format!("{file}-in.xlsx")), vm05::Seed::Staff);
        let sheet = w.fixture_sheet_mut(0);
        sheet.set(
            0,
            3,
            Cell {
                value: Value::text("序号"),
                formula: None,
            },
        );
        sheet.set(
            1,
            3,
            Cell {
                value: Value::Empty,
                formula: Some("=SEQUENCE(2)".into()),
            },
        );
        recalc(&mut w);
        let photo_slots = w.sheet(0).rich_vm.clone();
        let plan = sf::AdvancedFilterCopyPlan {
            list_range: (0, 2, 2, 3),
            copy_to: (0, 5),
            matched_rows: rows.clone(),
            total: 2,
            output_rect: (0, 5, rows.len() as u32, 6),
        };
        let (intent, _, _) = sf::build_advanced_filter_copy_intent(w.sheet(0), 0, &plan);
        assert_eq!(intent.writes.len(), 2 * (rows.len() + 1));
        for item in &intent.writes {
            assert!(item.col <= 6 && item.row <= rows.len() as u32);
            if item.row > 0 && item.col == 6 && rows.len() == 1 {
                assert!(item.cell.as_ref().unwrap().formula.is_none());
            }
        }
        sf::apply_advanced_filter_copy(w.fixture_sheet_mut(0), &plan);
        recalc(&mut w);
        assert_eq!(w.sheet(0).rich_vm, photo_slots);
        let out = env.path(&format!("{file}-out.xlsx"));
        xlsx::save_atomic(&out, &w).unwrap();
        env.retain_xlsx(&format!("record392-{file}"), &out);
        let mut back = xlsx::load(&out).unwrap();
        recalc(&mut back);
        for (k, r) in rows.iter().enumerate() {
            assert_eq!(
                back.sheet(0).value(k as u32 + 1, 6),
                Value::Number(*r as f64),
                "{file}"
            );
        }
        assert_eq!(
            back.sheet(0).value(rows.len() as u32 + 1, 6),
            Value::Empty,
            "{file}"
        );
        for i in 0..3 {
            assert_eq!(
                vm05::rgb(&out, &back, 0, i + 1, 1),
                vm05::rgb_for(i as usize)
            );
        }
    }
}

#[path = "picture_move_tests.rs"]
mod picture_move_tests;

// Reuse the M2-05 native fixture and its real receipt. D1 and E1 have the same
// error value but only D1 owns an image. An input-only diff misses the migration.
#[test]
fn m308_split_tracks_amount_and_its_image_even_if_the_destination_error_is_equal() {
    use crate::{DataDlg, test_env::FixtureSheets as _};
    use sheetcore::formula::recalc_all_force;

    let env = TestEnv::new("m308-split-joint");
    env.sc("SC_AUTO_SHARE", "0");
    let parts = [
        "xl/metadata.xml",
        "xl/richData/rdrichvalue.xml",
        "xl/richData/rdrichvaluestructure.xml",
        "xl/richData/richValueRel.xml",
        "xl/richData/_rels/richValueRel.xml.rels",
    ];
    for in_place in [false, true] {
        let path = env.path(&format!("reader-{in_place}.xlsx"));
        let (_ctx, mut a) = image_edit_app(&path);
        a.workspace.detached_canvas = false;
        let original = parts.map(|part| xlsx::read_part(&path, part).unwrap());
        assert!(original.iter().all(|p| !p.is_empty()));
        let image_error = a.wb.sheet(0).value(0, 3);
        assert_ne!(image_error, Value::Empty);
        let sh = a.wb.fixture_sheet_mut(0);
        sh.set(0, 1, Cell { value: Value::text("Dept,10"), formula: None });
        sh.set(0, 2, number(500));
        sh.set(0, 4, Cell { value: image_error.clone(), formula: None });
        for (r, c, f) in [(0, 5, "=C1*2"), (1, 5, "=$C$1*2")] {
            sh.set(r, c, Cell { value: Value::Empty, formula: Some(f.into()) });
        }
        recalc_all_force(&mut a.wb);
        let verify = |w: &Workbook, moved: bool, amount: u32| {
            let sh = &w.sheets[0];
            let delta = u32::from(moved);
            let vm = |r, c| sh.rich_vm.get(&CellRef::new(r, c)).copied();
            assert_eq!(vm(0, 0), Some(1));
            assert_eq!(vm(1, 0), Some(2));
            assert_eq!(sh.value(1, 1), number(10).value);
            assert_eq!(sh.rich_vm.len(), 3);
            assert_eq!(vm(0, 3 + delta), Some(3));
            assert_eq!(vm(0, 2 + delta), None);
            assert_eq!(vm(0, 4 + delta), None);
            assert_eq!(sh.value(0, 3 + delta), image_error);
            assert_eq!(sh.value(0, 4 + delta), image_error);
            assert_eq!(sh.value(0, 2 + delta), number(amount).value);
            for (r, c) in [(0, 5 + delta), (1, 5)] {
                assert!(sh.formula_of(r, c).is_some(), "formula at {r}/{c}");
                assert_eq!(sh.value(r, c), number(amount * 2).value, "{r}/{c}");
            }
        };
        verify(&a.wb, false, 500);
        a.sel = (0, 1);
        a.sel_end = a.sel;
        let options = DataDlg {
            tab: 1,
            delim: ",".into(),
            destination: if in_place { String::new() } else { "J1".into() },
            detect_types: true,
            ..Default::default()
        };
        a.run_split(&options);
        if in_place {
            assert!(a.dialogs.data.split_confirm.requested().is_some());
            assert_eq!(a.undo.depth(), (0, 0));
            verify(&a.wb, false, 500);
            a.run_split(&options);
        }
        assert_eq!(a.undo.depth(), (1, 0), "{}", a.status);
        assert!(a.dialogs.data.split_confirm.requested().is_none());
        let dest = if in_place { 1 } else { 9 };
        assert_eq!(a.wb.sheet(0).value(0, dest), Value::text("Dept"));
        assert_eq!(a.wb.sheet(0).value(0, dest + 1), number(10).value);
        verify(&a.wb, in_place, 500);
        for replay in [None, Some(false), Some(true)] {
            if let Some(redo) = replay {
                assert!(a.apply_undo(redo), "{}", a.status);
            }
            let moved = in_place && replay != Some(false);
            recalc_all_force(&mut a.wb);
            verify(&a.wb, moved, 500);
            let mut disk = save_current_images(&mut a, &path);
            verify(&disk, moved, 500);
            // The fixture fixes vm=3 -> record 2 -> relation 3 -> image3.png.
            // save_current_images decodes its RGB. Recheck the mapping chain as well.
            for (part, bytes) in parts.iter().zip(&original) {
                assert_eq!(&xlsx::read_part(&path, part).unwrap(), bytes, "{part}");
            }
            disk.fixture_sheet_mut(0).set(0, 2 + u32::from(moved), number(13));
            recalc_all_force(&mut disk);
            verify(&disk, moved, 13);
        }
    }
}

#[cfg(test)]
mod m3x_e_native {
    use super::*;

    use super::vm05::{self, Seed};
    use crate::test_env::FixtureSheets as _;
    fn settle(a: &mut SheetApp) {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while a.tasks.reorder.is_some() {
            a.poll_reorder();
            assert!(std::time::Instant::now() < end, "{}", a.status);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
    fn colors(w: &Workbook, p: &Path, first: u32, col: u32, idx: [usize; 3]) {
        assert_eq!(w.sheet(0).rich_vm.len(), 3);
        for (i, k) in idx.into_iter().enumerate() {
            assert_eq!(vm05::rgb(p, w, 0, first + i as u32, col), vm05::rgb_for(k));
        }
    }
    fn sorted(rows: u32, color: bool, cf: bool, note: bool) {
        let env = TestEnv::new("m3x-sort");
        let p = env.path("native.xlsx");
        let (_ctx, mut a) = vm05::app(&p, Seed::Merge);
        let red = [200, 20, 20];
        let sid = a.wb.styles.intern(sheetcore::style::CellStyle { fill: Some(red), ..Default::default() });
        let sh = a.wb.fixture_sheet_mut(0);
        for r in 1..=rows {
            sh.set(
                r,
                1,
                number(match r {
                    1 => 3,
                    2 => 1,
                    3 => 2,
                    _ => r,
                }),
            );
            if r > 3 {
                sh.set(r, 0, number(r));
            }
        }
        if color {
            sh.set_style(rows, 1, sid);
        }
        if note {
            let (r, c) = if color { (1, 0) } else { (0, 3) };
            sh.notes.insert(
                CellRef::new(r, c),
                sheetcore::notes::Note { r, c, text: "tag".into(), author: "Demo".into() },
            );
            sh.notes_dirty = true;
        }
        if cf {
            sh.cf.dxfs.push(sheetcore::cf::Dxf { fill: Some([20, 30, 40]), ..Default::default() });
            sh.cf.blocks.push(sheetcore::cf::CfBlock {
                ranges: vec![(0, 4, 10, 4)],
                rules: vec![sheetcore::cf::CfRule {
                    priority: 1,
                    stop: false,
                    kind: sheetcore::cf::CfKind::CellIs {
                        op: sheetcore::cf::CfOp::Greater,
                        a: "10".into(),
                        b: String::new(),
                        dxf: 0,
                    },
                }],
                pivot: false,
            });
            sh.cf_dirty = true;
        }
        colors(&a.wb, &p, 1, 0, [0, 1, 2]);
        a.sel = (0, 0);
        a.sel_end = (rows, 1);
        a.run_sort(&crate::DataDlg {
            header: true,
            keys: vec![(1, true, true)],
            sort_mode: if color { 4 } else { 0 },
            sort_color_rgb: Some(red),
            ..Default::default()
        });
        if rows >= 11000 {
            assert!(a.tasks.reorder.is_some(), "{}", a.status);
        }
        settle(&mut a);
        let check = |w: &Workbook, path: &Path| {
            let sh = w.sheet(0);
            assert_eq!(
                [1, 2, 3, 4].map(|r| sh.value(r, 1)),
                (if color { [f64::from(rows), 3., 1., 2.] } else { [1., 2., 3., 4.] }).map(Value::Number)
            );
            if note {
                let (r, c) = if color { (2, 0) } else { (0, 3) };
                assert_eq!(sh.notes[&CellRef::new(r, c)].text, "tag");
            }
            if color {
                colors(w, path, 2, 0, [0, 1, 2]);
            } else {
                colors(w, path, 1, 0, [1, 2, 0]);
            }
        };
        check(&a.wb, &p);
        let out = env.path("sorted.xlsx");
        let re = save_current_images(&mut a, &out);
        check(&re, &out);
        a.do_undo(false);
        colors(&a.wb, &out, 1, 0, [0, 1, 2]);
        if color && note {
            assert_eq!(a.wb.sheet(0).notes[&CellRef::new(1, 0)].text, "tag");
        }
        a.do_undo(true);
        check(&a.wb, &out);
    }
    #[test]
    fn m3x1309_color_sort_reads_rules_and_moves_the_full_record() {
        for (rows, cf) in [(100, true), (11000, false), (11000, true), (50001, true)] {
            sorted(rows, true, cf, rows == 11000);
        }
    }
    #[test]
    fn m3x1340_an_outside_note_must_not_apply_the_picture_permutation_twice() {
        for (rows, note) in [(11000, true), (50001, false), (50001, true)] {
            sorted(rows, false, false, note);
        }
    }
    #[test]
    fn m3x1351_dedup_installs_the_binding_after_the_text_becomes_an_image() {
        let env = TestEnv::new("m3x1351");
        for n in [100, 11000] {
            let p = env.path(&format!("staff-{n}.xlsx"));
            let (_ctx, mut a) = vm05::app(&p, Seed::Staff);
            sheetcore::structural::apply_structural_wb(
                &mut a.wb,
                0,
                &sheetcore::structural::Structural::InsertRows { at: 1, n: 2 },
            );
            let sh = a.wb.fixture_sheet_mut(0);
            let txt = || Cell { value: Value::Text("ordinary".into()), formula: None };
            for r in 1..=n {
                sh.set(r, 0, number(if r == 2 { 1 } else { r }));
                if r < 3 || r > 5 {
                    sh.set(r, 1, txt());
                }
            }
            colors(&a.wb, &p, 3, 1, [0, 1, 2]);
            assert_eq!(a.wb.sheet(0).value(2, 1), txt().value);
            a.apply_dedup((0, 0, n, 1), true, &[0]);
            if n >= 11000 {
                assert!(a.tasks.reorder.is_some(), "{}", a.status);
            }
            settle(&mut a);
            assert_eq!(a.wb.sheet(0).value(2, 0), Value::Number(3.));
            colors(&a.wb, &p, 2, 1, [0, 1, 2]);
            let out = env.path(&format!("dedup-{n}.xlsx"));
            let re = save_current_images(&mut a, &out);
            colors(&re, &out, 2, 1, [0, 1, 2]);
            a.do_undo(false);
            assert_eq!(a.wb.sheet(0).value(2, 1), txt().value);
            colors(&a.wb, &out, 3, 1, [0, 1, 2]);
            a.do_undo(true);
            colors(&a.wb, &out, 2, 1, [0, 1, 2]);
        }
    }
}
