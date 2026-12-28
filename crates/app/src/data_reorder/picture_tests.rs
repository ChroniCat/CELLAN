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
